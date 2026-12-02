#!/usr/bin/env python3
"""Fail when retired architecture or incident-only notation re-enters source."""
from __future__ import annotations

import ast
from pathlib import Path
import re
import subprocess
import sys
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
_DEFAULT_ROOT = ROOT
_ORIG_PATH_READ_TEXT = Path.read_text

RETIRED_PATHS = (
    ROOT / "lib/push.py", ROOT / "lib/task_runtime.py",
    ROOT / "routes/turns_v2.py", ROOT / "routes/legacy_redirects.py",
    ROOT / "frontend/src/core/attempt-stream.ts",
    ROOT / "tests/_migrate_api_response.py", ROOT / "tests/_migrate_http_client.py",
    ROOT / "tests/_migrate_request_parser.py", ROOT / "tests/_migrate_charter_kinds.py",
    ROOT / "static/icons/onigiri-new.png", ROOT / "static/icons/onigiri-new.svg",
    ROOT / "static/icons/onigiri-old.svg", ROOT / "propaganda",
)
FORBIDDEN_TEXT = (
    (re.compile(r"\blib\.push\b"), "use the sole PushHub owner lib.agent_core.push"),
    (re.compile(r"from\s+lib\s+import\s+push\b"), "use lib.agent_core.push"),
    (re.compile(r"\blib\.task_runtime\b"), "use lib.agent_core.task_runtime"),
    (re.compile(r"pt_[0-9a-f]{6,}"), "incident/board identifiers belong in Git history"),
    (re.compile(r"/api/v2/conversations"), "conversation v2 HTTP surface is retired"),
    (re.compile(r"/api/chat/stream"), "use task replay SSE or Conversation Sync v3"),
    (re.compile(r"/api/v1/chat/send"), "use Conversation Sync v3 turn commands"),
    (re.compile(r"/api/v1/chat/continue"), "use Conversation Sync v3 attempts"),
    (re.compile(r"\bisTurnAuthorityActive\b"), "conversation authority is unconditional"),
    (re.compile(r"\blegacy-attempt-sse\b"), "use the semantic task-sse transport"),
    (re.compile(r"\bTurnStoreV2\b"), "use ConversationTurnStore"),
    (
        re.compile(r"\b(?:_sync_result_to_conversation|_sync_partial_to_conversation|_committedMsg|committedMessage|_append_vu_message_to_conv|_presync_parent_reply)\b"),
        "messages-array mirror and committed-message transport are retired",
    ),
)
_STORAGE_RUNTIME_APPROVED_EDGES = {
    ("lib.storage.warmup", "lib.observability"): ("shared instrumented thread-pool metrics; execution worker composition is runtime-only", frozenset()),
    ("lib.storage.client", "lib.observability"): ("lazy storage RPC metric recording; observability imports no execution at load", frozenset()),
    ("lib.storage.v2_client", "lib.observability"): ("lazy storage RPC metric recording; observability imports no execution at load", frozenset()),
}


def _ensure_repo_path() -> None:
    repo_root = str(Path(__file__).resolve().parents[1])
    if repo_root not in sys.path:
        sys.path.insert(0, repo_root)


def _rust(op: str, payload: dict[str, Any]) -> Any:
    _ensure_repo_path()
    from tofu_db import _ops_rust_bridge
    return _ops_rust_bridge.call(op, payload)


def _under(path: Path, root: Path) -> bool:
    try:
        path.resolve().relative_to(root)
        return True
    except ValueError:
        return False


def _is_facade_assign(t: ast.expr) -> bool:
    return (isinstance(t, ast.Attribute) and t.attr == "__class__" and isinstance(t.value, ast.Subscript)
            and isinstance(t.value.value, ast.Attribute) and t.value.value.attr == "modules"
            and isinstance(t.value.value.value, ast.Name) and t.value.value.value.id == "sys")


def _extract_py_facts(paths: list[Path], *, want_imports: bool = False, want_attrs: bool = False, want_facade: bool = False) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    for path in paths:
        if path.suffix != ".py":
            continue
        try:
            source = path.read_text(encoding="utf-8")
            if want_facade and not want_imports and not want_attrs and "__class__" not in source:
                continue
            tree = ast.parse(source, filename=str(path))
        except (FileNotFoundError, SyntaxError, OSError):
            continue
        events: list[list[Any]] = []
        for node in ast.walk(tree):
            if want_imports and isinstance(node, ast.Import):
                events.append(["im", node.lineno, [a.name for a in node.names]])
            elif want_imports and isinstance(node, ast.ImportFrom):
                events.append(["if", node.lineno, str(node.module or ""), [a.name for a in node.names]])
            elif want_attrs and isinstance(node, ast.Attribute):
                events.append(["at", node.lineno, node.attr])
            elif want_facade and isinstance(node, ast.Assign):
                events.extend(["fm", node.lineno] for t in node.targets if _is_facade_assign(t))
        out.append({"path": str(path.resolve()), "name": path.name, "events": events})
    return out


