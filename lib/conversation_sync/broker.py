"""Low-latency wakeup broker backed by Rust `BrokerState`."""

from __future__ import annotations

import asyncio
from collections.abc import Callable, Mapping
import threading
from typing import Any

from lib.conversation_sync import _rust_bridge as _rb
from lib.log import get_logger
from lib.observability import record_stream_admission
from lib.storage.commit_events import subscribe_committed_events
from runtime_guards import resolve_resource_budget

logger = get_logger(__name__)
_br = _rb.op("broker")
_enc = _rb.encode_for_validation


class ConversationWakeSubscription:
    def __init__(
        self, broker: "ConversationWakeBroker", key: tuple[str, str], *,
        principal_key: str, stream_client_id: str, stream_generation: int, sub_id: int,
    ) -> None:
        self._broker, self._key, self._sub_id = broker, key, sub_id
        self.conversation_id, self.principal_key = key[1], principal_key
        self.stream_client_id, self.stream_generation = stream_client_id, stream_generation
        self._loop = asyncio.get_running_loop()
        self._queue: asyncio.Queue[None] = asyncio.Queue(maxsize=1)
        self._state_lock = threading.Lock()
        self._wake_pending = self._closed = False
        self._close_reason = ""
        self._close_callbacks: list[Callable[[], None]] = []
        self._body_start_deadline: asyncio.TimerHandle | None = None

    @property
    def closed(self) -> bool:
        with self._state_lock:
            return self._closed

    @property
    def close_reason(self) -> str:
        with self._state_lock:
            return self._close_reason

    def _wake_on_loop(self) -> None:
        if not self._closed and not self._queue.full():
            self._queue.put_nowait(None)

    def _signal_close_on_loop(self) -> None:
        while not self._queue.empty():
            try:
                self._queue.get_nowait()
            except asyncio.QueueEmpty:
                break
        self._queue.put_nowait(None)

    def wake(self) -> None:
        with self._state_lock:
            if self._closed or self._wake_pending:
                return
            self._wake_pending = True
        try:
            self._loop.call_soon_threadsafe(self._wake_on_loop)
        except RuntimeError:
            self.close()

    async def wait(self, timeout_seconds: float) -> bool:
        if self.closed:
            return False
        try:
            async with asyncio.timeout(timeout_seconds):
                await self._queue.get()
                with self._state_lock:
                    self._wake_pending = False
                    return not self._closed
        except TimeoutError:
            return False

    def add_close_callback(self, callback: Callable[[], None]) -> None:
        with self._state_lock:
            run_now = self._closed
            if not run_now:
                self._close_callbacks.append(callback)
        if run_now:
            self._release(callback)

    @staticmethod
    def _release(callback: Callable[[], None]) -> None:
        try:
            callback()
        except Exception as exc:
            logger.warning("Conversation stream close callback failed: %s", exc, exc_info=True)

    def arm_body_start_deadline(self, timeout_seconds: float) -> None:
        handle = self._loop.call_later(max(0.01, float(timeout_seconds)), self.close, "body_start_timeout")
        with self._state_lock:
            cancel_new = self._closed
            previous = None if cancel_new else self._body_start_deadline
            if not cancel_new:
                self._body_start_deadline = handle
        if previous is not None:
            previous.cancel()
        if cancel_new:
            handle.cancel()

    def mark_body_started(self) -> None:
        with self._state_lock:
            handle, self._body_start_deadline = self._body_start_deadline, None
        if handle is not None:
            handle.cancel()

    def close(self, reason: str = "closed") -> bool:
        with self._state_lock:
            if self._closed:
                return False
            self._closed, self._close_reason = True, str(reason or "closed")
            callbacks, deadline = tuple(self._close_callbacks), self._body_start_deadline
            self._close_callbacks.clear()
            self._body_start_deadline = None
        if deadline is not None:
            deadline.cancel()
        self._broker._unsubscribe(self)
        try:
            self._loop.call_soon_threadsafe(self._signal_close_on_loop)
        except RuntimeError:
            pass
        for callback in callbacks:
            self._release(callback)
        return True


