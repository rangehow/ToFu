//! Read-only inspection for `landing-queue-status`.
//!
//! The query never bootstraps, recovers, quarantines, locks or writes the
//! queue document; missing evidence is reported as unknown instead of as an
//! empty or healthy queue.

use super::*;
use crate::landing_ops_core::mq_parse_doc;

/// What a read-only inspection of a queue document found.
enum MqDocumentInspection {
    /// No document exists at all. This is not evidence of an empty queue.
    Missing,
    /// The primary document parsed successfully.
    Document(Value),
    /// The primary document exists but is not a valid queue document.
    Corrupt(String),
}

/// Inspect a queue document without recovering or writing anything.
fn mq_inspect_doc(path: &Path) -> ProjectResult<MqDocumentInspection> {
    match crate::fs_compat::read_regular_nofollow_bounded(
        path,
        tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES as u64,
    ) {
        Ok(bytes) => match mq_parse_doc(&bytes) {
            Ok(document) => Ok(MqDocumentInspection::Document(document)),
            Err(detail) => Ok(MqDocumentInspection::Corrupt(detail)),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(MqDocumentInspection::Missing)
        }
        Err(error) => Err(ProjectError::runtime(format!(
            "the merge queue record is unreadable: {error}"
        ))),
    }
}

/// A read-only view of the queue document for `landing-queue-status`.
struct QueueStatusSnapshot {
    state: &'static str,
    detail: String,
    records: Option<Vec<Value>>,
    records_source: &'static str,
    target_ref: Value,
    target_checkout: Value,
    last_known_good: Value,
}

impl LandingQueue {
    /// Open the queue for inspection only: no bootstrap, no recovery pass, no
    /// lock acquisition and no write. `landing-queue-status` uses this so a
    /// query of an unbound, missing or damaged queue observes the repository
    /// without changing it.
    pub fn open_for_status(checkout: &Path, env: HashMap<String, String>) -> ProjectResult<Self> {
        Self::probe(checkout, env)
    }

    /// Build the driver verdict with an explicit binding evidence. A status
    /// read of a missing, unbound or corrupt document passes `None`: no
    /// document evidence means no bound checkout and no healthy verdict.
    pub(super) fn driver_report_for(
        &self,
        binding: Option<MqBindingSource>,
        document_state: &str,
    ) -> ProjectResult<Value> {
        let live = self.driver_lease_held()?;
        let command = mq_serve_command(&self.checkout);
        let (source, degraded, binding_detail) = match binding {
            Some(binding) => (
                binding.id().to_owned(),
                binding.degraded(),
                binding.detail().to_owned(),
            ),
            None => (
                format!("{document_state}-queue-document"),
                true,
                format!(
                    "the queue document is {document_state}; no queue binding or healthy queue state is established"
                ),
            ),
        };
        let detail = if live {
            format!(
                "a process holds the merge queue driver lease (tofu-merge-queue.driver.lock); {binding_detail}; holding the lease permits reconciliation but does not by itself prove progress"
            )
        } else {
            format!(
                "no process holds the merge queue driver lease (tofu-merge-queue.driver.lock): {binding_detail}; `{command}` would process it"
            )
        };
        let progress_detail = if live {
            "the driver lease is held; a held lease is not evidence that a pending intent has advanced"
        } else {
            "no process holds the driver lease, so no pending intent can progress"
        };
        Ok(json!({
            "state": if live { "live" } else { "absent" },
            "lockHeld": live,
            "progress": {
                "state": if live { "unverified" } else { "stopped" },
                "detail": progress_detail,
            },
            "process": "serve-landing-queue",
            "command": command,
            "drainCommand": mq_drain_command(&self.checkout),
            "checkout": self.checkout,
            "source": source,
            "degraded": degraded,
            "detail": detail,
        }))
    }

