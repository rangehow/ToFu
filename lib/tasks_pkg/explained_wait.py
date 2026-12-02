"""Reasons a silent task is not a wedged one (single-path Rust selector)."""

from contextlib import contextmanager
import time

from lib.tasks_pkg import _core_rust_bridge as _bridge
from lib.tasks_pkg.provider_wait import PROVIDER_WAIT_KEY, live_provider_wait

STORAGE_WAIT_KEY = '_storageWaits'
CHILD_INVOCATION_WAIT_KEY = '_childInvocationWaits'
DEVICE_WAIT_KEY = '_deviceWaits'


@contextmanager
def child_invocation_wait(parent, child):
    """Publish that ``parent`` is blocked on ``child`` for the wait's duration."""
    waits = parent.setdefault(CHILD_INVOCATION_WAIT_KEY, {})
    waits[child['id']] = child
    try:
        yield
    finally:
        waits.pop(child['id'], None)


def _live_child(child):
    return (isinstance(child, dict) and not child.get('aborted')
            and child.get('status') in ('pending', 'running'))


@contextmanager
def device_wait(task, command):
    """Publish one task's queued desktop command for the duration of its wait."""
    waits = task.setdefault(DEVICE_WAIT_KEY, {})
    waits[command['id']] = command
    try:
        yield
    finally:
        waits.pop(command['id'], None)


def _live_device_claim(command, now):
    """The bridge's own activity rule: claimed by a device still connected."""
    if not isinstance(command, dict):
        return False
    from lib.desktop import bridge
    return bridge.command_active(command['id'], now)


def explained_wait(task, now=None):
    """Name the external owner of this task's silence, or '' when none does."""
    if not isinstance(task, dict):
        return ''
    now = time.time() if now is None else now
    provider = bool(task.get(PROVIDER_WAIT_KEY) and live_provider_wait(task, now))
    storage = bool(task.get(STORAGE_WAIT_KEY))
    from lib.project_mod.tool_admission import WORKSPACE_ADMISSION_KEY
    ws_adm = isinstance(task.get(WORKSPACE_ADMISSION_KEY), dict)
    children_map = task.get(CHILD_INVOCATION_WAIT_KEY)
    children = (
        [{'aborted': bool(c.get('aborted')), 'status': c.get('status')}
         for c in list(children_map.values()) if isinstance(c, dict)]
        if isinstance(children_map, dict) else []
    )
    devices = task.get(DEVICE_WAIT_KEY)
    device = bool(isinstance(devices, dict) and any(
        _live_device_claim(claim, now) for claim in list(devices.values())))
    from lib.fs_keepalive import filesystem_unresponsive
    fs = False if (provider or storage or ws_adm or children or device) else bool(filesystem_unresponsive())
    if not fs and not (provider or storage or ws_adm or device) and children:
        if not any(_live_child(c) for c in children):
            fs = bool(filesystem_unresponsive())
    return str(_bridge.call('lifecycle_and_delivery.explained_wait_select', {
        'provider': provider, 'storage': storage, 'workspace_admission': ws_adm,
        'children': children, 'device': device, 'filesystem': fs,
    }))
