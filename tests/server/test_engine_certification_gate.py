"""Restarts deploy only certified storage engines.

Executable specification of the engine certification gate
(docs/NATIVE_STORAGE_LIFECYCLE.md, "Engine certification gate"):

- HEAD's engine has a passing certification record -> exactly those bytes deploy;
- no record, unchanged storage contract -> the deployed engine is kept, plainly;
- no record, changed or unknown contract -> refused, nothing stopped or swapped;
- only an explicit, interactive, audited operator override builds and deploys
  an uncertified engine, for that one restart;
- automatic spawns (crash recovery, planned recovery, released leases) never
  prepare the engine at all, and preparation and admission share one rule.
"""
import argparse
import hashlib
import json
from pathlib import Path
import shutil

import pytest

from serverctl_pkg import engine_certification as certification
from serverctl_pkg import native_engine as engines
from tests.server.test_native_engine_update import binary

pytestmark = pytest.mark.unit


@pytest.fixture(autouse=True)
def _scrub_ambient_server_env(monkeypatch, tmp_path):
    for name in ('_TOFU_RUNTIME_PORT', 'PORT', 'TOFU_HEARTBEAT_DIR',
                 'TOFU_PROCESS_RSS_RECYCLE_MB', 'TOFU_PROCESS_RSS_RELIEF_MB'):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv('TOFU_DATA_DIR', str(tmp_path / 'project'))


def _project_root(tmp_path: Path) -> Path:
    root = tmp_path / 'project'
    (root / 'data').mkdir(parents=True)
    (root / 'logs').mkdir()
    (root / 'server.py').write_text('raise SystemExit(0)\n')
    (root / 'stop.sh').write_text('#!/bin/sh\nexit 0\n')
    return root

DEST = 'packages/tofu-db/target/certified/tofu-db'
OVERRIDE = engines.UncertifiedEngineOverride(
    decision_id='d' * 32, operator='owner', reason='incident hotfix')
OVERRIDE_PAYLOAD = {'decisionId': 'd' * 32, 'operator': 'owner', 'reason': 'incident hotfix'}


def make_engine_tree(root: Path) -> Path:
    """A synthetic checkout: engine crate, storage contracts, manager files."""
    crate = root / 'packages/tofu-db'
    (crate / 'src').mkdir(parents=True)
    (crate / 'Cargo.toml').write_text(
        '[package]\nname = "tofu-db"\nversion = "0.2.0"\n\n'
        '[package.metadata.tofu]\nexternal-inputs = ["contracts/storage_operations_v1.json"]\n')
    for name in ('Cargo.lock', 'build.rs', 'src/lib.rs'):
        (crate / name).write_text(name + '\n')
    (root / 'contracts').mkdir(exist_ok=True)
    for name in ('storage_v2.json', 'native_storage_connection_v2.json', 'tofudb_ir_v1.json',
                 'storage_operations_v1.json'):
        (root / 'contracts' / name).write_text(json.dumps({'contract': name}))
    (root / '.env').write_text('TOFU_PERSONAL_STORAGE_BACKEND=tofudb\n')
    return root


def deploy(root: Path, candidate: Path, *, contract: str | None = None) -> Path:
    """An earlier deployment through the one deployment owner."""
    from scripts import deploy_tofudb_engine
    deploy_tofudb_engine.deploy(argparse.Namespace(
        binary=str(candidate), dest=str(root / DEST), evidence=None, note='earlier deployment',
        env_file=None, no_env_sync=True, no_smoke=False, dry_run=False),
        storage_contract_sha256=contract)
    return root / DEST


def certify(root: Path, candidate: Path, *, contract: str, failed_check: str | None = None) -> Path:
    """Lay out a record exactly as scripts/engine_certify.py publishes one."""
    identity = engines.build_identity(candidate)['source_sha256']
    directory = certification.record_directory(root, identity, contract)
    directory.mkdir(parents=True)
    shutil.copy2(candidate, directory / 'tofu-db')
    (directory / 'tofu-db').chmod(0o555)
    checks = [{'id': check, 'verdict': 'fail' if check == failed_check else 'pass'}
              for check in certification.REQUIRED_CHECKS]
    (directory / certification.RECORD_FILE).write_text(json.dumps({
        'format': certification.RECORD_FORMAT,
        'verdict': 'pass',
        'source_sha256': identity,
        'binary_sha256': hashlib.sha256((directory / 'tofu-db').read_bytes()).hexdigest(),
        'library_sha256': None,
        'storage_contract_sha256': contract,
        'commit': 'c0ffee' * 6 + 'c0ff',
        'certified_utc': '2026-11-12T03:00:00+00:00',
        'operator': {'user': 'owner'},
        'checks': checks,
    }))
    return directory


