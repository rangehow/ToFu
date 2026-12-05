//! Resolve exact source evidence for one owned working-facts request.
use super::working_fact_seals::{SealSelection, SealedSources};
use crate::routes::{sha256_hex, NativeRoutes, RouteStorageError};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::time::Instant;
use tofu_contracts::acceptance_records::{self as review, RequirementReadError};
use tofu_memory::working_facts::sources::{
    acquisition_duration, source_key, valid_sealed_source, version_digest, Target,
};

pub(super) fn acquisition_timeout() -> RouteStorageError {
    RouteStorageError::new(
        "database_timeout",
        "Working fact source acquisition expired",
        true,
        None,
        None,
    )
}

struct Artifact {
    version: String,
    content: Option<String>,
}

enum Evidence {
    Artifact(Artifact),
    Criteria(BTreeMap<String, Value>),
}

pub(super) struct QuotedSources {
    external: BTreeMap<Target, BTreeMap<String, Evidence>>,
    sealed: SealedSources,
}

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
    let Some(version) = version_digest(&row["content_sha256"]) else {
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
    deadline: Instant,
) -> Result<Option<Evidence>, RouteStorageError> {
    let store = routes.store.0.clone();
    let tenant = tenant.map(str::to_owned);
    let conversation = conversation.to_owned();
    let id = id.to_owned();
    let result = tokio::task::spawn_blocking(move || {
        let target = if target == Target::TurnCriterion {
            review::Target::Turn {
                conversation: &conversation,
                turn: &id,
            }
        } else {
            review::Target::Artifact(&id)
        };
        review::read_requirements(
            owner as u64,
            tenant.as_deref(),
            &conversation,
            target,
            |operation, payload| {
                if Instant::now() >= deadline {
                    return Err(acquisition_timeout());
                }
                store.query(operation, &payload)
            },
            sha256_hex,
        )
    })
    .await
    .map_err(|_| {
        RouteStorageError::new(
            "database_unavailable",
            "Working fact requirement worker stopped",
            true,
            None,
            None,
        )
    })?;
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
        Err(RequirementReadError::Unavailable) => Ok(None),
        Err(RequirementReadError::Storage(error))
            if matches!(
                error.code.as_str(),
                "database_forbidden" | "database_not_found"
            ) =>
        {
            Ok(None)
        }
        Err(RequirementReadError::Storage(error)) => Err(error),
    }
}

impl QuotedSources {
    pub(super) async fn load(
        routes: &NativeRoutes,
        owner: i64,
        tenant: Option<&str>,
        conversation: &str,
        document: &Map<String, Value>,
        proposed: &[Value],
    ) -> Result<Self, RouteStorageError> {
        let mut selection = BTreeMap::new();
        let mut seals = SealSelection::new(document);
        for source in document
            .get("facts")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(Map::values)
            .filter(|fact| fact["active"] == true)
            .filter_map(|fact| fact["sources"].as_array())
            .flatten()
        {
            if let Some(key) = source_key(source) {
                selection.insert(key, false);
            } else if valid_sealed_source(source) {
                seals.include(source);
            }
        }
        for source in proposed {
            if let Some(key) = source_key(source) {
                selection.insert(key, true);
            } else if valid_sealed_source(source) {
                seals.include(source);
            }
        }
        let deadline = Instant::now() + acquisition_duration();
        let acquisition = async {
            let mut external: BTreeMap<Target, BTreeMap<String, Evidence>> = BTreeMap::new();
            for ((target, id), capture) in selection {
                let evidence = match target {
                    Target::Artifact => {
                        read_artifact(routes, owner, conversation, id, capture).await?
                    }
                    _ => {
                        read_criteria(routes, owner, tenant, conversation, target, id, deadline)
                            .await?
                    }
                };
                if let Some(evidence) = evidence {
                    external
                        .entry(target)
                        .or_default()
                        .insert(id.to_owned(), evidence);
                }
            }
            let sealed = seals.load(deadline).await?;
            Ok(Self { external, sealed })
        };
        tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), acquisition)
            .await
            .map_err(|_| acquisition_timeout())?
    }

    fn evidence(&self, source: &Value) -> Option<&Evidence> {
        let (target, id) = source_key(source)?;
        self.external.get(&target)?.get(id)
    }

    pub(super) fn state(&self, source: &Value) -> (&'static str, &'static str) {
        if let Some(state) = self.sealed.state(source) {
            return state;
        }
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
        if matches!(self.sealed.state(source), Some(("observed", _))) {
            return Some(quote);
        }
        let matches = match self.evidence(source)? {
            Evidence::Artifact(row) => row.content.as_deref()?.contains(quote),
            Evidence::Criteria(rows) => rows.get(source["criterionId"].as_str()?)?["text"] == quote,
        };
        matches.then_some(quote)
    }
}
