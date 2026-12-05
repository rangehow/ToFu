//! Resolve exact artifact evidence for one owned working-facts request.
//! The existing artifact store supplies metadata and the admitted quoted body.

use crate::routes::{sha256_hex, NativeRoutes, RouteStorageError};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

struct Policy {
    id_chars: usize,
    quote_chars: usize,
    acquisition: Duration,
}

fn policy() -> &'static Policy {
    static POLICY: OnceLock<Policy> = OnceLock::new();
    POLICY.get_or_init(|| {
        let schema: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../contracts/working_facts_v1.schema.json"
        )))
        .expect("working facts contract");
        let sources = schema["$defs"]["WorkingFactSource"]["anyOf"]
            .as_array()
            .expect("working fact source variants");
        let artifact = sources
            .iter()
            .find(|source| source["properties"]["kind"]["const"] == "artifact")
            .expect("working fact artifact source");
        let maximum = |field: &str| {
            artifact["properties"][field]["maxLength"]
                .as_u64()
                .expect("artifact source bound") as usize
        };
        Policy {
            id_chars: maximum("id"),
            quote_chars: maximum("quote"),
            acquisition: Duration::from_secs(
                schema["x-limits"]["acquisitionSeconds"]
                    .as_u64()
                    .expect("source deadline"),
            ),
        }
    })
}

fn digest(value: &Value) -> Option<&str> {
    value.as_str().filter(|hash| {
        hash.len() == 64
            && hash
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

pub(super) fn valid_source(source: &Value) -> bool {
    let Some(fields) = source.as_object() else {
        return false;
    };
    fields.len() == 4
        && source["kind"] == "artifact"
        && source["id"]
            .as_str()
            .is_some_and(|id| !id.is_empty() && id.chars().count() <= policy().id_chars)
        && digest(&source["version"]).is_some()
        && source["quote"]
            .as_str()
            .is_some_and(|quote| !quote.is_empty() && quote.chars().count() <= policy().quote_chars)
}

struct Artifact {
    version: String,
    content: Option<String>,
}

pub(super) struct ArtifactSources(BTreeMap<String, Artifact>);

impl ArtifactSources {
    pub(super) async fn load(
        routes: &NativeRoutes,
        owner: i64,
        conversation: &str,
        facts: &Map<String, Value>,
        proposed: &[Value],
    ) -> Result<Self, RouteStorageError> {
        let mut selection = BTreeMap::new();
        for source in facts
            .values()
            .filter(|fact| fact["active"] == true)
            .filter_map(|fact| fact["sources"].as_array())
            .flatten()
        {
            if valid_source(source) {
                selection.insert(source["id"].as_str().expect("validated ID"), false);
            }
        }
        for source in proposed {
            if valid_source(source) {
                selection.insert(source["id"].as_str().expect("validated ID"), true);
            }
        }
        let acquisition = async {
            let mut found = BTreeMap::new();
            for (id, include_content) in selection {
                let payload =
                    json!({"user_id":owner,"artifact_id":id,"include_content":include_content});
                match routes
                    .query(
                        "artifact.get",
                        payload.as_object().expect("artifact request").clone(),
                    )
                    .await
                {
                    Ok(row)
                        if row["id"] == id
                            && row["conv_id"] == conversation
                            && digest(&row["content_sha256"]).is_some() =>
                    {
                        let version = digest(&row["content_sha256"]).expect("artifact digest");
                        let content = row["content"]
                            .as_str()
                            .filter(|text| {
                                include_content && sha256_hex(text.as_bytes()) == version
                            })
                            .map(str::to_owned);
                        found.insert(
                            id.to_owned(),
                            Artifact {
                                version: version.to_owned(),
                                content,
                            },
                        );
                    }
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.code.as_str(),
                            "database_forbidden" | "database_not_found"
                        ) => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(Self(found))
        };
        tokio::time::timeout(policy().acquisition, acquisition)
            .await
            .map_err(|_| {
                RouteStorageError::new(
                    "database_timeout",
                    "Working fact source acquisition expired",
                    true,
                    None,
                    None,
                )
            })?
    }

    pub(super) fn state(&self, source: &Value) -> (&'static str, &'static str) {
        if !valid_source(source) {
            return ("unavailable", "source_unavailable");
        }
        let Some(row) = source["id"].as_str().and_then(|id| self.0.get(id)) else {
            return ("unavailable", "source_unavailable");
        };
        if source["version"] == row.version {
            ("observed", "")
        } else {
            ("stale", "source_version_changed")
        }
    }

    pub(super) fn quote<'a>(&self, source: &'a Value) -> Option<&'a str> {
        let row = self.0.get(source["id"].as_str()?)?;
        let content = row.content.as_deref()?;
        let quote = source["quote"].as_str()?;
        if !content.contains(quote) {
            return None;
        }
        Some(quote)
    }
}
