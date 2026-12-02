"""Owner-aware registry for blocking human decisions (single-path Rust codecs)."""

from __future__ import annotations

from dataclasses import dataclass, field
import threading
from typing import Generic, TypeVar

from lib.human_gate_contract import require_human_gate_request_id
from lib.identity import require_user_id
from lib.log import get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge

logger = get_logger(__name__)

ResponseT = TypeVar('ResponseT')

_REQ_FLAG_KIND = 'human-gate-req'
_ANS_FLAG_KIND = 'human-gate-ans'
_FLAG_TTL_S = 6 * 3600.0
_MAX_ANSWER_BYTES = 16384


def _distributed_mode() -> bool:
    from runtime_guards import load_deployment_configuration
    try:
        return load_deployment_configuration().mode == 'distributed'
    except Exception as e:
        logger.debug('[HumanGate] deployment probe failed: %s', e)
        return False


def _flag_key(kind: str, request_id: str) -> str:
    return f'{kind}:{request_id}'


GATE_STDIN = 'stdin'
GATE_GUIDANCE = 'guidance'
GATE_WRITE_APPROVAL = 'write_approval'
_VALID_GATE_KINDS = frozenset({GATE_STDIN, GATE_GUIDANCE, GATE_WRITE_APPROVAL})


@dataclass
class HumanGateEntry(Generic[ResponseT]):
    owner_user_id: int
    durable_scope: tuple[str, str] | None = None
    event: threading.Event = field(default_factory=threading.Event)
    resolved: bool = False
    response: ResponseT | None = None


@dataclass(frozen=True)
class HumanGateResolution(Generic[ResponseT]):
    found: bool
    resolved: bool
    response: ResponseT | None = None


