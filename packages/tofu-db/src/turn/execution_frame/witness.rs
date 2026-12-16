//! Durable projection facts for the existing single-event patch chain.
//! Minted only from materialized authority state; a supported delta can update
//! these facts without decoding the unchanged checkpoint. Missing/old evidence,
//! normalization dependencies and checkpoint boundaries use ordinary Turn code.

use super::super::*;
use serde::{Deserialize, Serialize};

// Version 2 was published with both user_abort and system_recovery restart
// envelopes. Version 3 binds its size proof to the recovery owner before a
// restart interruption that produced nothing offered `continue`; version 4
// measures the current settlement.
const CURRENT_WITNESS_VERSION: u64 = 4;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FieldWitness {
    bytes: usize,
    depth: usize,
    string: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::turn) struct ProjectionWitness {
    version: u64,
    revision: u64,
    bytes: usize,
    fields: BTreeMap<String, FieldWitness>,
    stable_segments: bool,
    actor: String,
    status: String,
    guidance_repair_free: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery_bytes: Option<usize>,
}

/// Transaction-local no-op proof, minted only by the shared normalizer on
/// the actual materialized projection. It is never serialized or accepted from
/// a request. Callers retain it only beside that unchanged revision's value.
#[derive(Clone)]
pub(in crate::turn) struct VerifiedStableSegments {
    revision: u64,
    actor: String,
    status: String,
}

impl VerifiedStableSegments {
    fn matches(&self, revision: u64, actor: &str, status: &str) -> bool {
        self.revision == revision && self.actor == actor && self.status == status
    }
}

#[cfg(test)]
pub(in crate::turn) fn normalize_for_patch(
    projection: &Map<String, Value>,
    revision: u64,
    actor: &str,
    status: &str,
    verified: Option<&VerifiedStableSegments>,
) -> io::Result<(Map<String, Value>, Option<VerifiedStableSegments>)> {
    let (repair, proof) = normalization_for_patch(projection, revision, actor, status, verified)?;
    let mut stable = projection.clone();
    if let Some(repair) = repair {
        repair.apply_to(&mut stable);
    }
    Ok((stable, proof))
}

/// [`normalize_for_patch`] without copying the projection: `None` means the
/// stored projection already is the stable patch base (and carries a proof);
/// otherwise the returned fields replace their stored values.
pub(in crate::turn) fn normalization_for_patch(
    projection: &Map<String, Value>,
    revision: u64,
    actor: &str,
    status: &str,
    verified: Option<&VerifiedStableSegments>,
) -> io::Result<(
    Option<crate::turn_projection_segments::StableFields>,
    Option<VerifiedStableSegments>,
)> {
    if let Some(proof) = verified.filter(|proof| proof.matches(revision, actor, status)) {
        return Ok((None, Some(proof.clone())));
    }
    let fields = crate::turn_projection_segments::stable_fields(projection, actor, status)?;
    if !fields.unchanged_in(projection) {
        return Ok((Some(fields), None));
    }
    Ok((
        None,
        Some(VerifiedStableSegments {
            revision,
            actor: actor.to_owned(),
            status: status.to_owned(),
        }),
    ))
}

fn normalization_dependency(key: &str) -> bool {
    matches!(
        key,
        "segments"
            | "content"
            | "thinking"
            | "toolRounds"
            | "fileChanges"
            | "modifiedFileList"
            | "modifiedFiles"
    )
}

fn size(value: &impl Serialize) -> io::Result<usize> {
    serde_json::to_vec(value)
        .map(|v| v.len())
        .map_err(|_| invalid_data("Turn frame evidence cannot be encoded"))
}

impl FieldWitness {
    fn from_value(value: &Value) -> io::Result<Option<Self>> {
        let Some(depth) = crate::response_json::canonical_value_depth(value, 0)
            .filter(|depth| *depth + 4 <= crate::response_json::MAX_VALIDATED_CONTAINER_DEPTH)
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            bytes: size(value)?,
            depth,
            string: value.is_string(),
        }))
    }
}

impl ProjectionWitness {
    #[cfg(test)]
    pub(in crate::turn) fn mint(
        projection: &Map<String, Value>,
        revision: u64,
        actor: &str,
        status: &str,
    ) -> io::Result<Option<Self>> {
        Self::mint_with_stability(projection, revision, actor, status, false)
    }