def authored_sources() -> list[Path]:
    return [Path(p) for p in _rust("scripts.check_architecture.authored_sources", {"root": str(ROOT)})]


def load_frontend_architecture_contract() -> dict[str, Any]:
    return _rust("scripts.check_architecture.load_frontend_architecture_contract", {"root": str(ROOT)})


def _debt_source_paths(debt: dict[str, Any]) -> list[Path]:
    return [Path(p) for p in _rust("scripts.check_architecture.debt_source_paths", {"root": str(ROOT), "debt": debt})]


def measure_frontend_legacy_debt(debt: dict[str, Any]) -> tuple[int, list[tuple[Path, int]]]:
    res = _rust("scripts.check_architecture.measure_frontend_legacy_debt", {"debt": debt, "paths": [str(p) for p in _debt_source_paths(debt)]})
    return res["total"], [(Path(p), n) for p, n in res["rows"]]


def frontend_legacy_debt_violations() -> tuple[list[str], list[str]]:
    debts = load_frontend_architecture_contract()["legacyDebt"]
    measurements = []
    for debt in debts:
        total, rows = measure_frontend_legacy_debt(debt)
        measurements.append({"total": total, "rows": [[str(p), n] for p, n in rows]})
    res = _rust("scripts.check_architecture.format_frontend_debt_violations", {"root": str(ROOT), "debts": debts, "measurements": measurements})
    return res["output"], res["violations"]


def route_llm_bypass_violations(paths: list[Path], *, routes_root: Path | None = None) -> list[str]:
    rr = (routes_root or (ROOT / "routes")).resolve()
    files = _extract_py_facts([p for p in paths if p.suffix == ".py" and _under(p, rr)], want_imports=True, want_attrs=True)
    return _rust("scripts.check_architecture.route_llm_bypass_violations", {"root": str(ROOT), "routes_root": str(rr), "files": files})


def import_direction_violations(
    paths: list[Path], *, lib_root: Path | None = None, routes_root: Path | None = None,
    sidecar_root: Path | None = None, composition_roots: frozenset[Path] | None = None,
    shared_modules: frozenset[str] | None = None, shared_paths: frozenset[Path] | None = None,
) -> list[str]:
    rl, rr = (lib_root or ROOT / "lib").resolve(), (routes_root or ROOT / "routes").resolve()
    rs = (sidecar_root or _DEFAULT_ROOT / "lib" / "storage_authority_sql").resolve()
    files = _extract_py_facts([p for p in paths if p.suffix == ".py" and (_under(p, rs) or _under(p, rl) or _under(p, rr))], want_imports=True)
    return _rust("scripts.check_architecture.import_direction_violations", {
        "root": str(ROOT), "default_root": str(_DEFAULT_ROOT), "lib_root": str(rl), "routes_root": str(rr), "sidecar_root": str(rs),
        "composition_roots": None if composition_roots is None else [str(p.resolve()) for p in composition_roots],
        "shared_modules": None if shared_modules is None else sorted(shared_modules),
        "shared_paths": None if shared_paths is None else [str(p.resolve()) for p in shared_paths],
        "files": files,
    })


def storage_execution_boundary_violations(
    *, root: Path | None = None, storage_roots: tuple[str, ...] | None = None,
    load_roots: tuple[str, ...] | None = None, lazy_entry: str | None = None,
    approved_edges: dict[tuple[str, str], tuple[str, frozenset[str]]] | None = None,
) -> list[str]:
    _ensure_repo_path()
    from scripts import code_structure_metrics as csm
    base = root if root is not None else ROOT
    files: dict[str, dict[str, list[dict[str, Any]]]] = {}
    for name in _rust("scripts.check_architecture.list_lib_py_files", {"root": str(base)}):
        text = csm._read(base, name)
        if text is None:
            continue
        try:
            tree = ast.parse(text, filename=name)
        except SyntaxError:
            continue
        files[name] = {"eager": [csm._import_spec(n) for n in csm._toplevel_imports(tree)], "all": [csm._import_spec(n) for n in csm._all_imports(tree)]}
    edges = approved_edges if approved_edges is not None else _STORAGE_RUNTIME_APPROVED_EDGES
    return _rust("scripts.check_architecture.storage_execution_boundary_violations", {
        "files": files, "storage_roots": None if storage_roots is None else list(storage_roots),
        "load_roots": None if load_roots is None else list(load_roots), "lazy_entry": lazy_entry,
        "approved_edges": [[m, d, r, sorted(a)] for (m, d), (r, a) in edges.items()],
    })


