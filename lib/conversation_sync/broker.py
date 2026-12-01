"""Low-latency wakeup broker for the durable conversation change log.

Owner-generation LRU admission, committed-event coalescing, and cross-replica
invalidation frame validation execute in `packages/tofu-conversation-sync`.
"""

from __future__ import annotations

import asyncio
from collections import OrderedDict, defaultdict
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


def _scope(user_id: Any, conversation_id: str) -> tuple[str, str]:
    return str(user_id), str(conversation_id)


class ConversationWakeSubscription:
    def __init__(
        self, broker: "ConversationWakeBroker", key: tuple[str, str], *,
        principal_key: str, stream_client_id: str, stream_generation: int, sub_id: int,
    ) -> None:
        self._broker, self._key, self._sub_id = broker, key, sub_id
        self.conversation_id = key[1]
        self.principal_key = principal_key
        self.stream_client_id = stream_client_id
        self.stream_generation = stream_generation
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
        previous: asyncio.TimerHandle | None = None
        with self._state_lock:
            cancel_new = self._closed
            if not cancel_new:
                previous, self._body_start_deadline = self._body_start_deadline, handle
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
            callbacks = tuple(self._close_callbacks)
            self._close_callbacks.clear()
            deadline, self._body_start_deadline = self._body_start_deadline, None
        if deadline is not None:
            deadline.cancel()
        self._broker._unsubscribe(self._key, self)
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
        self._subscriptions: dict[tuple[str, str], set[ConversationWakeSubscription]] = defaultdict(set)
        self._principal_subscriptions: dict[str, OrderedDict[ConversationWakeSubscription, None]] = defaultdict(OrderedDict)
        self._by_id: dict[int, ConversationWakeSubscription] = {}
        self._next_sub_id = self._tracker_id = 0
        self._tracker_epoch = -1
        self._owner_history_capacity = (
            max(1, int(owner_history_capacity))
            if owner_history_capacity is not None
            else max(128, resolve_resource_budget("TOFU_BROWSER_CLIENT_REGISTRY_CAPACITY", maximum=8192))
        )
        self._latest_sequence: dict[tuple[str, str], int] = {}
        self._scope_listeners: tuple[Callable[[list[dict] | None], None], ...] = ()

    def _ensure_tracker_locked(self) -> int:
        epoch = _rb.daemon_epoch()
        if self._tracker_epoch != epoch or not self._tracker_id:
            self._tracker_id = int(_br("create_tracker", capacity=self._owner_history_capacity)["id"])
            self._tracker_epoch = _rb.daemon_epoch()
        return self._tracker_id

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
        key = _scope(user_id, conversation_id)
        principal = principal_key or f"owner:{key[0]}"
        previous: ConversationWakeSubscription | None = None
        stale = False
        with self._lock:
            self._next_sub_id += 1
            sub_id = self._next_sub_id
            subscription = ConversationWakeSubscription(
                self, key, principal_key=principal, stream_client_id=stream_client_id,
                stream_generation=stream_generation, sub_id=sub_id,
            )
            if stream_client_id:
                res = _br(
                    "register", id=self._ensure_tracker_locked(), principal_key=principal,
                    conversation_id=str(conversation_id), stream_client_id=stream_client_id,
                    stream_generation=int(stream_generation), subscription_id=sub_id,
                )
                stale = bool(res["stale"])
                if res["superseded"] is not None:
                    previous = self._by_id.get(int(res["superseded"]))
            if not stale:
                self._by_id[sub_id] = subscription
                self._subscriptions[key].add(subscription)
                self._principal_subscriptions[principal][subscription] = None
        if stale:
            record_stream_admission("conversation-sync", "stale")
            subscription.close("stale_generation")
        elif previous is not None:
            record_stream_admission("conversation-sync", "superseded")
            previous.close("superseded")
        return subscription

    def _unsubscribe(self, key: tuple[str, str], subscription: ConversationWakeSubscription) -> None:
        with self._lock:
            self._by_id.pop(subscription._sub_id, None)
            subscribers = self._subscriptions.get(key)
            if subscribers:
                subscribers.discard(subscription)
                if not subscribers:
                    self._subscriptions.pop(key, None)
                    self._latest_sequence.pop(key, None)
            p_subs = self._principal_subscriptions.get(subscription.principal_key)
            if p_subs is not None:
                p_subs.pop(subscription, None)
                if not p_subs:
                    self._principal_subscriptions.pop(subscription.principal_key, None)
            if subscription.stream_client_id and self._tracker_id and self._tracker_epoch == _rb.daemon_epoch():
                _br("unregister", id=self._tracker_id, principal_key=subscription.principal_key,
                    conversation_id=key[1], stream_client_id=subscription.stream_client_id,
                    subscription_id=subscription._sub_id)

    def snapshot(self) -> dict[str, int]:
        with self._lock:
            subscriptions = tuple(s for scoped in self._subscriptions.values() for s in scoped)
            history_len = (
                int(_br("history_len", id=self._tracker_id))
                if self._tracker_id and self._tracker_epoch == _rb.daemon_epoch() else 0
            )
            return {
                "active": len(subscriptions), "scopes": len(self._subscriptions),
                "principals": len(self._principal_subscriptions),
                "owned": sum(1 for s in subscriptions if s.stream_client_id),
                "legacy": sum(1 for s in subscriptions if not s.stream_client_id),
                "ownerHistory": history_len, "ownerHistoryCapacity": self._owner_history_capacity,
            }

    def invalidate(self, scopes: list[dict] | None) -> None:
        with self._lock:
            keys = self._subscriptions if scopes is None else {_scope(s["userId"], s["conversationId"]) for s in scopes}
            subscribers = tuple(s for k in keys for s in self._subscriptions.get(k, ()))
            listeners = self._scope_listeners
        for s in subscribers:
            s.wake()
        for listener in listeners:
            try:
                listener(None if scopes is None else list(scopes))
            except Exception:
                logger.warning("Conversation scope listener failed", exc_info=True)

    def wake(self, user_id: Any, conversation_id: str, sequence: int | None) -> None:
        key = _scope(user_id, conversation_id)
        with self._lock:
            subscribers = tuple(self._subscriptions.get(key, ()))
            if not subscribers:
                return
            if sequence is not None:
                if sequence <= self._latest_sequence.get(key, -1):
                    return
                self._latest_sequence[key] = sequence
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
