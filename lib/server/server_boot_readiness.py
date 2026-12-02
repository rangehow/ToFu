"""Shared read-only boot projection including the execution-control dependency."""

from lib.runtime._rust_bridge import call as _rust_call

BOOT_RETRY_AFTER_SECONDS = 1


def application_boot_snapshot(app) -> dict:
    runner = app.extensions.get('tofu_boot_runner')
    snapshot = runner.snapshot() if runner is not None else {'status': 'ready', 'phases': []}
    if snapshot['status'] != 'ready':
        return snapshot
    controls = app.extensions.get('tofu_command_controls')
    readiness = controls.readiness() if controls is not None else {'state': 'ready'}
    if readiness['state'] == 'ready':
        return snapshot
    from lib.startup_phases import EXECUTION_SERVICE_PHASE_KEY, EXECUTION_SERVICE_PHASE_LABEL
    return _rust_call('server.misc.project_boot_snapshot', {
        'snapshot': snapshot,
        'readiness': readiness,
        'phase_key': EXECUTION_SERVICE_PHASE_KEY,
        'phase_label': EXECUTION_SERVICE_PHASE_LABEL,
    }, sanitize=True)
