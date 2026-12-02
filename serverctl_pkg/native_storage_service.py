"""Native storage policy on the shared resident-process lifecycle owner."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import sys
import tempfile

from serverctl_pkg._rust_bridge import call as _rust_call
from serverctl_pkg.restart_budget import (
    NATIVE_GENERATION_PROBE_SECONDS, NATIVE_SERVICE_PREPARATION_SECONDS, NATIVE_SERVICE_STOP_SECONDS,
)
from serverctl_pkg import resident_service as resident
from serverctl_pkg.resident_service import ResidentService, acquire_service_lock, process_matches, write_record

HOST_MODULE = 'serverctl_pkg.native_storage_host'
RECORD_FORMAT = 'tofu.native-storage-service/v1'
RETAINED_ENGINE_ENVIRONMENT = 'TOFU_STORAGE_RETAINED_ENGINE_SHA256'
__all__ = ['NativeStorageService', 'acquire_service_lock', 'process_matches', 'write_record',
           'read_record', 'host_matches', 'serves_web_owner', 'failed_host_verdict', 'RETAINED_ENGINE_ENVIRONMENT']

read_record = lambda path: resident.read_record(path, record_format=RECORD_FORMAT)
host_matches = lambda record: resident.host_matches(record, host_module=HOST_MODULE)
_sha256 = lambda path: _rust_call('serverctl_nss_sha256_file', {'path': str(path)})


def serves_web_owner(state_path: Path, service_id: str, host_pid: int, web_pid: int) -> bool:
    rec = read_record(state_path)
    if (rec.get('serviceId') != service_id or rec.get('pid') != host_pid or not host_matches(rec)
            or not process_matches(rec.get('managerPid'), rec.get('managerStartTime'))):
        return False
    conn, proj = rec.get('connectionFile'), rec.get('projectPath')
    return isinstance(conn, str) and isinstance(proj, str) and bool(_rust_call('serverctl_nss_serves_web_owner_env', {
        'web_pid': int(web_pid), 'connection_file': conn, 'project_path': proj}))


def failed_host_verdict(project: str) -> dict | None:
    rec = NativeStorageService(project, sys.executable).record()
    return {'state': 'failed', 'error': str(rec.get('error') or '')[:300]} if rec.get('state') == 'failed' else None


class NativeStorageService(ResidentService):
    service_name, state_name, record_format, host_module = 'native storage', 'native-storage-service', RECORD_FORMAT, HOST_MODULE

    def __init__(self, project: str, python: str):
        super().__init__(project, python)
        self.connection_path = self.project / 'data/native-storage-connection.json'

    identity_fields = lambda self: {'connectionFile': str(self.connection_path)}
    result_path = lambda self: str(self.connection_path)
    host_matches = lambda self, record: host_matches(record)
    known_good_directory = lambda self: self.project / 'data' / 'native-storage-known-good'
    process_environment = lambda self, env: {k: v for k, v in env.items() if k != 'TOFU_STORAGE_CONNECTION_FILE'}
    shared_environment = lambda self, env: _rust_call('serverctl_nss_shared_environment', {'environment': dict(env)})
    stop = lambda self, timeout=NATIVE_SERVICE_STOP_SECONDS, *, retire_failed_close=False: super(NativeStorageService, self).stop(timeout, retire_failed_close=retire_failed_close)

    def prepare(self, environment: dict[str, str]) -> dict | None:
        if not sys.platform.startswith('linux') or environment.get('TOFU_STORAGE_CONNECTION_FILE') or not (self.project / 'contracts/native_storage_connection_v2.json').is_file():
            return None
        from serverctl_pkg.native_engine import _run
        with tempfile.TemporaryDirectory(prefix='tofu-native-plan-') as d:
            result = Path(d) / 'plan.json'
            _run([self.python, '-m', self.host_module, '--plan', '--plan-output', str(result)],
                 cwd=self.project, environment=environment, timeout=NATIVE_SERVICE_PREPARATION_SECONDS)
            return json.loads(result.read_text(encoding='utf-8')) or None

    def retained_plan(self) -> dict | None:
        rec = self.record()
        if (rec.get('state') != 'ready' or not isinstance(rec.get('plan'), dict) or not host_matches(rec)
                or rec.get('managerPid') != os.getpid() or not process_matches(rec['managerPid'], rec.get('managerStartTime'))):
            return None
        return dict(rec['plan'])

    def probe_generation(self, plan: dict | None, environment: dict[str, str]) -> None:
        serving = self.record().get('plan') or {}
        if not plan or not plan.get('binary') or plan.get('binarySha256') == serving.get('binarySha256'):
            return
        from serverctl_pkg.native_engine import _run
        _run([self.python, str(self.project / 'scripts/check_tofudb_engine_drift.py'), '--binary', str(plan['binary']), '--json'],
             cwd=self.project, environment=environment, timeout=NATIVE_GENERATION_PROBE_SECONDS,
             progress='Starting the new storage engine on a disposable authority')

    def engine_contract(self, plan: dict) -> str:
        from serverctl_pkg.native_engine import retention_refusal, storage_contract_sha256
        return '' if retention_refusal(self.project, plan) else storage_contract_sha256(self.project)

    def current_contract(self) -> str:
        from serverctl_pkg.native_engine import storage_contract_sha256
        return storage_contract_sha256(self.project)

    def deploy_engine(self, copy: Path, dest: Path, contract: str, note: str) -> None:
        from scripts import deploy_tofudb_engine
        deploy_tofudb_engine.deploy(argparse.Namespace(binary=str(copy), dest=str(dest), evidence=None, note=note,
                                                       env_file=str(self.project / '.env'), no_env_sync=False, no_smoke=False, dry_run=False),
                                    storage_contract_sha256=contract)

    def retain_known_good(self) -> dict:
        rec = self.record()
        plan = rec.get('plan') if rec.get('state') == 'ready' else None
        if not isinstance(plan, dict) or not plan.get('binarySha256') or not plan.get('binary') or not (contract := self.engine_contract(plan)):
            return {}
        return _rust_call('serverctl_nss_retain_known_good', {'root': str(self.known_good_directory()), 'binary': str(plan['binary']),
                                                              'digest': str(plan['binarySha256']), 'contract': contract})

    def restore_known_good(self, known_good: dict) -> str:
        current, digest = (self.record().get('plan') or {}), str(known_good.get('binarySha256') or '')
        if not digest or current.get('binarySha256') in (None, '', digest):
            return ''
        copy = Path(str(known_good.get('copy') or ''))
        if not copy.is_file() or _sha256(copy) != digest:
            raise RuntimeError(f'the known-good engine copy {copy} is missing or altered')
        res = _rust_call('serverctl_nss_validate_restore', {'current_plan': current, 'known_good': known_good, 'current_contract': self.current_contract()})
        if not res.get('needed'):
            return ''
        self.deploy_engine(Path(res['copy']), Path(res['dest']), res['contract'], res['note'])
        return res['message']

    def owns_lease(self, lease: dict) -> bool:
        rec = self.record()
        if (not lease.get('held') or not lease.get('holderVerified') or lease.get('kind') != 'storage_authority_sql'
                or not host_matches(rec) or rec.get('managerPid') != os.getpid() or not process_matches(rec['managerPid'], rec.get('managerStartTime'))):
            return False
        try:
            lpid = int(lease['pid'])
        except (KeyError, ValueError, TypeError):
            return False
        return bool(_rust_call('serverctl_nss_lease_parent_matches', {'lease_pid': lpid, 'record_pid': rec['pid']}))
