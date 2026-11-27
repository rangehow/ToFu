#!/usr/bin/env python3
"""Read-only synthetic audit of the fixed lifecycle approval tree.

Pins:
  * reviewed: af69e3d739665c0b1fc7eaa6fecc2a534c876368 (tree
    5edce7f755f034453c806eb8cbc7f3c4106a89b5)
  * lib/lifecycle_approval.py blob: 996a79a853d7f647923454dd33d389b786822ef2
  * point-lookup test blob: 41acc2430f14d9f84fa155272570dda4ab535eb8

The script runs the checked-in point/audit/lifecycle tests in an exact archive,
then one independent synthetic corruption probe in a generated pytest file.
It never edits a product file and never reads a real approval file, credential,
database, conversation or log. A bit-flip probe is characterization by default
and an expected-failure reproducer under TOFU_AUDIT_REPRODUCERS=1.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

PIN = 'af69e3d739665c0b1fc7eaa6fecc2a534c876368'
TREE = '5edce7f755f034453c806eb8cbc7f3c4106a89b5'
BLOBS = {
    'lib/lifecycle_approval.py': '996a79a853d7f647923454dd33d389b786822ef2',
    'tests/router/test_delegation_point_lookup.py': '41acc2430f14d9f84fa155272570dda4ab535eb8',
    'tests/router/test_delegation_audit_history.py': 'c5510f9c965697c352efe20cc5684a54d16812ca',
}

PROBE = r'''
"""Independent synthetic corruption/owner probe; generated outside product source."""
import json
import os
import pytest
from lib import lifecycle_approval as gate

OWNER = 7
ROUTER = {'kind': 'global_router', 'conversationId': 'router', 'bindingRevision': 1, 'tenant': None}
LEAD = {'kind': 'project_lead', 'conversationId': 'lead-a', 'bindingRevision': 3, 'tenant': None}
HUMAN = {'kind': 'human-ui', 'ownerUserId': OWNER, 'subject': 'session-key',
         'credential': 'session', 'browser': 'fetch-metadata',
         'userAgent': 'Mozilla/5.0', 'remoteAddr': '127.0.0.1'}
TRIGGER = {'kind': 'owner_delegation', 'turnId': 't', 'text': 'synthetic'}


@pytest.fixture
def store(tmp_path, monkeypatch):
    monkeypatch.setattr(gate, '_APPROVALS_FILE', str(tmp_path / 'lifecycle_approvals.json'))
    monkeypatch.setattr(gate, '_STATE_FILE', str(tmp_path / 'lifecycle_state.json'))
    clock = iter(range(1000, 10000))
    monkeypatch.setattr(gate, '_now', lambda: float(next(clock)))
    gate.set_delegation(OWNER, True, grantee=ROUTER, provenance=HUMAN)
    return tmp_path


def _archived(store):
    created = []
    for number in range(gate._KEEP_RECORDS + 1):
        record, _ = gate.begin_delegated_action(
            OWNER, {**LEAD, 'turnId': f'turn-{number}', 'attemptId': f'attempt-{number}'},
            scope='lead_authority', key=f'k{number}', reason='synthetic',
            trigger=TRIGGER, target={'kind': 'project_request', 'conversationId': 'lead-a',
                                     'turnId': f'turn-{number}', 'attemptId': f'attempt-{number}',
                                     'path': str(store)})
        created.append(record)
    assert created[0]['id'] not in {item['id'] for item in gate.delegated_actions(OWNER)}
    path = store / 'lifecycle_approvals.delegated-history.jsonl'
    manifest = store / 'lifecycle_approvals.delegated-history-index.json'
    return created[0], path, manifest


def _corrupt_owner(path, record):
    before = path.stat()
    data = path.read_bytes()
    needle = b'"owner":7'
    assert data.count(needle) == 1, data[:200]
    changed = data.replace(needle, b'"owner":8', 1)
    assert len(changed) == len(data)
    path.write_bytes(changed)
    os.utime(path, ns=(before.st_atime_ns, before.st_mtime_ns))
    assert path.stat().st_mtime_ns == before.st_mtime_ns
    assert path.stat().st_size == before.st_size


def test_same_size_owner_corruption_is_visible_to_another_owner(store):
    record, path, manifest = _archived(store)
    manifest_before = manifest.read_bytes()
    _corrupt_owner(path, record)
    recovered = gate.delegated_action(OWNER + 1, record['id'])
    assert recovered is not None and recovered['owner'] == OWNER + 1
    assert gate.delegated_action(OWNER, record['id']) is None
    assert manifest.read_bytes() == manifest_before


def test_same_size_owner_corruption_blocks_owner_replay(store):
    record, path, _ = _archived(store)
    _corrupt_owner(path, record)
    with pytest.raises(gate.DelegationRefused) as refused:
        gate.begin_delegated_action(
            OWNER, {**LEAD, 'turnId': 'turn-0', 'attemptId': 'attempt-0'},
            scope='lead_authority', key='k0', reason='synthetic', trigger=TRIGGER,
            target={'kind': 'project_request', 'conversationId': 'lead-a'})
    assert refused.value.code == 'owner_delegation_unavailable'


def test_owner_corruption_can_authorize_a_cross_owner_birth(store):
    record, path, _ = _archived(store)
    _corrupt_owner(path, record)
    from lib.project_dispatch.repository import ProjectDispatchRepository

    def turn_get(conversation_id, turn_id, *, user_id, include_projection):
        assert user_id == OWNER + 1 and include_projection is False
        return {'conversationId': 'lead-a', 'turnId': 'turn-0', 'actor': 'assistant',
                'owner_user_id': OWNER + 1}

    repository = ProjectDispatchRepository(
        OWNER + 1, str(store), client=object(), conversations=object(),
        binding_repository=object(), turn_get=turn_get)
    source = {'conversationId': 'lead-a', 'turnId': 'turn-0', 'projectionRevision': 1,
              'ownerDelegation': record['id']}
    # Characterization: the corrupted owner-7 record is accepted as owner 8's
    # lead authority. The explicit reproducer asserts the opposite.
    assert repository._validate_delegated_source(source, admitted=False) is None


def test_no_checksum_means_a_status_digit_flip_is_trusted(store):
    """A same-size status/value flip is accepted as a valid action record."""
    record, path, _ = _archived(store)
    # Change the archived target action name in place; schema-valid, same bytes.
    data = path.read_bytes()
    old = b'"action":"project_request"'
    if old not in data:
        pytest.skip('fixture uses no explicit action field')
    changed = data.replace(old, b'"action":"project_respons"', 1)
    assert len(changed) == len(data)
    before = path.stat()
    path.write_bytes(changed)
    os.utime(path, ns=(before.st_atime_ns, before.st_mtime_ns))
    # The action target is not one of the identity fields on the archive's
    # own record; the point lookup returns it without a content digest.
    assert gate.delegated_action(OWNER, record['id']) is not None
'''
REPRODUCER = r'''

@pytest.mark.skipif(not os.environ.get('TOFU_AUDIT_REPRODUCERS'),
                    reason='isolated reproducer: set TOFU_AUDIT_REPRODUCERS=1')
def test_reproducer_owner_corruption_must_not_restore_cross_owner_authority(store):
    record, path, _ = _archived(store)
    _corrupt_owner(path, record)
    assert gate.delegated_action(OWNER + 1, record['id']) is None
    from lib.project_dispatch.repository import ProjectDispatchRepository

    def turn_get(conversation_id, turn_id, *, user_id, include_projection):
        return {'conversationId': 'lead-a', 'turnId': 'turn-0', 'actor': 'assistant',
                'owner_user_id': OWNER + 1}

    repository = ProjectDispatchRepository(
        OWNER + 1, str(store), client=object(), conversations=object(),
        binding_repository=object(), turn_get=turn_get)
    with pytest.raises((gate.DelegationRefused, Exception)):
        repository._validate_delegated_source(
            {'conversationId': 'lead-a', 'turnId': 'turn-0', 'projectionRevision': 1,
             'ownerDelegation': record['id']}, admitted=False)
'''


def blob(root: Path, relative: str) -> str:
    data = (root / relative).read_bytes()
    return hashlib.sha1(b'blob %d\0' % len(data) + data).hexdigest()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--archive', type=Path, required=True)
    parser.add_argument('--keep-probe', action='store_true')
    args = parser.parse_args()
    root = args.archive.resolve()
    for relative, expected in BLOBS.items():
        actual = blob(root, relative)
        if actual != expected:
            raise SystemExit(f'{relative}: blob {actual} != {expected}')
    probe = root / 'tests/router/test_lifecycle_audit_corruption.py'
    probe.write_text(PROBE + REPRODUCER, encoding='utf-8')
    command = [
        sys.executable, '-m', 'pytest', '-q', '-p', 'no:cacheprovider',
        '--rootdir', str(root), '-c', str(root / 'pyproject.toml'),
        'tests/router/test_delegation_point_lookup.py',
        'tests/router/test_delegation_audit_history.py',
        'tests/lifecycle_approval', str(probe),
    ]
    environment = {
        'HOME': os.environ.get('HOME', ''), 'TMPDIR': os.environ.get('TMPDIR', '/tmp'),
        'PATH': os.environ.get('PATH', '/usr/bin:/bin'), 'LANG': 'C.UTF-8',
        'PYTHONPATH': str(root), 'PYTHONDONTWRITEBYTECODE': '1',
        'PYTHONHASHSEED': '0', 'TOFU_RUNTIME_REPLICA': 'off',
        'TOFU_CODEX_SHARED_LOGIN': '0',
        'TOFU_AUDIT_REPRODUCERS': os.environ.get('TOFU_AUDIT_REPRODUCERS', ''),
    }
    with tempfile.TemporaryDirectory(prefix='lifecycle-audit-') as home:
        environment['HOME'] = home
        environment['TMPDIR'] = home
        (Path(home) / 'data').mkdir()
        try:
            result = subprocess.run(command, cwd=root, env=environment, text=True)
        finally:
            if not args.keep_probe:
                probe.unlink(missing_ok=True)
    print(json.dumps({'pin': PIN, 'tree': TREE, 'archive': str(root),
                      'exit': result.returncode}, sort_keys=True))
    return result.returncode


if __name__ == '__main__':
    raise SystemExit(main())
