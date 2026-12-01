"""One commit watch per API lifecycle feeds the existing conversation broker."""

from concurrent.futures import Future
from dataclasses import dataclass
import threading

from lib.conversation_sync import _rust_bridge as _rb
from lib.storage.commit_wake import StorageCommitWakeSource
from lib.storage.errors import StorageError
from lib.storage.generated_worker_control import CONVERSATION_FORMAT

_composition = threading.Condition()
_EXTENSION_KEY = "tofu_conversation_delivery"


class ConversationWakeSource(StorageCommitWakeSource):
    def __init__(self, client_factory, *, cancellable_factory=False):
        from lib.conversation_sync.generated_contract import STREAM_POLICY
        from lib.durable_worker.runtime_policy import runtime_policy
        super().__init__(
            client_factory,
            watch_method="conversation_watch",
            interval_ms=STREAM_POLICY["heartbeatIntervalMs"],
            backoff_ms=runtime_policy()["failureBackoffMilliseconds"],
            thread_name="conversation-commit-wake",
            cancellable_factory=cancellable_factory,
        )

    def _validate(self, response):
        try:
            _rb.call("broker", {
                "action": "validate_watch_response",
                "response": _rb.encode_for_validation(response),
                "expected_format": CONVERSATION_FORMAT,
            })
        except ValueError as err:
            raise StorageError("database_protocol_error", str(err)) from None

    def _observe(self, cursor, response, hint):
        res = _rb.call("broker", {
            "action": "observe_watch_cursor",
            "cursor": cursor,
            "response": response,
        })
        if res["action"] == "invalidate_all":
            hint(None)
        elif res["action"] == "scopes":
            hint(res["conversations"])

    def _interrupted(self, hint):
        hint(None)


@dataclass
class _Delivery:
    source: ConversationWakeSource
    enrollment: Future
    stopping: bool = False


def ensure_started(app):
    from lib.conversation_sync.broker import broker
    from lib.storage import get_storage_client
    with _composition:
        shutdown = app.extensions.get("tofu_shutdown_requested")
        if shutdown is not None and shutdown.is_set():
            return
        delivery = app.extensions.get(_EXTENSION_KEY)
        if delivery is None:
            delivery = _Delivery(
                ConversationWakeSource(get_storage_client, cancellable_factory=True),
                Future(),
            )
            app.extensions[_EXTENSION_KEY] = delivery
            owns_start = True
        elif delivery.stopping:
            return
        else:
            owns_start = False
    source, enrollment = delivery.source, delivery.enrollment
    if not owns_start:
        enrollment.result()
        return
    try:
        source.start(broker.invalidate)
    except BaseException as error:
        with _composition:
            if not delivery.stopping:
                del app.extensions[_EXTENSION_KEY]
            enrollment.set_exception(error)
            _composition.notify_all()
        raise
    with _composition:
        enrollment.set_result(None)
        _composition.notify_all()


def stop(app):
    with _composition:
        delivery = app.extensions.get(_EXTENSION_KEY)
        if delivery is None:
            return
        if delivery.stopping:
            _composition.wait_for(
                lambda: app.extensions.get(_EXTENSION_KEY) is not delivery
            )
            return
        delivery.stopping = True
        delivery.source.close()
        _composition.wait_for(delivery.enrollment.done)
        del app.extensions[_EXTENSION_KEY]
        _composition.notify_all()