    pub(in crate::turn) fn mint_after_patch(
        projection: &Map<String, Value>,
        revision: u64,
        actor: &str,
        status: &str,
        previous_stable: Option<&VerifiedStableSegments>,
        patch: &Map<String, Value>,
    ) -> io::Result<Option<Self>> {
        // The shared normalizer's proof survives only an admitted delta that
        // leaves every one of its inputs unchanged, with the same actor/status.
        let stable = revision.checked_sub(1).is_some_and(|previous| {
            previous_stable.is_some_and(|proof| proof.matches(previous, actor, status))
                && patch.get("baseRevision").and_then(Value::as_u64) == Some(previous)
                && patch.get("targetRevision").and_then(Value::as_u64) == Some(revision)
                && patch
                    .get("operations")
                    .and_then(Value::as_array)
                    .is_some_and(|operations| {
                        operations.iter().all(|operation| {
                            operation
                                .get("path")
                                .and_then(Value::as_array)
                                .and_then(|path| path.first())
                                .and_then(Value::as_str)
                                .is_some_and(|key| !normalization_dependency(key))
                        })
                    })
        });
        Self::mint_with_stability(projection, revision, actor, status, stable)
    }

    pub(in crate::turn) fn bytes(&self) -> usize {
        self.bytes
    }

    fn mint_with_stability(
        projection: &Map<String, Value>,
        revision: u64,
        actor: &str,
        status: &str,
        stable_segments_verified: bool,
    ) -> io::Result<Option<Self>> {
        let mut fields = BTreeMap::new();
        for (key, value) in projection {
            let Some(field) = FieldWitness::from_value(value)? else {
                return Ok(None);
            };
            fields.insert(key.clone(), field);
        }
        let mut witness = Self {
            version: CURRENT_WITNESS_VERSION,
            revision,
            bytes: 0,
            fields,
            stable_segments: false,
            actor: actor.to_owned(),
            status: status.to_owned(),
            guidance_repair_free: false,
            recovery_bytes: Some(size(&restart_settlement(projection))?),
        };
        witness.bytes = witness.measured_bytes()?;
        if !witness.bounded()? {
            return Ok(None);
        }
        // The shared helpers, not a caller's flag or field type, establish
        // that these semantic repairs have nothing left to do.
        witness.stable_segments = stable_segments_verified
            || crate::turn_projection_segments::is_stable_for_patch(projection, actor, status);
        witness.guidance_repair_free =
            super::require_guidance_repair_free_projection(projection).is_ok();
        Ok(Some(witness))
    }

    fn measured_bytes(&self) -> io::Result<usize> {
        let mut total = 2_usize;
        for (index, (key, field)) in self.fields.iter().enumerate() {
            total = total
                .checked_add(size(key)? + 1 + usize::from(index > 0))
                .and_then(|n| n.checked_add(field.bytes))
                .ok_or_else(|| invalid_data("Turn frame byte witness overflows"))?;
        }
        Ok(total)
    }

    fn bounded(&self) -> io::Result<bool> {
        Ok(
            self.bytes <= crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES
                && self.recovery_bytes.is_none_or(|bytes| {
                    bytes > 0 && bytes <= crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES
                })
                && size(self)? <= MAX_TURN_PROJECTION_PATCH_BYTES
                && self.fields.keys().next().is_none_or(|key| {
                    !matches!(
                        key.as_str(),
                        "$serde_json::private::RawValue" | "$serde_json::private::Number"
                    )
                }),
        )
    }

    pub(in crate::turn) fn decode(raw: &Value, revision: u64) -> io::Result<Option<Self>> {
        // Unknown evidence versions remain a reconstructible optimization miss.
        if !matches!(
            raw.get("version").and_then(Value::as_u64),
            Some(1 | 2 | 3 | CURRENT_WITNESS_VERSION)
        ) {
            return Ok(None);
        }
        let witness: Self = serde_json::from_value(raw.clone())
            .map_err(|_| invalid_data("Turn frame evidence is malformed"))?;
        if witness.revision != revision
            || (witness.version == 1 && witness.recovery_bytes.is_some())
            || !witness.bounded()?
            || witness.measured_bytes()? != witness.bytes
            || witness.fields.values().any(|field| {
                field.bytes == 0
                    || field.depth.saturating_add(4)
                        > crate::response_json::MAX_VALIDATED_CONTAINER_DEPTH
                    || (field.string && (field.bytes < 2 || field.depth != 0))
            })
        {
            return Err(invalid_data("Turn frame evidence fence or shape differs"));
        }
        Ok(Some(witness))
    }

