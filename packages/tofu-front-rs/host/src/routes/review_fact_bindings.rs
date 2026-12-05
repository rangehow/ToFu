//! Resolve the exact working-fact revisions used by an owner acceptance review.
use crate::routes::memory::project_review_facts;
use crate::routes::turn_review::ReviewError;
use crate::routes::NativeRoutes;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::sync::OnceLock;
use tofu_memory::working_facts::assess_dependency;

#[derive(Clone, Copy)]
pub(crate) struct ReviewFactScope<'a> {
    pub owner: i64,
    pub tenant: Option<&'a str>,
    pub conversation: &'a str,
}

pub(crate) struct ReviewFacts(Map<String, Value>);

fn binding_limits() -> (usize, usize) {
    static LIMITS: OnceLock<(usize, usize)> = OnceLock::new();
    *LIMITS.get_or_init(|| {
        let schema: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../contracts/artifact_review_v1.schema.json"
        )))
        .expect("artifact review contract");
        let defs = &schema["$defs"];
        (
            defs["ArtifactDecisionCommand"]["properties"]["factBindings"]["maxItems"]
                .as_u64()
                .expect("review binding count") as usize,
            defs["ArtifactFactBinding"]["properties"]["id"]["maxLength"]
                .as_u64()
                .expect("review binding ID bound") as usize,
        )
    })
}

fn bindings_of(decision: Option<&Value>) -> Result<&[Value], ReviewError> {
    match decision.and_then(|decision| decision.get("factBindings")) {
        None => Ok(&[]),
        Some(value) => value.as_array().map(Vec::as_slice).ok_or_else(|| {
            ReviewError::Internal("Stored review fact bindings are invalid".to_owned())
        }),
    }
}

impl ReviewFacts {
    pub(crate) async fn load_for_decisions(
        routes: &NativeRoutes,
        scope: ReviewFactScope<'_>,
        criteria: &[Value],
        decisions: &Map<String, Value>,
    ) -> Result<Self, ReviewError> {
        let items = decisions.get("items").and_then(Value::as_object);
        let mut ids = BTreeSet::new();
        for criterion in criteria {
            let decision = criterion["id"].as_str().and_then(|id| items?.get(id));
            for binding in bindings_of(decision)? {
                let id = binding["id"].as_str().ok_or_else(|| {
                    ReviewError::Internal("Stored review fact binding is invalid".to_owned())
                })?;
                ids.insert(id.to_owned());
            }
        }
        Self::load(routes, scope, ids).await
    }

    async fn load(
        routes: &NativeRoutes,
        scope: ReviewFactScope<'_>,
        ids: BTreeSet<String>,
    ) -> Result<Self, ReviewError> {
        project_review_facts(routes, scope.owner, scope.tenant, scope.conversation, ids)
            .await
            .map(Self)
            .map_err(ReviewError::Storage)
    }

    pub(crate) fn project_for_decision(
        &self,
        decision: Option<&Value>,
    ) -> Result<Vec<Value>, ReviewError> {
        bindings_of(decision)?
            .iter()
            .map(|binding| {
                let id = binding["id"].as_str();
                let revision = binding["revision"].as_i64().filter(|version| *version > 0);
                match (id, revision) {
                    (Some(id), Some(revision)) => Ok(self.project(id, revision)),
                    _ => Err(ReviewError::Internal(
                        "Stored review fact binding is invalid".to_owned(),
                    )),
                }
            })
            .collect()
    }

    fn project(&self, id: &str, revision: i64) -> Value {
        let fact = self.0.get(id).and_then(Value::as_object);
        let (status, reasons) = assess_dependency(fact, revision, revision);
        json!({
            "id":id,"boundRevision":revision,"currentRevision":fact.and_then(|row| row.get("revision")),
            "status":status,"reasons":reasons,
        })
    }
}

pub(crate) async fn capture_review_facts(
    routes: &NativeRoutes,
    scope: ReviewFactScope<'_>,
    input: Option<&Value>,
    previous: Option<&Value>,
) -> Result<Vec<Value>, ReviewError> {
    let Some(input) = input else {
        if bindings_of(previous)?.is_empty() {
            return Ok(Vec::new());
        }
        return Err(ReviewError::BadRequest(
            "Supply factBindings when replacing bound evidence".into(),
        ));
    };
    let (count_limit, id_limit) = binding_limits();
    let invalid = || ReviewError::BadRequest("Invalid factBindings".to_owned());
    let bindings = input
        .as_array()
        .filter(|rows| rows.len() <= count_limit)
        .ok_or_else(invalid)?;
    let mut ids = BTreeSet::new();
    for binding in bindings {
        if binding.as_object().is_none_or(|fields| fields.len() != 2)
            || binding["revision"]
                .as_i64()
                .is_none_or(|revision| revision < 1)
        {
            return Err(invalid());
        }
        let id = binding["id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.chars().count() <= id_limit)
            .ok_or_else(invalid)?;
        if !ids.insert(id.to_owned()) {
            return Err(ReviewError::BadRequest(
                "Review evidence requires unique fact IDs".into(),
            ));
        }
    }
    let facts = ReviewFacts::load(routes, scope, ids).await?;
    let mut captured = Vec::with_capacity(bindings.len());
    for binding in bindings {
        let id = binding["id"].as_str().expect("validated working fact ID");
        let revision = binding["revision"]
            .as_i64()
            .expect("validated working fact revision");
        let changed = || {
            ReviewError::Conflict(
                "Supporting facts changed or need review; reload before deciding".into(),
            )
        };
        if facts.project(id, revision)["status"] != "current" {
            return Err(changed());
        }
        let fact = facts.0.get(id).ok_or_else(changed)?;
        if !matches!(fact["status"].as_str(), Some("observed" | "owner_asserted")) {
            return Err(changed());
        }
        captured.push(json!({
            "id":id,"revision":revision,"text":fact["text"],"statusAtReview":fact["status"],
        }));
    }
    Ok(captured)
}

pub(crate) fn review_dependencies_current(dependencies: &[Value]) -> bool {
    dependencies.iter().all(|dep| dep["status"] == "current")
}
