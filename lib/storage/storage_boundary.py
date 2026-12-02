"""Static production cutover gate for exclusive Sidecar ownership.

Repo scanning, boundary cache management, marker regex filtering, receiver
classification, owner-stamp parsing, and report formatting execute in pure Rust
(`packages/tofu-storage-ops`).
"""

from __future__ import annotations

import ast
from dataclasses import dataclass
from pathlib import Path
import socket

from lib.storage._ops_rust_bridge import call as _ops_call
from runtime_guards import pid_is_alive
from runtime_path_policy import get_runtime_base

_DRIVERS = frozenset({'sqlite3', 'psycopg', 'psycopg2'})
_BANNED_CALLS = frozenset({
    'get_thread_db', 'pooled_db', 'write_transaction',
    'db_execute_with_retry', 'allocate_scoped_sequence', 'lock_scoped_sequence',
})
_TRANSACTION_METHODS = frozenset({'cursor', 'commit', 'rollback'})
_SQL_PREFIXES = (
    'select ', 'insert ', 'update ', 'delete ', 'create ', 'alter ',
    'drop ', 'pragma ', 'begin ', 'commit ', 'rollback ', 'vacuum ',
)
_BOUNDARY_CACHE_NAME = '.tofu-storage-boundary-cache.json'


@dataclass(frozen=True, slots=True)
class BoundaryViolation:
    path: str
    line: int
    capability: str

    def as_dict(self) -> dict[str, object]:
        return {'path': self.path, 'line': self.line, 'capability': self.capability}


def _boundary_cache_path() -> Path:
    return Path(get_runtime_base()) / 'data' / _BOUNDARY_CACHE_NAME


def _mentions_boundary_marker(path: Path) -> bool:
    return bool(_ops_call('storage.boundary.mentions_marker', {'path': str(path)}))


def _receiver_identifiers(node: ast.AST) -> list[str]:
    identifiers: list[str] = []
    cur = node
    while isinstance(cur, ast.Attribute):
        identifiers.append(cur.attr)
        cur = cur.value
    if isinstance(cur, ast.Name):
        identifiers.append(cur.id)
    elif isinstance(cur, ast.Subscript):
        return _receiver_identifiers(cur.value)
    return identifiers


def _scan_python_file(path: Path, relative: str) -> list[BoundaryViolation]:
    try:
        source = path.read_text(encoding='utf-8')
        tree = ast.parse(source, filename=relative)
    except (OSError, SyntaxError) as exc:
        return [BoundaryViolation(relative, int(getattr(exc, 'lineno', 0) or 0), 'unscannable_python')]

    def db_receiver(node: ast.AST) -> bool:
        idents = _receiver_identifiers(node)
        return bool(idents and _ops_call('storage.boundary.check_database_receiver', {'identifiers': idents}))

    violations: list[BoundaryViolation] = []
    socket_names = {'socket'}
    calls: list[ast.Call] = []
    for node in ast.walk(tree):
        if isinstance(node, ast.Call):
            calls.append(node)
        elif isinstance(node, ast.Import):
            for alias in node.names:
                if alias.name == 'websockets':
                    socket_names.add(alias.asname or alias.name)
                if alias.name.split('.')[0] in _DRIVERS:
                    violations.append(BoundaryViolation(relative, node.lineno, 'database_driver_import'))
        elif isinstance(node, ast.ImportFrom):
            if node.module == 'socket':
                socket_names.update(a.asname or a.name for a in node.names)
            if (node.module or '').split('.')[0] in _DRIVERS:
                violations.append(BoundaryViolation(relative, node.lineno, 'database_driver_import'))
        elif isinstance(node, ast.Assign) and isinstance(node.value, ast.Call) and isinstance(node.value.func, ast.Attribute) and node.value.func.attr == 'socket':
            socket_names.update(t.id for t in node.targets if isinstance(t, ast.Name))

    for node in calls:
        fn = node.func
        if isinstance(fn, ast.Name) and fn.id in _BANNED_CALLS:
            violations.append(BoundaryViolation(relative, node.lineno, fn.id))
        elif isinstance(fn, ast.Attribute):
            if fn.attr in _TRANSACTION_METHODS and db_receiver(fn.value):
                violations.append(BoundaryViolation(relative, node.lineno, f'direct_{fn.attr}'))
            elif fn.attr in {'connect', 'execute', 'executemany'}:
                if fn.attr == 'connect' and isinstance(fn.value, ast.Name) and fn.value.id in socket_names:
                    continue
                first = node.args[0].value if node.args and isinstance(node.args[0], ast.Constant) and isinstance(node.args[0].value, str) else None
                connects_db = fn.attr == 'connect' and (db_receiver(fn.value) or bool(node.args) or bool(node.keywords))
                if connects_db or (first is not None and first.lstrip().lower().startswith(_SQL_PREFIXES)):
                    violations.append(BoundaryViolation(relative, node.lineno, f'direct_{fn.attr}'))
    if ('tofu' + '.schema') in source:
        violations.append(BoundaryViolation(relative, 0, 'executable_plugin_schema_callback'))
    return violations