class ConversationWakeBroker:
    def __init__(self, *, owner_history_capacity: int | None = None) -> None:
        self._lock = threading.RLock()
        self._by_id: dict[int, ConversationWakeSubscription] = {}
        self._next_sub_id = self._broker_id = 0
        self._broker_epoch = -1
        self._owner_history_capacity = (
            max(1, int(owner_history_capacity))
            if owner_history_capacity is not None
            else max(128, resolve_resource_budget("TOFU_BROWSER_CLIENT_REGISTRY_CAPACITY", maximum=8192))
        )
        self._scope_listeners: tuple[Callable[[list[dict] | None], None], ...] = ()

    def _ensure_broker_locked(self) -> int:
        epoch = _rb.daemon_epoch()
        if self._broker_epoch != epoch or not self._broker_id:
            resync = [
                {"subId": sid, "userId": s._key[0], "conversationId": s._key[1],
                 "principalKey": s.principal_key, "streamClientId": s.stream_client_id,
                 "streamGeneration": int(s.stream_generation)}
                for sid, s in self._by_id.items()
            ]
            self._broker_id = int(_br("create_broker", capacity=self._owner_history_capacity, resync=resync)["id"])
            self._broker_epoch = _rb.daemon_epoch()
        return self._broker_id

    def add_scope_listener(self, listener: Callable[[list[dict] | None], None]) -> None:
        with self._lock:
            if listener not in self._scope_listeners:
                self._scope_listeners = (*self._scope_listeners, listener)

    def remove_scope_listener(self, listener: Callable[[list[dict] | None], None]) -> None:
        with self._lock:
            self._scope_listeners = tuple(item for item in self._scope_listeners if item != listener)

    def subscribe(
        self, user_id: Any, conversation_id: str, *,
        principal_key: str = "", stream_client_id: str = "", stream_generation: int = 0,
    ) -> ConversationWakeSubscription:
        uid, cid = str(user_id), str(conversation_id)
        principal = principal_key or f"owner:{uid}"
        previous: ConversationWakeSubscription | None = None
        with self._lock:
            self._next_sub_id += 1
            sub_id = self._next_sub_id
            subscription = ConversationWakeSubscription(
                self, (uid, cid), principal_key=principal,
                stream_client_id=stream_client_id, stream_generation=stream_generation, sub_id=sub_id,
            )
            res = _br(
                "broker_subscribe", id=self._ensure_broker_locked(), user_id=uid, conversation_id=cid,
                principal_key=principal, stream_client_id=stream_client_id,
                stream_generation=int(stream_generation), subscription_id=sub_id,
            )
            stale = bool(res["stale"])
            if res["superseded"] is not None:
                previous = self._by_id.get(int(res["superseded"]))
            if not stale:
                self._by_id[sub_id] = subscription
        if stale:
            record_stream_admission("conversation-sync", "stale")
            subscription.close("stale_generation")
        elif previous is not None:
            record_stream_admission("conversation-sync", "superseded")
            previous.close("superseded")
        return subscription

    def _unsubscribe(self, subscription: ConversationWakeSubscription) -> None:
        with self._lock:
            self._by_id.pop(subscription._sub_id, None)
            if self._broker_id and self._broker_epoch == _rb.daemon_epoch():
                _br("broker_unsubscribe", id=self._broker_id, subscription_id=subscription._sub_id)

    def snapshot(self) -> dict[str, int]:
        with self._lock:
            return dict(_br("broker_snapshot", id=self._ensure_broker_locked()))

    def invalidate(self, scopes: list[dict] | None) -> None:
        with self._lock:
            ids = _br("broker_invalidate_targets", id=self._ensure_broker_locked(),
                      scopes=None if scopes is None else [_enc(dict(s)) for s in scopes])
            subscribers = tuple(self._by_id[i] for i in ids if i in self._by_id)
            listeners = self._scope_listeners
        for s in subscribers:
            s.wake()
        for listener in listeners:
            try:
                listener(None if scopes is None else list(scopes))
            except Exception:
                logger.warning("Conversation scope listener failed", exc_info=True)

    def wake(self, user_id: Any, conversation_id: str, sequence: int | None) -> None:
        with self._lock:
            if not self._by_id:
                return
            ids = _br("broker_wake_targets", id=self._ensure_broker_locked(),
                      user_id=str(user_id), conversation_id=str(conversation_id), sequence=sequence)
            subscribers = tuple(self._by_id[i] for i in ids if i in self._by_id)
        for s in subscribers:
            s.wake()


broker = ConversationWakeBroker()


def _on_committed_events(carriers: tuple[Mapping[str, Any], ...]) -> None:
    if not carriers:
        return
    for item in _br("coalesce_committed_events", carriers=[_enc(dict(c)) for c in carriers]):
        user_id, conversation_id = item["userId"], item["conversationId"]
        broker.wake(user_id, conversation_id, int(item["sequence"]))
        try:
            from lib.agent_core.push import push_event
            push_event("notify", conversation_id, item["frame"], user_id=user_id)
        except Exception as exc:
            logger.warning("Conversation invalidation publish failed conv=%s: %s", conversation_id, exc)


def observe_delivery_frame(frame: Mapping[str, Any]) -> None:
    res = _br("parse_delivery_frame", frame=_enc(dict(frame)))
    if res["status"] == "invalid_cursor":
        logger.warning("Ignored malformed conversation invalidation cursor")
    elif res["status"] == "wake":
        broker.wake(res["userId"], res["conversationId"], int(res["sequence"]))


_unsubscribe_storage = subscribe_committed_events(_on_committed_events)
from lib.agent_core.push import hub as _push_hub  # noqa: E402
_push_hub.add_delivery_listener(observe_delivery_frame)

__all__ = ["ConversationWakeBroker", "ConversationWakeSubscription", "broker"]