class OwnedHumanGateRegistry:
    """Thread-safe first-resolution-wins registry; only duplicates refuse."""

    def __init__(self) -> None:
        self._entries: dict[tuple[str, str], HumanGateEntry[object]] = {}
        self._lock = threading.Lock()

    @staticmethod
    def _key(kind: str, request_id: object) -> tuple[str, str]:
        if kind not in _VALID_GATE_KINDS:
            raise ValueError(f'unknown human gate kind: {kind!r}')
        return kind, require_human_gate_request_id(request_id, field=f'{kind} request id')

    def register(
        self, kind: str, request_id: object, *, owner_user_id: object,
        durable_scope: tuple[str, str] | None = None,
    ) -> HumanGateEntry[object] | None:
        key = self._key(kind, request_id)
        owner = require_user_id(owner_user_id, context=f'{kind} request owner')
        entry: HumanGateEntry[object] = HumanGateEntry(owner_user_id=owner, durable_scope=durable_scope)
        with self._lock:
            if key in self._entries:
                return None
            self._entries[key] = entry
        if _distributed_mode():
            try:
                from lib.runtime.runtime_state_store import get_store
                flag_val = _bridge.call('lifecycle_and_delivery.human_gate_encode_request_flag', {
                    'owner': owner, 'durable_scope': list(durable_scope) if durable_scope else None,
                })
                get_store().set_value(_REQ_FLAG_KIND, _flag_key(*key), flag_val, _FLAG_TTL_S)
            except Exception as e:
                logger.debug('[HumanGate] request-flag plant failed: %s', e)
        return entry

    def owned_durable_scope(self, kind: str, request_id: object, *, owner_user_id: object):
        key = self._key(kind, request_id)
        owner = require_user_id(owner_user_id, context='human gate scope owner')
        with self._lock:
            entry = self._entries.get(key)
            if entry is not None:
                return entry.durable_scope if entry.owner_user_id == owner else None
        if _distributed_mode():
            try:
                from lib.runtime.runtime_state_store import get_store
                value = get_store().get_value(_REQ_FLAG_KIND, _flag_key(*key))
            except Exception as error:
                logger.warning('[HumanGate] durable scope lookup failed: %s', error)
                raise
            parsed = _bridge.call('lifecycle_and_delivery.human_gate_parse_durable_scope', {
                'raw_value': value if isinstance(value, str) else None, 'owner': owner,
            })
            if parsed is not None:
                return parsed[0], parsed[1]
        return None

    def resolve(
        self, kind: str, request_id: object, *, owner_user_id: object, response: object,
    ) -> bool:
        key = self._key(kind, request_id)
        owner = require_user_id(owner_user_id, context=f'{kind} response owner')
        with self._lock:
            entry = self._entries.get(key)
            if entry is None or entry.owner_user_id != owner or entry.resolved:
                if entry is None:
                    return self._resolve_cross_replica(key, owner=owner, response=response)
                return False
            entry.resolved = True
            entry.response = response
            entry.event.set()
            return True

    def _resolve_cross_replica(
        self, key: tuple[str, str], *, owner: int, response: object,
    ) -> bool:
        if not _distributed_mode():
            return False
        flag_key = _flag_key(*key)
        try:
            from lib.runtime.runtime_state_store import get_store
            store = get_store()
            pending_owner = store.get_value(_REQ_FLAG_KIND, flag_key)
            if not _bridge.call('lifecycle_and_delivery.human_gate_check_pending_owner', {
                'pending_owner': pending_owner, 'owner': owner, 'allow_missing': True,
            }, sanitize=True):
                return False
            encoded = _bridge.call('lifecycle_and_delivery.human_gate_encode_answer_payload', {
                'owner': owner, 'response': response, 'max_bytes': _MAX_ANSWER_BYTES,
            })
            if not encoded['ok']:
                logger.warning('[HumanGate] cross-replica answer for %s exceeds %d bytes; refused',
                               flag_key, _MAX_ANSWER_BYTES)
                return False
            planted = store.set_value_nx(_ANS_FLAG_KIND, flag_key, encoded['payload'], _FLAG_TTL_S)
        except Exception as e:
            logger.debug('[HumanGate] cross-replica resolve failed for %s: %s', flag_key, e)
            return False
        if planted:
            logger.info('[HumanGate] cross-replica resolve planted for %s (owner=%s)', flag_key, owner)
        return planted

    def poll_store_resolution(
        self, kind: str, request_id: object, entry: HumanGateEntry[object],
    ) -> bool:
        if not _distributed_mode():
            return False
        key = self._key(kind, request_id)
        flag_key = _flag_key(*key)
        try:
            from lib.runtime.runtime_state_store import get_store
            store = get_store()
            raw = store.get_value(_ANS_FLAG_KIND, flag_key)
        except Exception as e:
            logger.debug('[HumanGate] answer probe failed for %s: %s', flag_key, e)
            return False
        if raw is None:
            return False
        decoded = _bridge.call('lifecycle_and_delivery.human_gate_decode_answer_payload', {
            'raw': raw if isinstance(raw, str) else None, 'expected_owner': entry.owner_user_id,
        })
        if not decoded['valid']:
            logger.debug('[HumanGate] malformed answer for %s', flag_key)
            return False
        with self._lock:
            current = self._entries.get(key)
            if current is not entry or current.resolved:
                return current is entry and current.resolved
            if not decoded['owner_matches']:
                return False
            entry.resolved = True
            entry.response = decoded['response']
            entry.event.set()
        try:
            store.delete_value(_ANS_FLAG_KIND, flag_key)
        except Exception as e:
            logger.debug('[HumanGate] answer-flag cleanup failed for %s: %s', flag_key, e)
        return True

    def _drop_request_flag(self, key: tuple[str, str]) -> None:
        if not _distributed_mode():
            return
        try:
            from lib.runtime.runtime_state_store import get_store
            get_store().delete_value(_REQ_FLAG_KIND, _flag_key(*key))
        except Exception as e:
            logger.debug('[HumanGate] request-flag cleanup failed: %s', e)

    def take(
        self, kind: str, request_id: object, entry: HumanGateEntry[object],
    ) -> HumanGateResolution[object]:
        key = self._key(kind, request_id)
        with self._lock:
            current = self._entries.get(key)
            if current is not entry:
                return HumanGateResolution(found=False, resolved=False)
            self._entries.pop(key, None)
        self._drop_request_flag(key)
        return HumanGateResolution(found=True, resolved=current.resolved, response=current.response)

    def discard_unresolved(
        self, kind: str, request_id: object, entry: HumanGateEntry[object],
    ) -> bool:
        key = self._key(kind, request_id)
        with self._lock:
            current = self._entries.get(key)
            if current is not entry or current.resolved:
                return False
            self._entries.pop(key, None)
        self._drop_request_flag(key)
        return True

    def is_pending(self, kind: str, request_id: object, *, owner_user_id: object) -> bool:
        key = self._key(kind, request_id)
        owner = require_user_id(owner_user_id, context=f'{kind} pending-query owner')
        with self._lock:
            entry = self._entries.get(key)
            if entry is not None and entry.owner_user_id == owner:
                return True
        if not _distributed_mode():
            return False
        try:
            from lib.runtime.runtime_state_store import get_store
            pending_owner = get_store().get_value(_REQ_FLAG_KIND, _flag_key(*key))
        except Exception as e:
            logger.debug('[HumanGate] pending probe failed: %s', e)
            return False
        return bool(_bridge.call('lifecycle_and_delivery.human_gate_check_pending_owner', {
            'pending_owner': pending_owner, 'owner': owner, 'allow_missing': False,
        }, sanitize=True))

    def __len__(self) -> int:
        with self._lock:
            return len(self._entries)


human_gate_registry = OwnedHumanGateRegistry()

__all__ = [
    'GATE_GUIDANCE', 'GATE_STDIN', 'GATE_WRITE_APPROVAL',
    'HumanGateEntry', 'HumanGateResolution', 'OwnedHumanGateRegistry',
    'human_gate_registry',
]