    pub(in crate::turn) fn verify(
        &self,
        projection: &Map<String, Value>,
        actor: &str,
        status: &str,
    ) -> io::Result<Option<VerifiedStableSegments>> {
        if projection.len() != self.fields.len() {
            return Err(invalid_data("Turn frame fields differ"));
        }
        if let Some(expected) = self.recovery_bytes {
            // Verify the exact historical envelope, not an arbitrary size
            // tolerance. All options still come from the shared owner; v2 and
            // v3 measured the settlement before unproduced restart resume and
            // v2 also published a user_abort label. This adapter never
            // changes the actual settlement or supplies fast admission.
            let mut recovery = if self.version == CURRENT_WITNESS_VERSION {
                restart_settlement(projection)
            } else {
                restart_settlement_before_unproduced_resume(projection)
            };
            if size(&recovery)? != expected {
                if self.version != 2 {
                    return Err(invalid_data("Turn frame recovery bytes differ"));
                }
                recovery["evidence"] = json!("user_abort");
                if size(&recovery)? != expected {
                    return Err(invalid_data("Turn frame recovery bytes differ"));
                }
            }
        }
        for (key, value) in projection {
            if FieldWitness::from_value(value)?.as_ref() != self.fields.get(key) {
                return Err(invalid_data("Turn frame materialized field differs"));
            }
        }
        if self.guidance_repair_free
            && super::require_guidance_repair_free_projection(projection).is_err()
        {
            return Err(invalid_data("Turn frame guidance proof differs"));
        }
        if self.stable_segments && self.actor == actor && self.status == status {
            let proof = normalization_for_patch(projection, self.revision, actor, status, None)
                .ok()
                .and_then(|(_, proof)| proof)
                .ok_or_else(|| invalid_data("Turn frame segment proof differs"))?;
            return Ok(Some(proof));
        }
        Ok(None)
    }
}

pub(in crate::turn) fn classify_patch(request: &EventRecordRequest) -> bool {
    if request.terminal
        || request.slim
        || request.status != "running"
        || request.background_command_ack.is_some()
        || !request.settlement.is_empty()
        || !request.error.is_empty()
        || request.event_type != "projection_updated"
    {
        return false;
    }
    request
        .projection_patch
        .as_ref()
        .and_then(|p| p.get("operations"))
        .and_then(Value::as_array)
        .is_some_and(|operations| {
            operations.iter().all(|operation| {
                let Some(path) = operation.get("path").and_then(Value::as_array) else {
                    return false;
                };
                path.len() == 1
                    && path[0].is_string()
                    && path[0].as_str() != Some("toolRounds")
                    && matches!(
                        operation.get("op").and_then(Value::as_str),
                        Some("set" | "remove" | "append_text")
                    )
            })
        })
}

pub(in crate::turn) struct WitnessUpdate {
    pub head: ProjectionHeadDescriptor,
    pub projection_bytes: usize,
    pub recovery_bytes: Option<usize>,
}

