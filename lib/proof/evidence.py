"""Evidence collectors: one read-only adapter per existing authority (pure logic Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from .digests import sha256_digest
from .errors import _call_proof

logger = get_logger(__name__)


def read_turn_trace_document(task_id: str, owner_user_id: int):
    from lib.tasks_pkg.turn_trace import read_persisted_task_trace
    document = read_persisted_task_trace(task_id, user_id=owner_user_id)
    return dict(document) if isinstance(document, dict) else None


def file_receipt_fact(task_id: str, metadata: dict):
    return _call_proof('proof.file_receipt_fact', {'task_id': task_id, 'metadata': metadata})


def collect_file_receipt_digest(task_id: str, owner_user_id: int):
    from lib.tasks_pkg.durable_chat_replay import load_durable_chat_task
    snapshot = load_durable_chat_task(task_id, user_id=owner_user_id)
    metadata = snapshot.metadata if (snapshot is not None and isinstance(snapshot.metadata, dict)) else None
    if metadata is None:
        return None
    fact = file_receipt_fact(task_id, metadata)
    return sha256_digest(fact) if fact is not None else None


def collect_request_round_digest(task_id: str, owner_user_id: int, round_num, turn: str):
    from lib.tasks_pkg.request_inspector import get_request_payload
    payload = get_request_payload(
        task_id, round_num, turn=turn or '', kind='request', user_id=owner_user_id)
    if not isinstance(payload, dict):
        return None
    return sha256_digest(round_projection(payload))


def round_projection(payload: dict) -> dict:
    return _call_proof('proof.round_projection', {'payload': payload})


def enumerate_request_rounds(task_id: str):
    from lib.tasks_pkg.request_inspector import fold_request_log
    return _call_proof('proof.extract_request_rounds', {'folded': fold_request_log(task_id)})


def server_evidence_resolver(owner_user_id: int):
    def resolve(item: dict):
        kind = item.get('kind')
        ref = item.get('ref') if isinstance(item.get('ref'), dict) else {}
        task_id = ref.get('taskId')
        if not isinstance(task_id, str) or not task_id:
            return None
        try:
            if kind == 'turn_trace':
                document = read_turn_trace_document(task_id, owner_user_id)
                return sha256_digest(document) if document is not None else None
            if kind == 'file_receipt':
                return collect_file_receipt_digest(task_id, owner_user_id)
            if kind == 'request_round':
                return collect_request_round_digest(
                    task_id, owner_user_id, ref.get('roundNum'), ref.get('turn') or '')
        except Exception as exc:
            logger.debug('resolve evidence failed: %s', exc)
            return None
        return None
    return resolve