def scan_storage_boundary(project_root: Path) -> list[BoundaryViolation]:
    """Return every forbidden in-process storage capability in production."""
    root = project_root.resolve()
    cache_path = str(_boundary_cache_path())
    prep = _ops_call('storage.boundary.prepare_scan', {'project_root': str(root), 'cache_path': cache_path})
    scanned = {
        rel: [v.as_dict() for v in _scan_python_file(root / rel, rel)]
        for rel in prep['files_to_scan']
    }
    rows = _ops_call('storage.boundary.finalize_scan', {
        'project_root': str(root), 'cache_path': cache_path,
        'cached_violations': prep['cached_violations'],
        'reused_entries': prep['reused_entries'],
        'pending_signatures': prep['pending_signatures'],
        'scanned_violations': scanned,
    })
    return [BoundaryViolation(r['path'], int(r['line']), r['capability']) for r in rows]


def _format_boundary_report(violations: list[BoundaryViolation]) -> dict[str, object]:
    return _ops_call('storage.boundary.format_report', {'violations': [v.as_dict() for v in violations]})


def boundary_report(project_root: Path) -> dict[str, object]:
    report = _format_boundary_report(scan_storage_boundary(project_root))
    report.pop('refusal_message', None)
    return report


def strict_inventory(project_root: Path) -> dict[str, object]:
    """Measure every direct storage capability outside the Sidecar."""
    root = project_root.resolve()
    relatives = _ops_call('storage.boundary.list_strict_files', {'project_root': str(root)})
    per_file = {
        rel: [v.as_dict() for v in found]
        for rel in relatives
        if (found := _scan_python_file(root / rel, rel))
    }
    return _ops_call('storage.boundary.finalize_strict_inventory', {'per_file': per_file})


def _owner_record(path: Path, *, kind: str) -> dict[str, object]:
    record = _ops_call('storage.boundary.parse_owner_record', {'path': str(path), 'kind': kind, 'hostname': socket.gethostname()})
    if record.pop('needs_pid_check', False):
        if pid_is_alive(int(record['pid'])):
            record['active'] = True
        else:
            record['status'] = 'stale'
    return record


def cutover_report(project_root: Path) -> dict[str, object]:
    root = project_root.resolve()
    static = boundary_report(root)
    data_dir = root / 'data'
    owners = [
        _owner_record(data_dir / '.server.lock', kind='web'),
        _owner_record(data_dir / '.storage-sidecar-lease.json', kind='sidecar'),
    ]
    quiescent = not any(owner['active'] for owner in owners)
    return {'ready': bool(static['ready'] and quiescent), 'static_boundary': static, 'ownership': {'quiescent': quiescent, 'owners': owners}}


def require_exclusive_sidecar_boundary(project_root: Path) -> None:
    report = _format_boundary_report(scan_storage_boundary(project_root))
    if not report['ready']:
        raise RuntimeError(str(report['refusal_message']))


__all__ = ['BoundaryViolation', 'boundary_report', 'cutover_report', 'require_exclusive_sidecar_boundary', 'scan_storage_boundary', 'strict_inventory']
