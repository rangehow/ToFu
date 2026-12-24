//! Private IR response certificates, sparse slot table, and result extraction.

use std::io;

use super::helpers::invalid_input;
use super::slots::SparseSlotValues;
use super::types::{TransactionIr, TransactionIrResult, TransactionIrStep};

/// The bytes cannot be mutated while their parser/encoder certificate survives.
/// Raw/literal/replay results never acquire a certificate by operation name.
#[derive(Clone, Debug)]
pub(crate) struct IrResponse {
    pub(super) bytes: Vec<u8>,
    json_proven: bool,
    pub(super) receipt_cacheable_proven: bool,
    snapshot_stable: Option<crate::query_result_cache::Admission>,
    pub(super) snapshot_read_complete: bool,
}
impl IrResponse {
    pub(crate) fn unverified(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            json_proven: false,
            receipt_cacheable_proven: false,
            snapshot_stable: None,
            snapshot_read_complete: false,
        }
    }
    pub(crate) fn json_proven(&self) -> bool {
        self.json_proven
    }
    pub(crate) fn snapshot_stable(&self) -> bool {
        self.snapshot_stable.is_some()
    }
    pub(crate) fn cache_admission(&self) -> Option<crate::query_result_cache::Admission> {
        self.snapshot_stable
    }
    pub(crate) fn certify_snapshot_stable(&mut self, ir: &TransactionIr) {
        // compile_records binds this operation's key only from request scope,
        // namespace and key. A pure storage step alone cannot certify a future
        // compiler that selects its document from a clock or another live input.
        let deterministic_record = ir.operation == "record.get"
            && matches!((&ir.steps[..], &ir.result),
                ([TransactionIrStep::VersionedDocumentGet { slot, .. }],
                 TransactionIrResult::SlotOrLiteral { slot: result, missing })
                    if slot == result && missing == b"null");
        // Snapshot fields come from the same entity root, including the
        // execution epoch, attempts and phase head. A deadline-shortened window
        // is request-dependent and must never become a reusable response.
        let complete_snapshot = self.snapshot_read_complete
            && ir.operation == "turn.sync.snapshot"
            && matches!((&ir.steps[..], &ir.result),
                ([TransactionIrStep::TurnSyncSnapshot { slot, .. }],
                 TransactionIrResult::SlotOrLiteral { slot: result, missing })
                    if slot == result && missing == b"null");
        // Single-step deterministic read-only queries whose output depends only
        // on the immutable entity snapshot and request payload.
        let deterministic_keyed = matches!(
            (ir.operation.as_str(), &ir.steps[..], &ir.result),
            (
                "conversation.count",
                [TransactionIrStep::ConversationCount { slot }],
                TransactionIrResult::SlotOrLiteral {
                    slot: result,
                    missing,
                }
            ) if slot == result && missing.is_empty()
        );
        let deterministic_snapshot = matches!(
            (ir.operation.as_str(), &ir.steps[..], &ir.result),
            (
                "conversation.get",
                [TransactionIrStep::ConversationGet { slot, .. }],
                TransactionIrResult::SlotOrLiteral {
                    slot: result,
                    missing,
                }
            ) if slot == result && missing == b"null"
        ) || matches!(
            (ir.operation.as_str(), &ir.steps[..], &ir.result),
            (
                "conversation.list",
                [TransactionIrStep::ConversationList { slot, .. }],
                TransactionIrResult::SlotOrLiteral {
                    slot: result,
                    missing,
                }
            ) if slot == result && missing.is_empty()
        ) || matches!(
            (ir.operation.as_str(), &ir.steps[..], &ir.result),
            (
                "record.list",
                [TransactionIrStep::VersionedDocumentList { slot, .. }],
                TransactionIrResult::SlotOrLiteral {
                    slot: result,
                    missing,
                }
            ) if slot == result && missing == b"[]"
        );
        let is_query = ir.operation_kind
            == crate::generated_storage_operations::StorageOperationKind::Query
            && ir.command_effects.is_none();
        self.snapshot_stable = if !is_query {
            None
        } else if deterministic_record || deterministic_keyed {
            Some(crate::query_result_cache::Admission::RepeatedKey)
        } else if complete_snapshot || deterministic_snapshot {
            Some(crate::query_result_cache::Admission::RepeatedSnapshot)
        } else {
            None
        };
        // The selected absence/empty literal is a complete canonical scalar.
        // This proves only these exact bytes, never a general unverified response.
        if self.snapshot_stable.is_some() && (self.bytes == b"null" || self.bytes == b"[]") {
            self.json_proven = true;
        }
    }
    // Only the private dispatch certificate reconstructs this immutable proof.
    pub(crate) fn from_snapshot_cache(
        bytes: Vec<u8>,
        admission: crate::query_result_cache::Admission,
    ) -> Self {
        Self {
            bytes,
            json_proven: true,
            receipt_cacheable_proven: false,
            snapshot_stable: Some(admission),
            snapshot_read_complete: false,
        }
    }

    pub(super) fn from_encoded(response: crate::response_json::EncodedResponse) -> Self {
        let json_proven = response.json_proven();
        Self {
            bytes: response.into_bytes(),
            json_proven,
            receipt_cacheable_proven: false,
            snapshot_stable: None,
            snapshot_read_complete: false,
        }
    }
    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}
impl std::ops::Deref for IrResponse {
    type Target = Vec<u8>;
    fn deref(&self) -> &Self::Target {
        &self.bytes
    }
}