    /// The pending intents as records with their age and whether anything will
    /// drain them. Age is the only evidence a human has that an intent has been
    /// waiting, so it travels with the record instead of leaving orphaned
    /// landings as silence.
    fn records_view(records: Vec<Value>, read_at: u64, live: bool) -> Vec<Value> {
        records
            .into_iter()
            .map(|record| {
                let submitted = record["submittedAt"].as_i64().filter(|at| *at > 0);
                json!({
                    "branch": field(&record, "branch"),
                    "owner": field(&record, "owner"),
                    "ownerUserId": record["ownerUserId"],
                    "state": field(&record, "state"),
                    "sourceTip": field(&record, "sourceTip"),
                    "submittedAt": submitted,
                    "ageSeconds": submitted.map(|at| read_at.saturating_sub(at as u64)),
                    "stranded": !live,
                    "repairId": field(&record, "repairId"),
                    "reason": field(&record, "reason"),
                    "paths": record["paths"],
                })
            })
            .collect()
    }

    pub(super) fn pending_view(&self, live: bool) -> ProjectResult<Vec<Value>> {
        let read_at = now();
        Ok(Self::records_view(self.pending()?, read_at, live))
    }

    /// Read the queue as it exists on disk without bootstrapping, recovering,
    /// quarantining or writing anything. Missing and damaged documents are
    /// reported as states with no known records, never as an empty queue.
    fn status_snapshot(&self) -> ProjectResult<QueueStatusSnapshot> {
        match mq_inspect_doc(Path::new(&self.queue_file))? {
            MqDocumentInspection::Missing => Ok(QueueStatusSnapshot {
                state: "missing",
                detail: "no merge queue document exists; the repository is unbound and its pending queue is unknown (a status query does not bootstrap it)".into(),
                records: None,
                records_source: "none",
                target_ref: Value::Null,
                target_checkout: Value::Null,
                last_known_good: Value::Null,
            }),
            MqDocumentInspection::Corrupt(detail) => self.corrupt_status_snapshot(detail),
            MqDocumentInspection::Document(doc) => {
                if mq_doc_unbound(&doc) {
                    return match Self::validated_records(&doc) {
                        Ok(records) => Ok(QueueStatusSnapshot {
                            state: "unbound",
                            detail: "the merge queue document has no target binding; it is unbound, not an empty healthy queue".into(),
                            records: Some(records),
                            records_source: "primary",
                            target_ref: doc["targetRef"].clone(),
                            target_checkout: doc["targetCheckout"]
                                .as_str()
                                .filter(|value| !value.is_empty())
                                .map(|value| json!(value))
                                .unwrap_or(Value::Null),
                            last_known_good: Value::Null,
                        }),
                        Err(detail) => self.corrupt_status_snapshot(detail),
                    };
                }
                if doc["targetRef"] != self.target || doc["targetCheckout"] != json!(self.checkout)
                {
                    return Err(landing_err(
                        "the merge queue belongs to a different integration checkout",
                    ));
                }
                match Self::validated_records(&doc) {
                    Ok(records) => Ok(QueueStatusSnapshot {
                        state: "bound",
                        detail: "the merge queue document is bound to this checkout".into(),
                        records: Some(records),
                        records_source: "primary",
                        target_ref: json!(self.target),
                        target_checkout: json!(self.checkout),
                        last_known_good: Value::Null,
                    }),
                    Err(detail) => self.corrupt_status_snapshot(detail),
                }
            }
        }
    }

    fn validated_records(doc: &Value) -> Result<Vec<Value>, String> {
        let records = doc["records"]
            .as_object()
            .ok_or_else(|| "the merge queue record has an unknown shape".to_owned())?;
        for (branch, record) in records {
            if !record.is_object() || field(record, "branch") != branch {
                return Err("the merge queue contains an invalid submission".into());
            }
        }
        let mut records: Vec<Value> = records.values().cloned().collect();
        records.sort_by_key(|record| record["submittedAt"].as_i64().unwrap_or_default());
        Ok(records)
    }

