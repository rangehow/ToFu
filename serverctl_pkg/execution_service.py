"""Execution policy on the shared manager-bound resident-process owner."""
import json
from pathlib import Path
import sys
import tempfile

from serverctl_pkg._rust_bridge import call as _rust_call
from serverctl_pkg.execution_plan import SOURCE_CHANGED_BEFORE_BOOT, source_only_change  # noqa: F401
from serverctl_pkg.resident_service import (
    ResidentService,
    ServiceOwnerDraining,
    host_matches as _host_matches,
)
from serverctl_pkg.restart_budget import NATIVE_SERVICE_PREPARATION_SECONDS, NATIVE_SERVICE_STOP_SECONDS

HOST_MODULE, RECORD_FORMAT = 'serverctl_pkg.execution_host', 'tofu.execution-service/v1'


class ExecutionService(ResidentService):
    service_name, state_name, record_format, host_module = 'execution', 'execution-service', RECORD_FORMAT, HOST_MODULE

    def host_matches(self, record: dict) -> bool:
        """Prove the recorded process is this service's host.

        The Rust cutover's host is ``<plan.binary> serve``; the shared
        ``ResidentService`` check names the Python host module and would call a
        live engine unavailable, failing the boot's execution-service phase
        (2026-12-02). Python-composed hosts keep the shared check.
        """
        if record.get('implementation') == 'rust':
            binary = (record.get('plan') or {}).get('binary')
            return (isinstance(binary, str) and bool(binary)
                    and _host_matches(record, host_module=binary))
        return super().host_matches(record)

    stop = lambda self, timeout=NATIVE_SERVICE_STOP_SECONDS, *, retire_failed_close=False: super(ExecutionService, self).stop(timeout, retire_failed_close=retire_failed_close)
    enabled = lambda self, env: bool(_rust_call('serverctl_es_enabled', {'project': str(self.project), 'environment': dict(env), 'platform': sys.platform}))
    launch_python = lambda self, plan: plan.get('python') or self.python
    _preparation_python = lambda self: _rust_call('serverctl_es_preparation_python', {'project': str(self.project), 'default_python': self.python})
    process_environment = lambda self, env: {**env, 'TOFU_PROCESS_ROLE': 'execution'}
    readiness_error = lambda self, rec, recovery: _rust_call('serverctl_es_readiness_error', {
        'record': rec, 'recovery': recovery, 'host_matched': bool(rec and rec.get('state') == 'ready' and self.host_matches(rec))})

    def prepare(self, environment: dict[str, str]) -> dict:
        from serverctl_pkg.native_engine import _run
        with tempfile.TemporaryDirectory(prefix='tofu-execution-plan-') as d:
            res = Path(d) / 'plan.json'
            _run([self._preparation_python(), '-m', HOST_MODULE, '--plan', '--plan-output', str(res)],
                 cwd=self.project, environment=self.process_environment(environment),
                 timeout=NATIVE_SERVICE_PREPARATION_SECONDS, failure_subject='Execution service preparation')
            return json.loads(res.read_text(encoding='utf-8'))

    def recover(self, *, state: dict, max_failures: int, clock, account_failure,
                retry_delay, observe, environment_factory, validate_source_refresh) -> bool:
        rec = self.record()
        if not rec:
            return True
        if self.host_matches(rec):
            if rec.get('state') == 'ready':
                state['executionRecovery'] = {}
                return True
            observe('degraded', str(rec.get('error') or 'execution service is starting'))
            return False
        recovery = state.get('executionRecovery') or {}
        if recovery.get('serviceId') != rec.get('serviceId'):
            now, recent, consecutive = account_failure()
            recovery = _rust_call('serverctl_es_recover_record', {
                'service_id': rec.get('serviceId'), 'now': now, 'delay': retry_delay(consecutive, recent),
                'recent': recent, 'max_failures': max_failures})
            state.update(executionRecovery=recovery, lastFailureReason=recovery['error'], lastExitCause='execution_exit')
        if recovery.get('requiresRestart') or clock() < recovery['retryAt']:
            observe('crashloop' if recovery.get('requiresRestart') else 'degraded', recovery['error'])
            return False
        try:
            env = environment_factory()
            plan = self.prepare(env)
            if _rust_call('serverctl_es_recover_plan_check', {'record': rec, 'plan': plan}).get('unentered_source_change'):
                validate_source_refresh()
            self.stop()
            self.ensure(plan, env)
        except ServiceOwnerDraining as exc:
            if clock() - recovery.setdefault('drainingSince', clock()) < NATIVE_SERVICE_STOP_SECONDS:
                observe('degraded', f'execution service is still exiting: {exc}')
                return False
            recovery.update(requiresRestart=True, error=f'execution recovery failed: {exc}')
            observe('degraded', recovery['error'])
            return False
        except Exception as exc:
            recovery.update(requiresRestart=True, error=f'execution recovery failed: {exc}')
            observe('degraded', recovery['error'])
            return False
        observe('degraded', 'execution service is starting')
        return False
