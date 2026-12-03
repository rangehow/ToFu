"""Owner-scoped active invocation projection from the existing worker authority."""

from lib.error_envelope import _rust_bridge as _bridge
from lib.identity import require_user_id
from lib.storage.errors import StorageError

_bridge.register_error_type('DurableWorkerStorageProtocolError',
                            lambda r, m: StorageError(str(r.get('code') or 'database_protocol_error'), m))


def list_active_conversation_tasks(*, user_id=None):
    from lib.conversation_sync.worker_execution import conversation_registration
    from lib.storage import get_storage_client
    owner = require_user_id(user_id, context='worker activity') if user_id is not None else None
    kind = conversation_registration().task_kind
    rows = get_storage_client().query('worker_job.active.list', {'user_id': owner, 'task_kinds': [kind]})
    payload = [r if isinstance(r, dict) else None for r in rows] if isinstance(rows, list) else None
    return _bridge.call('dw_validate_activity_rows', {'rows': payload, 'owner': owner, 'kind': kind}, strict=False)
