"""A node's ID is unique per host even when several hosts share one home.

Regression: ``agent_id`` lived only in ``~/.tofu/desktop_agent.json``. Where
containers share a home directory (network home on DolphinFS), every container
read the same ID, so the server saw one node whose registry entry the
containers overwrote poll by poll and commands reached whichever polled first.
"""
import json
import subprocess

import pytest

from lib.desktop_agent import config, host_identity
from lib.desktop_wire import node_protocol
from tests.support.tofu_node import node_binary as built_node_binary
from tests.support.tofu_node import node_command as built_node_command

pytestmark = pytest.mark.unit


@pytest.fixture
def shared_home(tmp_path, monkeypatch):
    binary = str(built_node_binary())
    monkeypatch.setattr(
        node_protocol,
        'node_binary',
        lambda explicit=None: binary if explicit is None else str(explicit),
    )
    path = tmp_path / 'home' / '.tofu' / 'desktop_agent.json'
    monkeypatch.setenv('TOFU_DESKTOP_CONFIG', str(path))
    return path


def _on_host(monkeypatch, machine_id, hostname, container=''):
    binary = str(built_node_binary())
    monkeypatch.setattr(
        host_identity,
        'identity',
        lambda **_kw: host_identity._run_host_identity(
            binary=binary,
            simulate_host=(machine_id, hostname, container),
            platform='linux',
        ),
    )


def test_two_containers_sharing_one_config_get_distinct_stable_ids(shared_home, monkeypatch):
    # Containers of one image share /etc/machine-id; their hostnames differ.
    _on_host(monkeypatch, 'image-machine-id', 'container-a')
    first = config.node_identity()['node_id']
    _on_host(monkeypatch, 'image-machine-id', 'container-b')
    second = config.node_identity()['node_id']
    assert first and second and first != second

    # Restarts keep each host's own ID.
    assert config.node_identity()['node_id'] == second
    _on_host(monkeypatch, 'image-machine-id', 'container-a')
    assert config.node_identity()['node_id'] == first
    saved = json.loads(shared_home.read_text())
    assert sorted(saved['agent_ids'].values()) == sorted([first, second])
    assert 'container-a' not in json.dumps(saved)  # only digests are stored


def test_existing_paired_node_keeps_its_id(shared_home, monkeypatch):
    shared_home.parent.mkdir(parents=True)
    shared_home.write_text(json.dumps({
        'agent_id': 'legacy-node-id',
        'attachments': [{'id': 'a1', 'url': 'https://home.example', 'secret': 's'}]}))
    _on_host(monkeypatch, 'mid-1', 'laptop')
    assert config.node_identity()['node_id'] == 'legacy-node-id'
    assert config.node_identity()['node_id'] == 'legacy-node-id'
    saved = json.loads(shared_home.read_text())
    assert saved['agent_id'] == 'legacy-node-id'  # older builds still read it
    assert saved['attachments'][0]['id'] == 'a1'

    # A second host that already shared the legacy ID is re-keyed; the first
    # host that claimed it keeps it, so its pairing and device waits survive.
    _on_host(monkeypatch, 'mid-1', 'other-container')
    rekeyed = config.node_identity()['node_id']
    assert rekeyed != 'legacy-node-id'
    _on_host(monkeypatch, 'mid-1', 'laptop')
    assert config.node_identity()['node_id'] == 'legacy-node-id'


def test_host_key_combines_machine_identity_and_hostname(monkeypatch):
    _on_host(monkeypatch, 'm', 'a')
    key_a = host_identity.host_key()
    _on_host(monkeypatch, 'm', 'b')
    assert host_identity.host_key() != key_a
    _on_host(monkeypatch, 'n', 'a')
    assert host_identity.host_key() != key_a
    _on_host(monkeypatch, 'm', 'a')
    assert host_identity.host_key() == key_a
    _on_host(monkeypatch, '', 'a')
    assert host_identity.host_key()  # hostname alone still scopes the ID


def test_host_identity_cli_json_exposes_key_facts_and_fingerprint():
    proc = subprocess.run(
        built_node_command(
            'host-identity', '--simulate-host', 'mid', 'box', '',
            '--node-id', 'node-1', '--credential-id', 'cred-1', '--json',
        ),
        capture_output=True, text=True, check=True, timeout=15,
    )
    payload = json.loads(proc.stdout)
    assert len(payload['host_key']) == 32
    assert payload['phase0_host_key'] == payload['host_key']
    assert set(payload['host_facts']) == {'machine', 'hostname', 'container'}
    assert payload['fingerprint'] == node_protocol.fingerprint('node-1', 'cred-1')
