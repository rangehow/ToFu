"""Resolve only generated-artifact conflicts during Git integration (Rust registry)."""
from __future__ import annotations

import os
from pathlib import Path
import subprocess
import sys
import tempfile

from lib.project_mod import _rust_bridge

_CAT = _rust_bridge.call('w14e_gi_catalog', {})
I18N_OUTPUTS = tuple(_CAT['I18N_OUTPUTS'])
RUNTIME_OUTPUT = str(_CAT['RUNTIME_OUTPUT'])
STYLE_OUTPUTS = tuple(_CAT['STYLE_OUTPUTS'])
VITE_GRAPH_ROOT = str(_CAT['VITE_GRAPH_ROOT'])
GENERATORS = {k: tuple(v) for k, v in _CAT['GENERATORS'].items()}
INPUT_ROOTS = {k: tuple(v) for k, v in _CAT['INPUT_ROOTS'].items()}
OUTPUT_PATTERNS = {k: tuple(v) for k, v in _CAT['OUTPUT_PATTERNS'].items()}
CONFLICT_GENERATORS = {k: tuple(v) for k, v in _CAT['CONFLICT_GENERATORS'].items()}
CONFLICT_INPUT_ROOTS = {k: tuple(v) for k, v in _CAT['CONFLICT_INPUT_ROOTS'].items()}
CONFLICT_OUTPUT_PATTERNS = {k: tuple(v) for k, v in _CAT['CONFLICT_OUTPUT_PATTERNS'].items()}


class GeneratedOutputError(RuntimeError):
    """A generated family could not be rebuilt from its merged sources."""


def output_family(path):
    return _rust_bridge.call('w14e_gi_output_family', {'path': path})


def vite_graph_path(path):
    return bool(_rust_bridge.call('w14e_gi_vite_graph_path', {'path': path}))


def conflict_output_family(path):
    return _rust_bridge.call('w14e_gi_conflict_output_family', {'path': path})


def _patterns(family):
    return OUTPUT_PATTERNS.get(family) or CONFLICT_OUTPUT_PATTERNS[family]


def affected_families(paths):
    return set(_rust_bridge.call('w14e_gi_affected_families', {'paths': list(paths)}))


def family_roots(families):
    return list(_rust_bridge.call('w14e_gi_family_roots', {'families': list(families)}))


def _command(family, *, check):
    return list(_rust_bridge.call('w14e_gi_command', {
        'family': family, 'check': bool(check), 'python_exe': sys.executable,
    }))


def _families(paths):
    res = _rust_bridge.call('w14e_gi_classify_conflicts', {'paths': list(paths)})
    return (None, []) if res is None else (set(res['families']), list(res['previews']))


def build_outputs(source_root, families, files, *, committed):
    """Generate/check from captured bytes in a private directory; return only outputs."""
    with tempfile.TemporaryDirectory(prefix='tofu-generated-snapshot-') as directory:
        root = Path(directory)
        for path, data in files.items():
            target = root / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(data)
        try:
            for family in sorted(families):
                _generator(_command(family, check=False), root, source_root)
                if committed or family != 'i18n':
                    _generator(_command(family, check=True), root, source_root)
        except (OSError, subprocess.SubprocessError, ValueError) as error:
            raise GeneratedOutputError(f'Generated-output rebuild failed: {error}') from error
        outputs = {}
        for family in families:
            for pattern in OUTPUT_PATTERNS[family]:
                for path in root.glob(pattern):
                    if path.is_symlink() or not path.is_file():
                        raise GeneratedOutputError(f'Unsupported generated output: {path.relative_to(root)}')
                    outputs[path.relative_to(root).as_posix()] = path.read_bytes()
        return outputs


def _generator(argv, cwd, source_root):
    from lib.project_mod.activity_supervised_process import run_activity_supervised
    from lib.project_mod.workspace_runtime import prepare_workspace_runtime
    from lib.tools.process_environment import inherited_child_environment

    prepare_workspace_runtime(str(source_root), str(cwd), restricted=True)
    environment = {k: v for k, v in inherited_child_environment().items()
                   if not k.upper().startswith('GIT_')}
    if argv[0] == sys.executable:
        from serverctl_pkg.native_engine import resolve_cargo
        _cargo, environment = resolve_cargo(environment, root=Path(source_root))
    elif argv[0] == 'node':
        python = Path(source_root) / '.venv' / 'bin' / 'python3'
        environment['TOFU_PYTHON'] = str(python if python.is_file() else sys.executable)
    if argv[0] in (sys.executable, 'node'):
        environment['PYTHONPATH'] = os.pathsep.join(
            part for part in (str(source_root), environment.get('PYTHONPATH', '')) if part)
    result = run_activity_supervised(argv, cwd=cwd, env=environment, stall_seconds=120.0)
    if result.returncode:
        raise GeneratedOutputError(
            f'{argv[1]} failed: {(result.stderr or result.stdout).strip()[:700]}')


def resolve_generated_conflicts(root, conflicts, task_revision, git, *, source_root=None):
    """Rebuild known outputs from the private index's merged source bytes."""
    root = Path(root)
    source_root = Path(source_root) if source_root is not None else root
    families, previews = _families(conflicts)
    if families is None or (not families and not previews):
        return None
    run = lambda args, **kwargs: git(root, args, check=True, **kwargs)
    roots = family_roots(families)
    listed = list(dict.fromkeys(
        p for p in run(['ls-files', '-z', '--', *roots]).stdout.split('\0') if p))
    outputs = sorted({p for p in listed if conflict_output_family(p) in families})
    entries = run(['ls-tree', '-z', task_revision, '--', *conflicts]).stdout
    try:
        records = _rust_bridge.call('w14e_gi_parse_ls_tree_records', {
            'entries_stdout': entries, 'conflicts': list(conflicts),
        })
    except RuntimeError as error:
        raise GeneratedOutputError(str(error)) from error
    run(['update-index', '-z', '--index-info'], stdin=records)
    if not families:
        return sorted(set(previews))
    with tempfile.TemporaryDirectory(prefix='tofu-generated-merge-') as directory:
        merged = Path(directory)
        if listed:
            run(['checkout-index', '-z', '--stdin', '--prefix', str(merged) + os.sep],
                stdin=''.join(p + '\0' for p in listed))
        try:
            for family in sorted(families):
                _generator(_command(family, check=False), merged, source_root)
            for family in families:
                for pattern in _patterns(family):
                    outputs.extend(p.relative_to(merged).as_posix() for p in merged.glob(pattern))
        except (OSError, subprocess.SubprocessError) as error:
            raise GeneratedOutputError(f'Generated-output rebuild failed: {error}') from error
        run(['--work-tree', str(merged), 'add', '-A', '--', *outputs])
    return sorted(set(outputs) | set(previews))
