"""Build all declared outputs via tofu-xtask before the CLI can publish any of them.
Entry: build_outputs; OUTPUT_PATHS is the sole output-path map. Input snapshot lifetime is one call."""

from __future__ import annotations

import json
import os
import subprocess

from .auxiliary import automation_runtime, load_worker
from .inputs import ContractInputs
from .validation import load_ir

OUTPUT_PATHS = {
    'receipts': 'lib/storage_authority_sql/generated_storage_receipts.py',
    'paper': 'packages/tofu-db/src/generated_paper_build.rs',
    'ir': 'packages/tofu-db/src/generated_tofudb_ir.rs',
    'migration': 'lib/storage_authority_sql/migration/generated_tofudb_migration.py',
    'search': 'packages/tofu-db/src/generated_conversation_search.rs',
    'worker': 'lib/storage/generated_worker_job_contract.py',
    'clock': 'lib/storage_authority_sql/native_worker_clock/generated_clock_contract.h',
    'billing': 'lib/storage_authority_sql/generated_billing_contract.py',
}


def build_outputs(inputs: ContractInputs) -> dict[str, str]:
    contract = load_ir(inputs)
    search = inputs.read_json(inputs.search_source)
    worker = load_worker(inputs)
    paper = inputs.contract('paper_build_v1.schema.json')
    automation = inputs.contract('automation_v1.schema.json')
    automation_runtime(inputs)
    automation_storage = inputs.contract('automation_storage_v1.schema.json')
    automation_actions = inputs.contract('automation_actions_v1.json')
    automation_skill_sources = inputs.contract('automation_skill_sources_v1.json')
    catalog = inputs.contract('storage_operations_v1.json')

    bundle = {
        'tofudb_ir_v1.json': contract,
        'storage_operations_v1.json': catalog,
        'conversation_search_v2.json': search,
        'worker_job_lifecycle_v1.json': worker,
        'paper_build_v1.schema.json': paper,
        'automation_v1.schema.json': automation,
        'automation_storage_v1.schema.json': automation_storage,
        'automation_actions_v1.json': automation_actions,
        'automation_skill_sources_v1.json': automation_skill_sources,
    }

    from serverctl_pkg.native_engine import resolve_cargo

    cargo, environment = resolve_cargo(os.environ, root=inputs.root)
    if cargo is None:
        raise RuntimeError(
            'the tofudb-ir renderer needs Rust: no cargo found '
            '(set CARGO_HOME/RUSTUP_HOME in the environment or .env)')
    manifest = inputs.root / 'packages' / 'tofu-xtask' / 'Cargo.toml'
    command = [
        cargo, 'run', '--quiet', '--locked',
        '--manifest-path', str(manifest), '--',
        'tofudb-ir', '--root', str(inputs.root),
        '--bundle-stdin', '--emit-json',
    ]
    result = subprocess.run(
        command,
        cwd=inputs.root,
        env=environment,
        input=json.dumps(bundle, ensure_ascii=False),
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        message = result.stderr.strip().removeprefix('tofu-xtask: ')
        raise ValueError(message or 'tofu-xtask tofudb-ir failed')
    return json.loads(result.stdout)