    fn corrupt_status_snapshot(&self, detail: String) -> ProjectResult<QueueStatusSnapshot> {
        let lkg_path = crate::state_file::last_good_path(Path::new(&self.queue_file));
        let mut lkg = json!({
            "path": lkg_path,
            "state": "missing",
            "detail": "the last-known-good copy is missing",
        });
        let mut records = None;
        let mut target_ref = Value::Null;
        let mut target_checkout = Value::Null;
        match mq_inspect_doc(&lkg_path) {
            Ok(MqDocumentInspection::Missing) => {}
            Ok(MqDocumentInspection::Corrupt(lkg_detail)) => {
                lkg["state"] = json!("invalid");
                lkg["detail"] = json!(format!(
                    "the last-known-good copy is not a valid queue document: {lkg_detail}"
                ));
            }
            Ok(MqDocumentInspection::Document(doc)) => {
                let matches_binding = mq_doc_unbound(&doc)
                    || (doc["targetRef"] == self.target
                        && doc["targetCheckout"] == json!(self.checkout));
                match Self::validated_records(&doc) {
                    Err(record_detail) => {
                        lkg["state"] = json!("invalid");
                        lkg["detail"] = json!(format!(
                            "the last-known-good copy is invalid: {record_detail}"
                        ));
                    }
                    Ok(_) if !matches_binding => {
                        lkg["state"] = json!("invalid");
                        lkg["detail"] = json!(
                            "the last-known-good copy belongs to a different integration checkout"
                        );
                    }
                    Ok(lkg_records) => {
                        lkg["state"] = json!("readable");
                        lkg["detail"] = json!(
                            "the last-known-good copy holds readable evidence; the primary stays unrepaired because status is read-only"
                        );
                        records = Some(lkg_records);
                        if !mq_doc_unbound(&doc) {
                            target_ref = json!(self.target);
                            target_checkout = json!(self.checkout);
                        }
                    }
                }
            }
            Err(error) => {
                lkg["state"] = json!("unreadable");
                lkg["detail"] = json!(error.to_string());
            }
        }
        let records_source = if records.is_some() {
            "last-known-good"
        } else {
            "none"
        };
        Ok(QueueStatusSnapshot {
            state: "corrupt",
            detail: format!(
                "the merge queue document is damaged ({detail}); the status query did not quarantine or repair it"
            ),
            records,
            records_source,
            target_ref,
            target_checkout,
            last_known_good: lkg,
        })
    }

    /// Every pending intent with its age, and whether anything will drain it.
    /// `landing-queue-status` prints this, so a queue with no driver enumerates
    /// each stranded intent, its age and the command that would process it
    /// instead of serving a document that reads as idle.
    ///
    /// This query is read-only: it never creates or repairs the document, its
    /// lock files or its derived copies. Missing evidence is reported as
    /// `recordsKnown: false` with null counts, and a missing, unbound or
    /// corrupt document never reports a healthy binding.
    pub fn status_report(&self) -> ProjectResult<Value> {
        let snapshot = self.status_snapshot()?;
        let binding = (snapshot.state == "bound")
            .then(|| mq_binding_source(&self.common, &self.checkout, &self.env));
        let driver = self.driver_report_for(binding, snapshot.state)?;
        let live = field(&driver, "state") == "live";
        let pending = snapshot
            .records
            .map(|records| Self::records_view(records, now(), live));
        let pending_count = pending.as_ref().map(Vec::len);
        let stranded_count = pending.as_ref().map(|records| {
            records
                .iter()
                .filter(|record| record["stranded"] == true)
                .count()
        });
        let oldest = pending.as_ref().and_then(|records| {
            records
                .iter()
                .filter_map(|record| record["ageSeconds"].as_u64())
                .max()
        });
        Ok(json!({
            // landing-fix: 86a1e1e4f recordsKnown
            "document": self.queue_file,
            "documentState": snapshot.state,
            "documentDetail": snapshot.detail,
            "recordsKnown": pending.is_some(),
            "recordsSource": snapshot.records_source,
            "lastKnownGood": snapshot.last_known_good,
            "targetRef": snapshot.target_ref,
            "targetCheckout": snapshot.target_checkout,
            "driver": driver,
            "pendingCount": pending_count,
            "strandedCount": stranded_count,
            "oldestAgeSeconds": oldest,
            "records": pending.unwrap_or_default(),
        }))
    }
}