pub(in crate::turn) fn append_from_witness(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    loaded: &LoadedTurnForAttempt,
    request: &EventRecordRequest,
    conversation_id: &str,
    turn_id: &str,
) -> io::Result<Option<WitnessUpdate>> {
    if !classify_patch(request) {
        return Ok(None);
    }
    let Some(head) = &loaded.projection_head else {
        return Ok(None);
    };
    let Some(mut witness) = head.frame_witness.clone() else {
        return Ok(None);
    };
    // A v2/v3 count describes a historical recovery envelope, which may be
    // smaller than the current one. Verify the materialized projection and
    // mint current evidence before reusing a size proof; the historical count
    // must never under-reserve a new settlement.
    if witness.version < CURRENT_WITNESS_VERSION && witness.recovery_bytes.is_some() {
        return Ok(None);
    }
    if head.text_tail.is_some()
        || !witness.guidance_repair_free
        || (request.projection_segments_stable
            && (!witness.stable_segments
                || loaded
                    .document
                    .get("actor")
                    .and_then(Value::as_str)
                    .unwrap_or("assistant")
                    != witness.actor
                || loaded
                    .document
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("running")
                    != witness.status))
    {
        return Ok(None);
    }
    let Some(patch) = request.projection_patch.as_ref() else {
        return Ok(None);
    };
    let revision = loaded.document["projectionRevision"]
        .as_u64()
        .ok_or_else(|| invalid_data("Turn frame revision is malformed"))?;
    if patch.get("baseRevision").and_then(Value::as_u64) != Some(revision) {
        return Err(typed_conflict(TurnConflictKind::ProjectionStale));
    }
    if patch.get("targetRevision").and_then(Value::as_u64) != revision.checked_add(1) {
        return Err(invalid_input(
            "Turn projection patch must advance exactly one revision",
        ));
    }
    let operations = crate::turn_projection_patch::checked_projection_patch_operations(patch)
        .map_err(|_| invalid_input("Turn projection patch is invalid"))?;
    for operation in operations {
        let Some(key) = operation
            .get("path")
            .and_then(|path| path.get(0))
            .and_then(Value::as_str)
        else {
            return Ok(None);
        };

        // A stable-segment request normalizes its *old* state before applying
        // its delta. A changed dependency invalidates the proof for next time.
        if normalization_dependency(key) {
            witness.stable_segments = false;
        }
        // These are exactly restart_settlement's projection inputs. The
        // current classifier excludes toolRounds; retain the dependency here
        // so extending it cannot accidentally reuse a stale recovery proof.
        if matches!(key, "content" | "thinking" | "toolRounds") {
            witness.recovery_bytes = None;
        }
        match operation.get("op").and_then(Value::as_str) {
            Some("set") => {
                let Some(field) =
                    FieldWitness::from_value(operation.get("value").unwrap_or(&Value::Null))?
                else {
                    return Ok(None);
                };
                witness.fields.insert(key.to_owned(), field);
            }
            Some("remove") => {
                witness.fields.remove(key);
            }
            Some("append_text") => {
                let Some(suffix) = operation.get("value").and_then(Value::as_str) else {
                    return Ok(None);
                };
                let Some(field) = witness.fields.get_mut(key).filter(|field| field.string) else {
                    return Ok(None);
                };
                field.bytes = field
                    .bytes
                    .checked_add(size(&suffix)?.saturating_sub(2))
                    .ok_or_else(|| invalid_data("Turn frame text bytes overflow"))?;
            }
            _ => return Ok(None),
        }
    }
    witness.revision = revision
        .checked_add(1)
        .ok_or_else(|| invalid_data("Turn frame revision overflows"))?;
    witness.bytes = witness.measured_bytes()?;
    if !witness.bounded()? {
        return Ok(None);
    }
    // Supply the ordinary validator's exact recovery count near its ceiling.
    // Legacy or invalidated evidence still materializes there. The compact
    // Turn envelope may itself be large; measure it instead of estimating.
    let mut envelope = loaded.document.clone();
    envelope.remove("projection");
    envelope.remove("_projectionHead");
    envelope.insert("projectionRevision".into(), json!(witness.revision));
    envelope.insert("status".into(), json!(request.status));
    envelope.insert("settlement".into(), json!(request.settlement));
    envelope.insert("updatedAt".into(), json!(request.now_ms));
    let reserve = MAX_LEGACY_DOCUMENT_BYTES + MAX_TIMING_TRACE_PERSISTED_BYTES + 1024;
    let materialized = witness
        .bytes
        .saturating_add(size(&envelope)?)
        .saturating_add(b",\"projection\":".len());
    let limit = crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES;
    if materialized
        .saturating_add(witness.bytes)
        .saturating_add(reserve)
        > limit
        && witness.recovery_bytes.is_none()
    {
        return Ok(None);
    }
    let reserve = reserve.max(witness.recovery_bytes.unwrap_or(0).saturating_add(1024));
    if materialized.saturating_add(reserve) > limit {
        return Ok(None);
    }
    let next_count = head.patch_count + 1;
    let next_bytes = head
        .patch_bytes
        .checked_add(size(patch)?)
        .ok_or_else(|| invalid_data("Turn frame patch bytes overflow"))?;
    if next_count > MAX_TURN_PROJECTION_HEAD_PATCHES || next_bytes > MAX_TURN_PROJECTION_PATCH_BYTES
    {
        return Ok(None);
    }
    let mut next = head.clone();
    next.patch_count = next_count;
    next.patch_bytes = next_bytes;
    let projection_bytes = witness.bytes;
    let recovery_bytes = witness.recovery_bytes;
    next.frame_witness = Some(witness);
    store_projection_head_patch(
        database,
        transaction,
        conversation_id,
        turn_id,
        &next,
        patch,
        request.now_ms,
    )?;
    Ok(Some(WitnessUpdate {
        head: next,
        projection_bytes,
        recovery_bytes,
    }))
}