/// Every mutable slot access invalidates its certificate before exposing bytes.
/// Sparse cells preserve condition/dataflow behavior without reserving unused slots.
pub(super) struct IrSlots {
    pub(super) bytes: SparseSlotValues<Option<Option<Vec<u8>>>>,
    pub(super) json_proven: SparseSlotValues<bool>,
    pub(super) receipt_cacheable_proven: SparseSlotValues<bool>,
}
impl IrSlots {
    pub(super) fn new() -> Self {
        Self {
            bytes: SparseSlotValues::new(),
            json_proven: SparseSlotValues::new(),
            receipt_cacheable_proven: SparseSlotValues::new(),
        }
    }
    pub(super) fn set_projection(
        &mut self,
        slot: usize,
        projection: Option<crate::versioned_document::DocumentProjection>,
    ) {
        self.set_response(
            slot,
            projection.map(|value| {
                let json_proven = value.json_proven();
                IrResponse {
                    bytes: value.into_bytes(),
                    json_proven,
                    receipt_cacheable_proven: false,
                    snapshot_stable: None,
                    snapshot_read_complete: false,
                }
            }),
        );
    }

    pub(super) fn set_response(&mut self, slot: usize, response: Option<IrResponse>) {
        self.receipt_cacheable_proven[slot] = false;
        self.json_proven[slot] = response.as_ref().is_some_and(|value| value.json_proven());
        self.bytes[slot] = Some(response.map(IrResponse::into_bytes));
    }
}
impl IrSlots {
    pub(super) fn set_settled_append_response(
        &mut self,
        slot: usize,
        response: crate::turn::SettledAppendResponse,
    ) {
        self.bytes[slot] = Some(Some(response.into_bytes()));
        self.json_proven[slot] = false;
        self.receipt_cacheable_proven[slot] = true;
    }
}
impl std::ops::Deref for IrSlots {
    type Target = SparseSlotValues<Option<Option<Vec<u8>>>>;
    fn deref(&self) -> &Self::Target {
        &self.bytes
    }
}
impl std::ops::Index<usize> for IrSlots {
    type Output = Option<Option<Vec<u8>>>;
    fn index(&self, index: usize) -> &Self::Output {
        &self.bytes[index]
    }
}
impl std::ops::IndexMut<usize> for IrSlots {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        self.json_proven[index] = false;
        self.receipt_cacheable_proven[index] = false;
        &mut self.bytes[index]
    }
}

/// Final extraction transfers the selected immutable allocation after every IR
/// step has finished. The certificate follows those exact bytes, and the slot
/// is invalidated before its allocation leaves the execution frame.
pub(super) fn result_bytes(
    result: &TransactionIrResult,
    slots: &mut IrSlots,
) -> io::Result<IrResponse> {
    let _extract =
        crate::fsync_stats::StageTimer::diagnostic(crate::fsync_stats::STAGE_IR_RESULT_EXTRACT);
    match result {
        TransactionIrResult::Literal(value) => {
            crate::request_profile::work(
                crate::request_profile::Work::IrResultCopiedBytes,
                value.len() as u64,
            );
            Ok(IrResponse::unverified(value.clone()))
        }
        TransactionIrResult::SlotOrLiteral { slot, missing } => {
            let index = *slot;
            let proven = slots.json_proven.get(index).copied().unwrap_or(false);
            let receipt_cacheable_proven = slots
                .receipt_cacheable_proven
                .get(index)
                .copied()
                .unwrap_or(false);
            let value = slots
                .bytes
                .get_mut(index)
                .and_then(Option::take)
                .ok_or_else(|| invalid_input("Transaction IR result slot is unavailable"))?;
            slots.json_proven[index] = false;
            slots.receipt_cacheable_proven[index] = false;
            Ok(match value {
                Some(bytes) => {
                    crate::request_profile::work(
                        crate::request_profile::Work::IrResultMovedBytes,
                        bytes.len() as u64,
                    );
                    IrResponse {
                        bytes,
                        json_proven: proven,
                        receipt_cacheable_proven,
                        snapshot_stable: None,
                        snapshot_read_complete: false,
                    }
                }
                None => {
                    crate::request_profile::work(
                        crate::request_profile::Work::IrResultCopiedBytes,
                        missing.len() as u64,
                    );
                    IrResponse::unverified(missing.clone())
                }
            })
        }
        TransactionIrResult::SlotArray { slots: selected } => {
            let mut values = Vec::with_capacity(selected.len());
            for slot in selected {
                let value = slots
                    .bytes
                    .get_mut(*slot)
                    .and_then(Option::take)
                    .ok_or_else(|| invalid_input("Transaction IR result slot is unavailable"))?;
                slots.json_proven[*slot] = false;
                slots.receipt_cacheable_proven[*slot] = false;
                values.push(value);
            }
            let length = values
                .iter()
                .map(|value| value.as_ref().map_or(4, Vec::len) + 1)
                .sum::<usize>()
                + 1;
            let mut bytes = Vec::with_capacity(length);
            bytes.push(b'[');
            for (index, value) in values.into_iter().enumerate() {
                if index > 0 {
                    bytes.push(b',');
                }
                bytes.extend_from_slice(value.as_deref().unwrap_or(b"null"));
            }
            bytes.push(b']');
            crate::request_profile::work(
                crate::request_profile::Work::IrResultCopiedBytes,
                bytes.len() as u64,
            );
            Ok(IrResponse::unverified(bytes))
        }
    }
}
