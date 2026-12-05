//! Resolve exact artifact and requirement evidence for one owned working-facts request.
use crate::routes::artifacts::read_artifact_criteria;
use crate::routes::turn_review::{read_turn_criteria, ReviewError};
use crate::routes::{sha256_hex, NativeRoutes, RouteStorageError};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

struct Bounds {
    id_chars: usize,
    quote_chars: usize,
}

struct Policy {
    artifact: Bounds,
    criterion: Bounds,
    criterion_id_chars: usize,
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
        let properties = |kind: &str| {
            &sources
                .iter()
                .find(|source| source["properties"]["kind"]["const"] == kind)
                .expect("working fact source")["properties"]
        };
        let maximum = |kind: &str, field: &str| {
            properties(kind)[field]["maxLength"]
                .as_u64()
                .expect("working fact source bound") as usize
        };
        let bounds = |kind| Bounds {
            id_chars: maximum(kind, "id"),
            quote_chars: maximum(kind, "quote"),
        };
        Policy {
            artifact: bounds("artifact"),
            criterion: bounds("criterion"),
            criterion_id_chars: maximum("criterion", "criterionId"),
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

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Target {
    Artifact,
    ArtifactCriterion,
    TurnCriterion,
}

fn source_key(source: &Value) -> Option<(Target, &str)> {
    let fields = source.as_object()?;
    let (target, bounds) = match source["kind"].as_str()? {
        "artifact" if fields.len() == 4 => (Target::Artifact, &policy().artifact),
        "criterion" => {
            let criterion_id = source["criterionId"].as_str()?;
            if criterion_id.is_empty() || criterion_id.chars().count() > policy().criterion_id_chars
            {
                return None;
            }
            let target = match fields.get("targetKind") {
                None if fields.len() == 5 => Target::ArtifactCriterion,
                Some(value) if fields.len() == 6 && value == "artifact" => {
                    Target::ArtifactCriterion
                }
                Some(value) if fields.len() == 6 && value == "turn" => Target::TurnCriterion,
                _ => return None,
            };
            (target, &policy().criterion)
        }
        _ => return None,
    };
    let id = source["id"].as_str()?;
    let quote = source["quote"].as_str()?;
    if id.is_empty()
        || id.chars().count() > bounds.id_chars
        || quote.is_empty()
        || quote.chars().count() > bounds.quote_chars
        || digest(&source["version"]).is_none()
    {
        return None;
    }
    Some((target, id))
}

pub(super) fn valid_source(source: &Value) -> bool {
    source_key(source).is_some()
}

struct Artifact {
    version: String,
    content: Option<String>,
}

enum Evidence {
    Artifact(Artifact),
    Criteria(BTreeMap<String, Value>),
}

#[derive(Default)]
pub(super) struct QuotedSources(BTreeMap<(Target, String), Evidence>);

async fn read_artifact(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    id: &str,
    include_content: bool,
) -> Result<Option<Evidence>, RouteStorageError> {
    let payload = json!({"user_id":owner,"artifact_id":id,"include_content":include_content});
    let row = match routes
        .query(
            "artifact.get",
            payload.as_object().expect("artifact request").clone(),
        )
        .await
    {
        Ok(row) => row,
        Err(error)
            if matches!(
                error.code.as_str(),
                "database_forbidden" | "database_not_found"
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if row["id"] != id || row["conv_id"] != conversation {
        return Ok(None);
    }
    let Some(version) = digest(&row["content_sha256"]) else {
        return Ok(None);
    };
    let content = row["content"]
        .as_str()
        .filter(|text| include_content && sha256_hex(text.as_bytes()) == version)
        .map(str::to_owned);
    Ok(Some(Evidence::Artifact(Artifact {
        version: version.to_owned(),
        content,
    })))
}

async fn read_criteria(
    routes: &NativeRoutes,
    owner: i64,
    tenant: Option<&str>,
    conversation: &str,
    target: Target,
    id: &str,
) -> Result<Option<Evidence>, RouteStorageError> {
    let result = if target == Target::TurnCriterion {
        read_turn_criteria(routes, conversation, id, owner, tenant).await
    } else {
        read_artifact_criteria(routes, conversation, id, owner, tenant).await
    };
    match result {
        Ok(view) => {
            let rows = view["criteria"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|row| Some((row["id"].as_str()?.to_owned(), row.clone())))
                .collect();
            Ok(Some(Evidence::Criteria(rows)))
        }
        Err(ReviewError::Storage(error))
            if !matches!(
                error.code.as_str(),
                "database_forbidden" | "database_not_found"
            ) =>
        {
            Err(error)
        }
        Err(_) => Ok(None),
    }
}

impl QuotedSources {
    pub(super) async fn load(
        routes: &NativeRoutes,
        owner: i64,
        tenant: Option<&str>,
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
            if let Some(key) = source_key(source) {
                selection.insert(key, false);
            }
        }
        for source in proposed {
            if let Some(key) = source_key(source) {
                selection.insert(key, true);
            }
        }
        let acquisition = async {
            let mut found = BTreeMap::new();
            for ((target, id), capture) in selection {
                let evidence = match target {
                    Target::Artifact => {
                        read_artifact(routes, owner, conversation, id, capture).await?
                    }
                    _ => read_criteria(routes, owner, tenant, conversation, target, id).await?,
                };
                if let Some(evidence) = evidence {
                    found.insert((target, id.to_owned()), evidence);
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

    fn evidence(&self, source: &Value) -> Option<&Evidence> {
        let (target, id) = source_key(source)?;
        self.0.get(&(target, id.to_owned()))
    }

    pub(super) fn state(&self, source: &Value) -> (&'static str, &'static str) {
        let version = match self.evidence(source) {
            Some(Evidence::Artifact(row)) => Some(row.version.as_str()),
            Some(Evidence::Criteria(rows)) => {
                let Some(row) = source["criterionId"].as_str().and_then(|id| rows.get(id)) else {
                    return ("stale", "criterion_removed");
                };
                row["digest"].as_str()
            }
            None => return ("unavailable", "source_unavailable"),
        };
        if source["version"].as_str() == version {
            ("observed", "")
        } else {
            ("stale", "source_version_changed")
        }
    }

    pub(super) fn quote<'a>(&self, source: &'a Value) -> Option<&'a str> {
        let quote = source["quote"].as_str()?;
        let matches = match self.evidence(source)? {
            Evidence::Artifact(row) => row.content.as_deref()?.contains(quote),
            Evidence::Criteria(rows) => rows.get(source["criterionId"].as_str()?)?["text"] == quote,
        };
        matches.then_some(quote)
    }
}
