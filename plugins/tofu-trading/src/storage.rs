//! Owner-bound access to the existing trading manifest and row identities.
//! All operations go through the host's selected storage authority.

mod market_archive;

use serde_json::{json, Map, Value};
use std::fmt;
use std::sync::Arc;
use tofu_storage_client::contract::{
    trading_key_in_owner_scope, trading_owned_table, trading_owner_prefix, trading_row_key,
    trading_storage_manifest, TRADING_BATCH, TRADING_GET, TRADING_LIST, TRADING_PUT,
};
use tofu_storage_client::{StorageError, StorageV2Client};

const ROW_SCHEMA_VERSION: u64 = 1;

#[derive(Debug)]
pub enum RepositoryError {
    InvalidScope,
    InvalidIdentity,
    InvalidReceipt,
    InvalidArchiveSelection,
    MissingArchivedSymbol(String),
    Storage(StorageError),
}

impl From<StorageError> for RepositoryError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl fmt::Display for RepositoryError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidScope => write!(
                output,
                "Trading table or row is outside the configured owner"
            ),
            Self::InvalidIdentity => {
                write!(output, "Trading row has an invalid primary key or version")
            }
            Self::InvalidReceipt => {
                write!(output, "Trading storage returned an inconsistent receipt")
            }
            Self::InvalidArchiveSelection => {
                write!(output, "Historical market selection is invalid")
            }
            Self::MissingArchivedSymbol(symbol) => write!(
                output,
                "Historical market archive has no bars for {symbol} in the requested dates"
            ),
            Self::Storage(error) => write!(
                output,
                "Trading storage refused the operation ({})",
                error.code
            ),
        }
    }
}

impl std::error::Error for RepositoryError {}

#[derive(Debug, PartialEq)]
pub struct StoredRow {
    pub key: String,
    pub version: u64,
    pub data: Map<String, Value>,
}

pub struct RowWrite<'a> {
    pub table: &'a str,
    pub data: &'a Map<String, Value>,
    pub expected_version: u64,
}

pub struct TradingRepository {
    client: Arc<StorageV2Client>,
}

impl TradingRepository {
    /// Bind to the authenticated client's owner and tenant.
    pub fn register(client: Arc<StorageV2Client>) -> Result<Self, RepositoryError> {
        if client.owner_id() == 0 {
            return Err(RepositoryError::InvalidScope);
        }
        let manifest = trading_storage_manifest();
        let request = json!({"manifest": manifest});
        let receipt = client.command(
            "plugin.register",
            request.as_object(),
            Some(&format!("trading-manifest:{}", uuid::Uuid::new_v4())),
            None,
        )?;
        if receipt["namespace"] != manifest["namespace"]
            || receipt["version"] != manifest["version"]
        {
            return Err(RepositoryError::InvalidReceipt);
        }
        Ok(Self { client })
    }

    pub fn get(
        &self,
        table: &str,
        primary: &[Value],
    ) -> Result<Option<StoredRow>, RepositoryError> {
        let key = row_key(self.client.owner_id(), table, primary)?;
        let payload = json!({"key": key});
        let receipt = self
            .client
            .query(TRADING_GET, payload.as_object(), None, None)?;
        if receipt.is_null() {
            return Ok(None);
        }
        let row = self.decode(table, &receipt)?;
        if row.key != key {
            return Err(RepositoryError::InvalidReceipt);
        }
        Ok(Some(row))
    }

    pub fn list(
        &self,
        table: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<StoredRow>, RepositoryError> {
        let owner = self.client.owner_id();
        let prefix = trading_owner_prefix(owner, table).ok_or(RepositoryError::InvalidScope)?;
        if after
            .is_some_and(|key| !key.starts_with(&prefix) || !trading_key_in_owner_scope(owner, key))
        {
            return Err(RepositoryError::InvalidScope);
        }
        self.list_page(table, owner, &prefix, after, limit, |receipt| {
            self.decode(table, receipt)
        })
    }

    fn list_page(
        &self,
        table: &str,
        owner: u64,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
        decode: impl Fn(&Value) -> Result<StoredRow, RepositoryError>,
    ) -> Result<Vec<StoredRow>, RepositoryError> {
        let mut request = json!({
            "key_prefix": prefix,
            "filters": {"logical_table": table, "owner_user_id": owner},
            "limit": limit,
        });
        if let Some(after) = after {
            request["after_key"] = json!(after);
        }
        let rows = self
            .client
            .query(TRADING_LIST, request.as_object(), None, None)?;
        let rows = rows.as_array().ok_or(RepositoryError::InvalidReceipt)?;
        if rows.len() > limit {
            return Err(RepositoryError::InvalidReceipt);
        }
        let mut result: Vec<StoredRow> = Vec::with_capacity(rows.len());
        for receipt in rows {
            let row = decode(receipt)?;
            if !row.key.starts_with(prefix) {
                return Err(RepositoryError::InvalidReceipt);
            }
            let previous = result
                .last()
                .map(|previous| previous.key.as_str())
                .or(after);
            if previous.is_some_and(|previous| previous >= row.key.as_str()) {
                return Err(RepositoryError::InvalidReceipt);
            }
            result.push(row);
        }
        Ok(result)
    }

    pub fn put(
        &self,
        table: &str,
        data: &Map<String, Value>,
        expected_version: u64,
    ) -> Result<StoredRow, RepositoryError> {
        let (row, payload) = self.prepare(RowWrite {
            table,
            data,
            expected_version,
        })?;
        let receipt = self.client.command(
            TRADING_PUT,
            payload.as_object(),
            Some(&format!("trading-row:{}", uuid::Uuid::new_v4())),
            None,
        )?;
        check_write_receipt(&row, &receipt)?;
        Ok(row)
    }

    /// Commit every CAS mutation in one authority transaction.
    pub fn put_batch<'row>(
        &self,
        writes: impl IntoIterator<Item = RowWrite<'row>>,
    ) -> Result<Vec<StoredRow>, RepositoryError> {
        let mut rows = Vec::new();
        let mut mutations = Vec::new();
        for write in writes {
            let (row, mut payload) = self.prepare(write)?;
            payload["action"] = json!("put");
            rows.push(row);
            mutations.push(payload);
        }
        if mutations.is_empty() {
            return Ok(rows);
        }
        let payload = json!({"mutations": mutations});
        let receipt = self.client.command(
            TRADING_BATCH,
            payload.as_object(),
            Some(&format!("trading-batch:{}", uuid::Uuid::new_v4())),
            None,
        )?;
        let results = receipt["results"]
            .as_array()
            .filter(|results| results.len() == rows.len())
            .ok_or(RepositoryError::InvalidReceipt)?;
        for (row, result) in rows.iter().zip(results) {
            check_write_receipt(row, result)?;
        }
        Ok(rows)
    }

