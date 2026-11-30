"""The Python boundary to the Rust resource fabric stays a thin JSON client.

No inventory, cache, retry loop or fallback decision lives here. These tests
use a stub executable for the protocol/refusal paths and the real built binary
when this checkout has one; a source checkout without a build reports the
feature unavailable rather than silently substituting Python logic.
"""

from __future__ import annotations

import json
import stat
import sys
from pathlib import Path

import pytest

from lib.desktop import fabric

pytestmark = pytest.mark.unit


def _script(tmp_path: Path, body: str) -> Path:
    path = tmp_path / 'tofu-fabric'
    path.write_text(f'#!{sys.executable}\n' + body, encoding='utf-8')
    path.chmod(path.stat().st_mode | stat.S_IXUSR)
    return path


def test_call_sends_one_json_object_and_no_argv_data(tmp_path, monkeypatch):
    script = _script(
        tmp_path,
        """
import json, sys
payload = json.load(sys.stdin)
print(json.dumps({
    'ok': True,
    'command': sys.argv[1],
    'argc': len(sys.argv),
    'payload': payload,
}))
""",
    )
    monkeypatch.setattr(fabric, 'binary_path', lambda: script)
    hostile = '"; rm -rf / #'
    reply = fabric.call('resolve', {'path': hostile})
    assert reply['command'] == 'resolve'
    assert reply['argc'] == 2
    assert reply['payload']['path'] == hostile


def test_resolve_path_unwraps_the_resolution(tmp_path, monkeypatch):
    script = _script(
        tmp_path,
        """
import json, sys
json.load(sys.stdin)
print(json.dumps({'ok': True, 'resolution': {
    'workspace_id': 'myproject', 'alias': 'backend',
    'node_id': 'backend-server', 'resource_id': 'backend',
    'relative': 'src/main.py', 'absolute': '/projects/backend/src/main.py',
    'filesystem_id': 'fs-backend', 'read_only': False,
    'access': [{'id': 'backend-ssh', 'kind': 'ssh'}],
}}))
""",
    )
    monkeypatch.setattr(fabric, 'binary_path', lambda: script)
    resolved = fabric.resolve_path({'home': {}, 'nodes': []}, 'myproject', 'backend/src/main.py')
    assert resolved['node_id'] == 'backend-server'
    assert resolved['access'][0]['kind'] == 'ssh'


def test_a_typed_refusal_preserves_code_message_and_reasons(tmp_path, monkeypatch):
    script = _script(
        tmp_path,
        """
import json, sys
json.load(sys.stdin)
print(json.dumps({'ok': False, 'error': {
    'code': 'no_eligible_resource',
    'message': 'no authorized resource can satisfy this request',
    'reasons': ['backend: node has no usable access path'],
}}))
sys.exit(2)
""",
    )
    monkeypatch.setattr(fabric, 'binary_path', lambda: script)
    with pytest.raises(fabric.FabricError) as caught:
        fabric.place({'home': {}, 'nodes': []}, {'operation': 'read'})
    error = caught.value
    assert error.code == 'no_eligible_resource'
    assert 'no authorized resource' in error.message
    assert error.reasons == ['backend: node has no usable access path']
    assert 'no_eligible_resource' in str(error)


def test_invalid_output_is_not_treated_as_success(tmp_path, monkeypatch):
    script = _script(tmp_path, "import sys\nsys.stdin.read()\nprint('not json')\n")
    monkeypatch.setattr(fabric, 'binary_path', lambda: script)
    with pytest.raises(fabric.FabricError) as caught:
        fabric.call('self-check', {})
    assert caught.value.code == 'invalid_output'


def test_a_missing_binary_is_explicitly_unavailable(monkeypatch):
    monkeypatch.setattr(fabric, 'binary_path', lambda: None)
    with pytest.raises(fabric.FabricUnavailable) as caught:
        fabric.call('self-check', {})
    assert caught.value.code == 'fabric_unavailable'
    assert 'cargo build' in caught.value.message


def test_a_wedged_binary_is_a_liveness_error_not_a_hang(tmp_path, monkeypatch):
    script = _script(tmp_path, "import sys, time\nsys.stdin.read()\ntime.sleep(2)\n")
    monkeypatch.setattr(fabric, 'binary_path', lambda: script)
    with pytest.raises(fabric.FabricError) as caught:
        fabric.call('self-check', {}, timeout=0.1)
    assert caught.value.code == 'fabric_timeout'


@pytest.mark.skipif(fabric.binary_path() is None, reason='tofu-fabric is not built in this checkout')
def test_the_real_binary_speaks_the_contract():
    reply = fabric.call('self-check', {})
    assert reply['contracts'][0] == 'tofu.resource-fabric/v1'
    assert reply['version']
    assert fabric.version_check(None, None) == {'state': 'fresh', 'strong': True}
    decision = fabric.retry_decision(
        'write', {'state': 'unknown', 'detail': 'reply lost'}
    )
    assert decision['action'] == 'reconcile'
    assert decision['requires_reconciliation'] is True


@pytest.mark.skipif(fabric.binary_path() is None, reason='tofu-fabric is not built in this checkout')
def test_the_real_binary_builds_and_resolves_a_workspace():
    projection = {
        'home': {
            'node_id': 'home',
            'name': 'Home',
            'labels': [],
            'roots': [{
                'name': 'docs',
                'path': '/srv/docs',
                'read_only': False,
            }],
            'model_services': [],
            'grant_roots': True,
        },
        'native_nodes': [],
        'ssh_hosts': [],
        'service_nodes': [],
        'grants': [],
        'workspaces': [{
            'id': 'docs',
            'name': 'Docs',
            'bindings': [{
                'alias': 'docs',
                'node_id': 'home',
                'resource_id': 'home.docs',
                'mode': 'read_write',
                'primary': True,
            }],
            'default_policy': 'workspace_affinity',
        }],
        'services': [],
    }
    built = fabric.build_inventory(projection, now=1000.0)
    inventory = built['inventory']
    assert built['summary']['nodes'] == 1
    assert built['summary']['resources'] == 1
    resolved = fabric.resolve_path(inventory, 'docs', 'docs/README.md', now=1000.0)
    assert resolved['node_id'] == 'home'
    assert resolved['absolute'] == '/srv/docs/README.md'
    assert resolved['access'][0]['kind'] == 'local'
    center = fabric.resource_center(inventory, now=1000.0)
    assert center['resource_center']['counts']['workspaces'] == 1