def module_facade_mutation_violations(paths: list[Path], *, allowed: frozenset[Path] | None = None) -> list[str]:
    return _rust("scripts.check_architecture.module_facade_mutation_violations", {
        "default_root": str(_DEFAULT_ROOT), "allowed": None if allowed is None else [str(p.resolve()) for p in allowed],
        "files": _extract_py_facts(paths, want_facade=True),
    })


def lib_init_ratchet_violations(*, init_path: Path | None = None, max_lines: int | None = None, max_env_reads: int | None = None) -> list[str]:
    return _rust("scripts.check_architecture.lib_init_ratchet_violations", {
        "init_path": str(init_path or (_DEFAULT_ROOT / "lib" / "__init__.py")), "max_lines": max_lines, "max_env_reads": max_env_reads,
    })


def lib_toplevel_ratchet_violations(*, maximum: int | None = None) -> list[str]:
    return _rust("scripts.check_architecture.lib_toplevel_ratchet_violations", {"root": str(ROOT), "maximum": maximum})


def project_registry_owner_violations(paths: list[Path], *, root: Path | None = None) -> list[str]:
    return _rust("scripts.check_architecture.project_registry_owner_violations", {
        "root": str((root or ROOT).resolve()), "paths": [str(p.resolve()) for p in paths if p.suffix == ".py"],
    })


def import_cycle_violations(cycles: list[list[str]] | None = None, *, frozen: tuple[frozenset[str], ...] | None = None) -> list[str]:
    if cycles is None:
        _ensure_repo_path()
        from scripts.code_structure_metrics import import_cycles
        try:
            cycles = import_cycles(ROOT)
        except (OSError, subprocess.CalledProcessError) as exc:
            detail = getattr(exc, "stderr", b"") or str(exc)
            if b"not a git repository" in (detail if isinstance(detail, bytes) else detail.encode()).lower():
                return []
            return [f"cannot enumerate modules for the import-cycle check: {exc}"]
    return _rust("scripts.check_architecture.import_cycle_violations", {
        "cycles": cycles, "frozen": None if frozen is None else [sorted(c) for c in frozen],
    })


def main() -> int:
    violations: list[str] = []
    debt_output: list[str] = []
    try:
        debt_output, debt_violations = frontend_legacy_debt_violations()
        violations.extend(debt_violations)
    except ValueError as exc:
        violations.append(str(exc))
    violations.extend(_rust("scripts.check_architecture.check_retired_paths", {"root": str(ROOT), "retired_paths": [str(p) for p in RETIRED_PATHS]}))
    sources = authored_sources()
    for chunk in (
        route_llm_bypass_violations(sources), import_direction_violations(sources),
        storage_execution_boundary_violations(), module_facade_mutation_violations(sources),
        lib_init_ratchet_violations(), lib_toplevel_ratchet_violations(),
        project_registry_owner_violations(sources + sorted(ROOT.glob("bundles/*/tofu_*/**/*.py"))),
        import_cycle_violations(),
    ):
        violations.extend(chunk)
    scan_payload: dict[str, Any] = {
        "root": str(ROOT), "existing_violations": len(violations),
        "forbidden_text": [[p.pattern, reason] for p, reason in FORBIDDEN_TEXT],
    }
    if Path.read_text is not _ORIG_PATH_READ_TEXT:
        entries: list[dict[str, Any]] = []
        for path in sources:
            rel = str(path.relative_to(ROOT))
            try:
                entries.append({"rel": rel, "text": path.read_text(encoding="utf-8"), "error": None})
            except FileNotFoundError:
                continue
            except OSError as exc:
                entries.append({"rel": rel, "text": None, "error": f"{rel}: cannot read authored source: {exc}"})
        scan_payload["provided_entries"] = entries
    else:
        scan_payload["source_paths"] = [str(p) for p in sources]
    scan = _rust("scripts.check_architecture.scan_forbidden_text", scan_payload)
    violations.extend(scan["violations"])
    if violations:
        print("architecture-check: FAILED")
        if debt_output:
            print("\n".join(debt_output))
        print("\n".join(f"- {item}" for item in violations))
        return 1
    print("\n".join(debt_output))
    print(f"architecture-check: OK ({scan['checked_sources']} authored files)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
