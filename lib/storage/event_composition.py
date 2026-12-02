"""Pure native-advertised event composition costs, separate from admission.

Budget validation executes in pure Rust (`packages/tofu-storage-ops`).
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass

from lib.storage._ops_rust_bridge import call as _ops_call
from tofu_db.generated_v2 import NATIVE_EVENT_BATCH_COMPOSITION_CONTRACT


@dataclass(frozen=True, slots=True)
class EventBatchCompositionBudget:
    maximum_carried_payload_bytes: int
    transaction_headroom_bytes: int
    stream_segment_header_bytes: int
    stream_event_header_bytes: int
    event_envelope_bytes: int
    metadata_base_bytes: int
    metadata_task_id_copies: int
    metadata_type_copies: int

    @property
    def composition_byte_capacity(self) -> int:
        return self.maximum_carried_payload_bytes - self.transaction_headroom_bytes

    def estimate(self, raw_event_json_bytes: int, task_id_bytes: int,
                 event_type_bytes: int, logical_type_bytes: int) -> int:
        return (raw_event_json_bytes + self.event_envelope_bytes
                + self.stream_segment_header_bytes + task_id_bytes
                + self.stream_event_header_bytes + event_type_bytes
                + self.metadata_base_bytes
                + self.metadata_task_id_copies * task_id_bytes
                + self.metadata_type_copies * logical_type_bytes)


def native_event_batch_composition_budget(value: object) -> EventBatchCompositionBudget | None:
    """Absent/unknown/malformed declarations keep legacy wire grouping."""
    if not isinstance(value, Mapping):
        return None
    try:
        nums = _ops_call('storage.event_composition.budget', {
            'value': dict(value),
            'contract': NATIVE_EVENT_BATCH_COMPOSITION_CONTRACT,
        })
    except (TypeError, ValueError):
        return None
    if nums is None:
        return None
    return EventBatchCompositionBudget(*nums)
