"""Client-side launcher contracts for worker runtime replicas.

Manager-side replica selection, leasing, suspicion, and rejection are tested
natively in ``packages/tofu-manager/src/runtime.rs`` and black-box in
``tests/server/rust_manager_parity/test_runtime_replica_parity.py``.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import sys
from types import SimpleNamespace

import pytest

import supervisor_protocol
from serverctl_pkg import application_restart
from serverctl_pkg import runtime_replica as rr


pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(os.name == 'nt', reason='POSIX lease contract'),
]


def _fake_replica(tmp_path: Path) -> tuple[Path, Path]:
    source = tmp_path / 'env' / 'bin' / 'python'
    source.parent.mkdir(parents=True)
    source.write_text('#!/bin/sh\n')
    source.chmod(0o755)
    generation = tmp_path / 'replicas' / 'env-0' / 'g-1'
    (generation / 'bin').mkdir(parents=True)
    (generation / 'bin' / 'python').write_text('')
    (generation / rr.MANIFEST_NAME).write_text(json.dumps({
        'schema': rr.SCHEMA, 'sourcePrefix': str((tmp_path / 'env').resolve()),
        'sourcePython': str(source)}))
    return source, generation / 'bin' / 'python'


def test_launchers_started_from_a_replica_hand_off_the_source_interpreter(
        tmp_path, monkeypatch):
    source, replica_python = _fake_replica(tmp_path)
    monkeypatch.setattr(sys, 'executable', str(replica_python))
    supervisor_environment = {}

    def run_launcher(_argv, **options):
        supervisor_environment.update(options['env'])
        return SimpleNamespace(returncode=0, stdout='', stderr='')

    monkeypatch.setattr(supervisor_protocol.subprocess, 'run', run_launcher)
    supervisor_protocol._launch_supervisor(str(tmp_path), {})
    restart_commands = []

    def run_control(command, **_options):
        restart_commands.append(command)
        return application_restart.RESULT_PREFIX + json.dumps({'ok': True})

    monkeypatch.setattr(application_restart, '_run', run_control)
    application_restart.run_application_restart_control(str(tmp_path), stage='delegate')

    assert supervisor_environment['TOFU_SUPERVISOR_PYTHON'] == str(source)
    assert restart_commands[0][0] == str(source)