def change_engine_source(root: Path, text: str = 'uncertified engine change') -> str:
    (root / 'packages/tofu-db/src/lib.rs').write_text(text)
    return engines.source_fingerprint(root)


@pytest.fixture
def project(tmp_path, monkeypatch):
    monkeypatch.setattr(engines, '_validate_candidate', lambda *_: None)
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: pytest.fail('a restart never downloads an uncertified engine'))
    monkeypatch.setattr(engines, '_build', lambda *_a, **_k: pytest.fail('a restart never compiles an uncertified engine'))
    root = _project_root(tmp_path)
    return make_engine_tree(root)


@pytest.fixture
def audit_records(tmp_path, monkeypatch):
    import lib.log
    directory = tmp_path / 'audit-logs'
    monkeypatch.setattr(lib.log, 'LOG_DIR', str(directory))
    monkeypatch.setattr(lib.log, 'AUDIT_LOG_FILE', str(directory / 'audit.log'))

    def records(event):
        path = directory / 'audit.log'
        rows = [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []
        return [row for row in rows if row.get('event') == event]
    return records


def admit(root, dest, monkeypatch):
    import lib.storage.supervisor as supervisor
    monkeypatch.setattr(supervisor, '_tofudb_checkout_root', lambda: root)
    supervisor._advise_tofudb_engine_staleness(str(dest))


# ── 1. an uncertified HEAD keeps the deployed engine ──────────────────────────

@pytest.mark.parametrize('binding', ['deployment-receipt', 'certification-record'])
def test_uncertified_head_keeps_the_deployed_engine(project, binding, capsys, monkeypatch):
    deployed = engines.source_fingerprint(project)
    contract = engines.storage_contract_sha256(project)
    engine = binary(project / 'staging/tofu-db', deployed)
    if binding == 'deployment-receipt':
        dest = deploy(project, engine, contract=contract)
    else:
        dest = deploy(project, engine)  # a legacy receipt, certified afterwards
        certify(project, engine, contract=contract)
    before = dest.read_bytes()
    head = change_engine_source(project)

    assert engines.prepare(project, {'TOFUDB_BIN': str(dest)}) is False

    assert dest.read_bytes() == before
    output = capsys.readouterr().err
    assert f'engine at HEAD is uncertified: {head[:12]}' in output
    assert f'kept {deployed[:12]}' in output
    decision = engines.parse_engine_decision(output)
    assert decision['decision'] == 'kept'
    assert (decision['headSourceSha256'], decision['deployedSourceSha256']) == (head, deployed)
    assert decision['deployedStorageContractSha256'] == contract
    admit(project, dest, monkeypatch)  # one rule decides preparation and admission


# ── 2. a changed or unknown storage contract refuses ──────────────────────────

@pytest.mark.parametrize('deployed', ['changed-contract', 'changed-ir', 'legacy-receipt', 'nothing-deployed'])
def test_uncertified_head_is_refused_when_the_deployed_engine_cannot_serve_it(project, deployed, monkeypatch):
    engine = binary(project / 'staging/tofu-db', engines.source_fingerprint(project))
    dest = project / DEST
    if deployed == 'changed-contract':
        deploy(project, engine, contract=engines.storage_contract_sha256(project))
        (project / 'contracts/storage_v2.json').write_text('{"contract": "a new operation"}')
    elif deployed == 'changed-ir':
        deploy(project, engine, contract=engines.storage_contract_sha256(project))
        (project / 'contracts/tofudb_ir_v1.json').write_text('{"turn.get": "content_preview_chars"}')
    elif deployed == 'legacy-receipt':
        deploy(project, engine)
    before = dest.read_bytes() if dest.exists() else None
    head = change_engine_source(project)

    with pytest.raises(engines.UncertifiedEngineRefusedError) as refused:
        engines.prepare(project, {'TOFUDB_BIN': str(dest)})

    message = str(refused.value)
    assert f'engine at HEAD is uncertified: {head[:12]}' in message
    assert 'scripts/engine_certify.py --fixture' in message
    assert 'serverctl.py restart --deploy-uncertified-engine' in message
    assert refused.value.decision['decision'] == 'refused'
    assert (dest.read_bytes() if dest.exists() else None) == before
    if dest.exists():
        with pytest.raises(engines.EngineAdmissionRefusedError):
            admit(project, dest, monkeypatch)


def test_implicit_default_enters_the_gate_and_never_deploys_uncertified(
        project, monkeypatch, tmp_path):
    """No explicit backend selects native, and native enters this same gate."""
    (project / '.env').write_text('')
    monkeypatch.setenv('TOFU_DATA_DIR', str(tmp_path))
    head = change_engine_source(project)

    with pytest.raises(engines.UncertifiedEngineRefusedError) as refused:
        engines.prepare(project, {})

    assert f'engine at HEAD is uncertified: {head[:12]}' in str(refused.value)
    assert refused.value.decision['decision'] == 'refused'
    assert not (project / DEST).exists()


# ── 3. the operator override deploys and audits ───────────────────────────────

def test_operator_override_builds_deploys_and_audits_an_uncertified_engine(project, monkeypatch, audit_records):
    dest = deploy(project, binary(project / 'staging/tofu-db', engines.source_fingerprint(project)))
    head = change_engine_source(project)
    built = []

    def build(root, staging, environment, **_):
        built.append(root)
        return binary(staging / 'tofu-db', engines.source_fingerprint(root))
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    monkeypatch.setattr(engines, '_build', build)

    assert engines.prepare(project, {'TOFUDB_BIN': str(dest)}, uncertified_override=OVERRIDE) is True

    assert built == [project.resolve()]
    engines.verify_current(dest, project)
    receipt = json.loads((dest.parent / 'build.json').read_text())
    assert receipt['certification'] == (
        f'UNCERTIFIED operator override {OVERRIDE.decision_id} by owner: incident hotfix')
    assert receipt['storage_contract_sha256'] == engines.storage_contract_sha256(project)
    assert 'evidence' not in receipt
    [record] = audit_records('storage_engine.uncertified_deployed')
    assert record['decision_id'] == OVERRIDE.decision_id
    assert record['source_sha256'] == head
    assert record['binary_sha256'] == receipt['binary_sha256']


# ── 4. a certified HEAD deploys exactly its recorded bytes ────────────────────

def test_certified_head_deploys_exactly_the_recorded_engine(project, capsys):
    dest = deploy(project, binary(project / 'staging/old/tofu-db', engines.source_fingerprint(project)))
    head = change_engine_source(project, 'certified engine change')
    record = certify(project, binary(project / 'staging/new/tofu-db', head),
                     contract=engines.storage_contract_sha256(project))

    assert engines.prepare(project, {'TOFUDB_BIN': str(dest)}) is True

    assert dest.read_bytes() == (record / 'tofu-db').read_bytes()
    receipt = json.loads((dest.parent / 'build.json').read_text())
    assert receipt['evidence'] == str(record / certification.RECORD_FILE)
    assert receipt['storage_contract_sha256'] == engines.storage_contract_sha256(project)
    assert receipt['certification'].startswith(f'certified engine {head[:12]}')
    assert engines.parse_engine_decision(capsys.readouterr().err)['decision'] == 'deployed-certified'
    assert engines.prepare(project, {'TOFUDB_BIN': str(dest)}) is False


@pytest.mark.parametrize('defect', ['tampered-binary', 'other-storage-contract', 'failed-check'])
def test_a_record_that_does_not_certify_head_is_never_deployed(project, defect):
    dest = deploy(project, binary(project / 'staging/old/tofu-db', engines.source_fingerprint(project)))
    before = dest.read_bytes()
    head = change_engine_source(project)
    contract = engines.storage_contract_sha256(project)
    record = certify(project, binary(project / 'staging/new/tofu-db', head),
                     contract='0' * 64 if defect == 'other-storage-contract' else contract,
                     failed_check='ff-native' if defect == 'failed-check' else None)
    if defect == 'tampered-binary':
        (record / 'tofu-db').chmod(0o755)
        (record / 'tofu-db').write_text((record / 'tofu-db').read_text() + '# changed\n')

    with pytest.raises(engines.UncertifiedEngineRefusedError):
        engines.prepare(project, {'TOFUDB_BIN': str(dest)})
    assert dest.read_bytes() == before


# ── 5. a normal start certifies HEAD itself, or refuses before any stop ───────

def _git(root: Path, *argv: str) -> None:
    import subprocess
    subprocess.run(['git', '-C', str(root), '-c', 'user.name=t', '-c', 'user.email=t@example.invalid',
                    '-c', 'commit.gpgsign=false', *argv], check=True, capture_output=True)


def _ir_only_change_after_deployment(project: Path, monkeypatch) -> tuple[Path, Path]:
    """The 2026-11-16 shape: deployed engine bound to the old contract, then an IR change lands."""
    (project / '.gitignore').write_text('packages/tofu-db/target/\nstaging/\ndata/\nlogs/\n')
    _git(project, 'init', '-q')
    _git(project, 'add', '-A')
    _git(project, 'commit', '-q', '-m', 'deployed generation')
    dest = deploy(project, binary(project / 'staging/old/tofu-db', engines.source_fingerprint(project)),
                  contract=engines.storage_contract_sha256(project))
    (project / 'contracts/tofudb_ir_v1.json').write_text('{"turn.get": "content_preview_chars"}')
    change_engine_source(project, 'regenerated IR operations')  # f87e54390c also changed the engine
    _git(project, 'commit', '-q', '-am', 'IR: turn.get content_preview_chars')
    authority = project / 'data/tofudb-authority'
    (authority / 'payload-segments').mkdir(parents=True)
    (authority / 'CONTROL').write_text('control')
    (authority / 'LOCK').write_text('')
    monkeypatch.setenv('TOFUDB_BIN', str(dest))
    monkeypatch.delenv('TOFU_PERSONAL_STORAGE_BACKEND', raising=False)
    monkeypatch.delenv('TOFUDB_EXPECTED_SHA256', raising=False)
    return dest, authority


# ── shared contract identity and deployment receipts ──────────────────────────

def test_storage_contract_identity_covers_application_and_compiled_contracts(project):
    before = engines.storage_contract_sha256(project)
    (project / 'VERSION').write_text('9.9.9')
    (project / 'contracts/unrelated_v1.json').write_text('{}')
    assert engines.storage_contract_sha256(project) == before
    # tofudb_ir_v1.json: an engine kept across the turn.get content_preview_chars
    # IR change ignored the field and the assignment list failed (500, 2026-11-16).
    for name in ('storage_v2.json', 'native_storage_connection_v2.json', 'tofudb_ir_v1.json',
                 'storage_operations_v1.json'):
        (project / 'contracts' / name).write_text('{"changed": true}')
        assert engines.storage_contract_sha256(project) != before
        before = engines.storage_contract_sha256(project)


def test_storage_contract_identity_covers_engine_sources_generated_from_shared_contracts(project):
    """A contract the engine's generators read (Transaction IR, search, sync
    vocabulary, ...) is shared through the sources generated from it: what
    the engine compiles from it is part of the identity, its prose is not."""
    shared = project / 'contracts/shared_v1.json'
    shared.write_text('{"bound": 1, "description": "before"}')
    generated = project / 'packages/tofu-db/src/generated_shared.rs'
    generated.write_text('pub const BOUND: u64 = 1;\n')
    nested = project / 'packages/tofu-db/src/turn/tokens.generated.rs'
    nested.parent.mkdir()
    nested.write_text('pub const TOKENS: &[&str] = &["a"];\n')
    before = engines.storage_contract_sha256(project)

    shared.write_text('{"bound": 1, "description": "prose only"}')
    (project / 'packages/tofu-db/src/handwritten.rs').write_text('fn engine_only() {}\n')
    assert engines.storage_contract_sha256(project) == before

    for source, changed in ((generated, 'pub const BOUND: u64 = 2;\n'),
                            (nested, 'pub const TOKENS: &[&str] = &["a", "b"];\n')):
        source.write_text(changed)
        assert engines.storage_contract_sha256(project) != before
        before = engines.storage_contract_sha256(project)


def test_new_engine_bytes_never_inherit_the_previous_deployments_evidence(project):
    from scripts import deploy_tofudb_engine
    dest = project / DEST

    def install(candidate, **fields):
        namespace = argparse.Namespace(
            binary=str(candidate), dest=str(dest), evidence=fields.get('evidence'), note=fields.get('note'),
            env_file=None, no_env_sync=True, no_smoke=False, dry_run=False)
        deploy_tofudb_engine.deploy(namespace, storage_contract_sha256=fields.get('contract'))
        return json.loads((dest.parent / 'build.json').read_text())

    first = install(binary(project / 'staging/a/tofu-db', '1' * 64),
                    evidence='/tmp/evidence-for-a.json', note='certified a', contract='c' * 64)
    assert (first['evidence'], first['certification'], first['storage_contract_sha256']) == (
        '/tmp/evidence-for-a.json', 'certified a', 'c' * 64)
    repinned = install(dest)  # pin-only redeploy of the same bytes keeps their provenance
    assert repinned['evidence'] == '/tmp/evidence-for-a.json'
    assert repinned['storage_contract_sha256'] == 'c' * 64
    second = install(binary(project / 'staging/b/tofu-db', '2' * 64), note='automatic')
    assert 'evidence' not in second
    assert 'storage_contract_sha256' not in second
    assert second['certification'] == 'automatic'
