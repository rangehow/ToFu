//! Strict `TOFU_STORAGE_NATIVE_CHECKPOINT` JSON admission and validation
//! (`lib/storage_authority_sql/native_checkpoint_config.py`).

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{CHECKPOINT_DOCUMENT_MAX_BYTES, CONFIG_FORMAT, CONFIG_MAX_BYTES, ENV_NAME};

const CONFIG_FIELDS: [&str; 8] = [
    "format",
    "library_path",
    "sha256",
    "binary_bytes",
    "tenant_id",
    "owner_user_id",
    "document_bytes",
    "identity_bytes",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeCheckpointConfiguration {
    pub library_path: PathBuf,
    pub sha256: String,
    pub binary_bytes: usize,
    pub tenant_id: u64,
    pub owner_user_id: u64,
    pub document_bytes: usize,
    pub identity_bytes: usize,
}

fn strict_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) if number.is_u64() => number.as_u64(),
        _ => None,
    }
}

fn is_lower_hex_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl NativeCheckpointConfiguration {
    pub fn validate(
        library_path: PathBuf,
        sha256: String,
        binary_bytes: u64,
        tenant_id: u64,
        owner_user_id: u64,
        document_bytes: u64,
        identity_bytes: u64,
    ) -> Result<Self, String> {
        let invalid = || "invalid SQL checkpoint scope, image or budgets".to_owned();
        let path_str = library_path.to_str().ok_or_else(invalid)?;
        if !library_path.is_absolute()
            || path_str.is_empty()
            || path_str.contains('\0')
            || !is_lower_hex_sha256(&sha256)
            || !(4..(1u64 << 60)).contains(&binary_bytes)
            || owner_user_id == 0
            || document_bytes == 0
            || document_bytes > CHECKPOINT_DOCUMENT_MAX_BYTES as u64
            || identity_bytes == 0
            || identity_bytes > document_bytes
        {
            return Err(invalid());
        }
        let binary_bytes = usize::try_from(binary_bytes).map_err(|_| invalid())?;
        let document_bytes = usize::try_from(document_bytes).map_err(|_| invalid())?;
        let identity_bytes = usize::try_from(identity_bytes).map_err(|_| invalid())?;
        Ok(Self { library_path, sha256, binary_bytes, tenant_id, owner_user_id, document_bytes, identity_bytes })
    }

    pub fn from_raw(raw: &str) -> Result<Option<Self>, String> {
        if raw.is_empty() {
            return Ok(None);
        }
        let invalid = || "invalid explicit SQL checkpoint configuration".to_owned();
        if raw.len() > CONFIG_MAX_BYTES {
            return Err(invalid());
        }
        let parsed: Value = serde_json::from_str(raw).map_err(|_| invalid())?;
        let Some(map) = parsed.as_object() else {
            return Err(invalid());
        };
        if map.len() != CONFIG_FIELDS.len() || !CONFIG_FIELDS.iter().all(|field| map.contains_key(*field)) {
            return Err(invalid());
        }
        if map["format"].as_str() != Some(CONFIG_FORMAT) {
            return Err(invalid());
        }
        let library_path = map["library_path"].as_str().ok_or_else(invalid)?;
        let sha256 = map["sha256"].as_str().ok_or_else(invalid)?;
        let binary_bytes = strict_u64(&map["binary_bytes"]).ok_or_else(invalid)?;
        let tenant_id = strict_u64(&map["tenant_id"]).ok_or_else(invalid)?;
        let owner_user_id = strict_u64(&map["owner_user_id"]).ok_or_else(invalid)?;
        let document_bytes = strict_u64(&map["document_bytes"]).ok_or_else(invalid)?;
        let identity_bytes = strict_u64(&map["identity_bytes"]).ok_or_else(invalid)?;

        let config = Self::validate(
            Path::new(library_path).to_path_buf(),
            sha256.to_owned(),
            binary_bytes,
            tenant_id,
            owner_user_id,
            document_bytes,
            identity_bytes,
        )
        .map_err(|_| invalid())?;
        Ok(Some(config))
    }

    pub fn from_environment() -> Result<Option<Self>, String> {
        let raw = std::env::var(ENV_NAME).unwrap_or_default();
        Self::from_raw(&raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn valid_value() -> Value {
        json!({
            "format": CONFIG_FORMAT,
            "library_path": "/explicit/pinned/image.so",
            "sha256": "a".repeat(64),
            "binary_bytes": 4096,
            "tenant_id": 3,
            "owner_user_id": 7,
            "document_bytes": 1 << 20,
            "identity_bytes": 1024,
        })
    }

    #[test]
    fn empty_config_returns_none_and_valid_config_admits() {
        assert_eq!(NativeCheckpointConfiguration::from_raw("").unwrap(), None);
        let cfg = NativeCheckpointConfiguration::from_raw(&valid_value().to_string()).unwrap().unwrap();
        assert_eq!(cfg.library_path, PathBuf::from("/explicit/pinned/image.so"));
        assert_eq!(cfg.tenant_id, 3);
        assert_eq!(cfg.owner_user_id, 7);
        assert_eq!(cfg.document_bytes, 1 << 20);
        assert_eq!(cfg.identity_bytes, 1024);
    }

    #[test]
    fn rejects_invalid_fields_budgets_and_oversize() {
        assert!(NativeCheckpointConfiguration::from_raw("{}").is_err());
        assert!(NativeCheckpointConfiguration::from_raw(&" ".repeat(CONFIG_MAX_BYTES + 1)).is_err());

        for mutate in [
            Box::new(|v: &mut Value| {
                v["unknown"] = json!(1);
            }) as Box<dyn Fn(&mut Value)>,
            Box::new(|v: &mut Value| {
                v["owner_user_id"] = json!(true);
            }),
            Box::new(|v: &mut Value| {
                v["owner_user_id"] = json!(0);
            }),
            Box::new(|v: &mut Value| {
                v["document_bytes"] = json!((8 << 20) + 1);
            }),
            Box::new(|v: &mut Value| {
                v["identity_bytes"] = json!(0);
            }),
            Box::new(|v: &mut Value| {
                v["identity_bytes"] = json!((1 << 20) + 1);
            }),
            Box::new(|v: &mut Value| {
                v["library_path"] = json!("relative.so");
            }),
            Box::new(|v: &mut Value| {
                v["sha256"] = json!("Z".repeat(64));
            }),
            Box::new(|v: &mut Value| {
                v["binary_bytes"] = json!(3);
            }),
            Box::new(|v: &mut Value| {
                v["format"] = json!("wrong");
            }),
        ] {
            let mut v = valid_value();
            mutate(&mut v);
            assert!(NativeCheckpointConfiguration::from_raw(&v.to_string()).is_err(), "expected rejection for {v}");
        }
    }
}