    fn prepare(&self, write: RowWrite<'_>) -> Result<(StoredRow, Value), RepositoryError> {
        let RowWrite {
            table,
            data,
            expected_version,
        } = write;
        let owner = self.client.owner_id();
        let spec = trading_owned_table(table).ok_or(RepositoryError::InvalidScope)?;
        let version = expected_version
            .checked_add(1)
            .ok_or(RepositoryError::InvalidIdentity)?;
        if data
            .get("user_id")
            .is_some_and(|id| id.as_u64() != Some(owner))
        {
            return Err(RepositoryError::InvalidScope);
        }
        let mut row = Map::new();
        for field in spec.columns {
            let column = field.as_str().ok_or(RepositoryError::InvalidReceipt)?;
            let value = if column == "user_id" {
                json!(owner)
            } else {
                data.get(column).cloned().unwrap_or(Value::Null)
            };
            row.insert(column.to_owned(), value);
        }
        let key = row_key(owner, table, &primary_values(spec.primary_key, &row)?)?;
        let payload = json!({
            "document": {"key": key, "logical_table": table, "owner_user_id": owner,
                "row": row, "source": "runtime", "schema_version": ROW_SCHEMA_VERSION},
            "expected_version": expected_version,
        });
        Ok((
            StoredRow {
                key,
                version,
                data: row,
            },
            payload,
        ))
    }

    fn decode(&self, table: &str, receipt: &Value) -> Result<StoredRow, RepositoryError> {
        let owner = self.client.owner_id();
        let spec = trading_owned_table(table).ok_or(RepositoryError::InvalidScope)?;
        decode_trading_receipt(table, owner, receipt, |row| {
            row_key(owner, table, &primary_values(spec.primary_key, row)?)
        })
    }
}

fn decode_trading_receipt(
    table: &str,
    owner: u64,
    receipt: &Value,
    row_key: impl FnOnce(&Map<String, Value>) -> Result<String, RepositoryError>,
) -> Result<StoredRow, RepositoryError> {
    let document = &receipt["document"];
    let row = document["row"]
        .as_object()
        .ok_or(RepositoryError::InvalidReceipt)?;
    let version = receipt["version"]
        .as_u64()
        .filter(|&version| version > 0)
        .ok_or(RepositoryError::InvalidReceipt)?;
    let key = row_key(row).map_err(|_| RepositoryError::InvalidReceipt)?;
    if document["logical_table"] != table
        || document["key"] != key
        || document["owner_user_id"].as_u64() != Some(owner)
        || document["schema_version"].as_u64() != Some(ROW_SCHEMA_VERSION)
        || row
            .get("user_id")
            .is_some_and(|id| id.as_u64() != Some(owner))
    {
        return Err(RepositoryError::InvalidReceipt);
    }
    Ok(StoredRow {
        key,
        version,
        data: row.clone(),
    })
}

fn check_write_receipt(row: &StoredRow, receipt: &Value) -> Result<(), RepositoryError> {
    if receipt["key"] != row.key || receipt["version"].as_u64() != Some(row.version) {
        return Err(RepositoryError::InvalidReceipt);
    }
    Ok(())
}

/// Encode the retired repository's Python/SQLite primary-key format exactly.
pub fn row_key(owner: u64, table: &str, primary: &[Value]) -> Result<String, RepositoryError> {
    if owner == 0 || trading_owned_table(table).is_none() {
        return Err(RepositoryError::InvalidScope);
    }
    trading_row_key(owner, table, primary).ok_or(RepositoryError::InvalidIdentity)
}

fn primary_values(
    fields: &[Value],
    row: &Map<String, Value>,
) -> Result<Vec<Value>, RepositoryError> {
    fields
        .iter()
        .map(|field| {
            let name = field.as_str().ok_or(RepositoryError::InvalidReceipt)?;
            row.get(name)
                .cloned()
                .ok_or(RepositoryError::InvalidReceipt)
        })
        .collect()
}
