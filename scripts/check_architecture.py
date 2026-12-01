#!/usr/bin/env python3
"""Fail when retired architecture or incident-only notation re-enters source.

Inputs: explicit retired paths plus authored Python/JavaScript/TypeScript under
lib/, routes/, and frontend/src/.
Also enforces the code-structure owners of docs/ARCHITECTURE.md ("Code
structure"): one registered-project owner and the frozen import-cycle baseline.
Output: a bounded list of violations and a non-zero exit status.
Dependencies: standard library and scripts/code_structure_metrics.py (also
standard library only); generated delivery artifacts are excluded.
"""

from __future__ import annotations

import json
import os
import re
import ast
import subprocess
from collections import deque
from pathlib import Path
from typing import Any


ROOT = Path(__file__).resolve().parents[1]
SOURCE_ROOTS = (ROOT / "lib", ROOT / "routes", ROOT / "frontend/src")
SOURCE_SUFFIXES = frozenset({".py", ".js", ".ts"})
EXCLUDED_DIRECTORIES = frozenset({"__pycache__", "node_modules"})
GENERATED = frozenset(
    {
        ROOT / "frontend/src/runtime/app-runtime.js",
        ROOT / "frontend/src/api/conversation-sync.generated.ts",
    }
)
FRONTEND_ARCHITECTURE_CONTRACT = (
    ROOT / "contracts/frontend_conversation_architecture_v1.json"
)
RETIRED_PATHS = (
    ROOT / "lib/push.py",
    ROOT / "lib/task_runtime.py",
    ROOT / "routes/turns_v2.py",
    ROOT / "routes/legacy_redirects.py",
    ROOT / "frontend/src/core/attempt-stream.ts",
    # Completed repository codemods do not remain as executable pseudo-tests.
    # Their dry-runs report zero rewrites; Git history retains the implementation.
    ROOT / "tests/_migrate_api_response.py",
    ROOT / "tests/_migrate_http_client.py",
    ROOT / "tests/_migrate_request_parser.py",
    # The one-shot charter migration was completed by dd629593; current
    # charter semantics live in the project-domain contract and tests.
    ROOT / "tests/_migrate_charter_kinds.py",
    # Canonical user-avatar art is static/icons/onigiri.svg. Version words in
    # shipped filenames created three unreferenced copies with no clear owner.
    ROOT / "static/icons/onigiri-new.png",
    ROOT / "static/icons/onigiri-new.svg",
    ROOT / "static/icons/onigiri-old.svg",
    # The README no longer references this ambiguous root-level screenshot
    # bucket; future documentation assets must live with a declared owner.
    ROOT / "propaganda",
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
        re.compile(
            r"\b(?:_sync_result_to_conversation|_sync_partial_to_conversation|"
            r"_committedMsg|committedMessage|_append_vu_message_to_conv|"
            r"_presync_parent_reply)\b"
        ),
        "messages-array mirror and committed-message transport are retired",
    ),
)

_ROUTE_LLM_DISPATCH_IMPORT_NAMES = frozenset({
    "astream",
    "async_dispatch_stream",
    "chat",
    "dispatch_chat",
    "dispatch_stream",
    "pick_key_for_model",
    "smart_chat",
    "stream_chat",
})
_ROUTE_LLM_READ_ONLY_IMPORT_NAMES = frozenset({
    "get_dispatcher",
    "reset_dispatcher",
})
# Provider-discovery entry points outside the discovery package: the owner's
# explicit request for one provider's whole authenticated /models listing.
_ROUTE_DISCOVERY_IMPORT_NAMES = {
    "lib.llm_dispatch.provider_catalog_sync": frozenset({"import_listed_models"}),
}

# ── Import-direction gates ────────────────────────────────────────────────
# The storage sidecar is a separate process: it may depend on schemas, backend
# adapters and dependency-light contract modules, never on the task-execution
# graph or the HTTP delivery layer.
_SIDECAR_ROOT = (ROOT / "lib" / "storage_authority_sql").resolve()
_SIDECAR_FORBIDDEN_IMPORTS = (
    "lib.tasks_pkg",
    "lib.agent_core",
    "lib.orchestration",
    "routes",
)

# Sidecar-shared contract modules: dependency-light logic that BOTH the
# task-execution graph and the sidecar process consume. Each lives in its
# current package for historical import compatibility, but is a cross-process
# contract — its own imports may only point at the standard library or other
# modules in this set, so the shared closure can never grow heavy.
_SIDECAR_SHARED_MODULES = frozenset({
    "lib.paper.report_metadata",
    "lib.event_envelope",
    "lib.conversation_sync.settled_rows",
    "lib.conversation_sync.event_vocabulary",
    "lib.storage_contracts.errors",
    "lib.storage_contracts.json",
    "lib.storage_contracts.waits",
    "lib.storage_contracts.event_policy",
    "lib.storage_contracts.model_context_revision",
    "lib.storage_contracts.tool_errors",
    "lib.storage_contracts.generated_task_event_delivery_contract",
    "lib.storage_contracts.generated_task_event_delivery_profile",
    "lib.turn_trace_contract",
    "lib.tool_results.tool_round_identity",
    "lib.agent_core.output_settlement",
    "lib.agent_core.storage_errors",
    "lib.agent_core.storage_json",
    "lib.tool_results.tool_result_query_generated",
    "lib.agent_core.generated_task_event_delivery_contract",
    "lib.agent_core.generated_task_event_delivery_profile",
    "lib.orchestration.contract_schema",
    "lib.orchestration.definition_contract_registry",
    "lib.orchestration.definition_write_field_registry",
    "lib.orchestration.message_compat",
    "lib.orchestration.run_status",
    "lib.orchestration.visible_identity",
    "lib.orchestration.wire_formats",
})
_SIDECAR_SHARED_PATHS = frozenset(
    (ROOT / (name.replace(".", "/") + ".py")).resolve()
    for name in _SIDECAR_SHARED_MODULES
)

# ── Storage/execution import boundary ──────────────────────────────────────
# The storage client is persistence; it may depend on schema and backend
# adapters, never on the task-execution graph. The SQL archive entry is
# included because real archive loading is the path that previously reached
# agent_core through a lazy `_turns_core` import.
_EXECUTION_LAYER_PREFIXES = (
    "lib.tasks_pkg",
    "lib.agent_core",
    "lib.agent_loop",
    "lib.task_replay",
    "lib.swarm",
    "lib.durable_worker",
    "lib.goal_runs",
    "lib.agent_verdict",
)
_STORAGE_IMPORT_ROOTS = ("lib.storage",)
# Offline TofuDB migration toolkit relocated from lib.storage_authority_sql.migration;
# never imported on the live lib.storage client path (only invoked as an offline
# subprocess or settlement helper during database switch).
_STORAGE_IMPORT_EXCLUDED_PREFIXES = ("lib.storage.tofudb_migration",)
_STORAGE_LOAD_ROOTS = (
    "lib.storage",
    "lib.storage_authority_sql.operations_pkg._archives",
    "lib.storage_authority_sql.operations_pkg._turns_core",
)
_STORAGE_LAZY_ENTRY = "lib.storage_authority_sql.operations_pkg._archives"

# Deliberate runtime seams, not load-time edges. Storage metrics and warmup
# use the shared instrumented executor; observability imports the agent worker
# executor only when one is constructed, and event delivery only in its
# interpreter-shutdown hook. Moving the generic executor is a separate
# execution-layer change, so these pairs are the approved exception registry.
_STORAGE_RUNTIME_APPROVED_EDGES = {
    ("lib.storage.warmup", "lib.observability"): (
        "shared instrumented thread-pool metrics; execution worker composition is runtime-only",
        frozenset(),
    ),
    ("lib.storage.client", "lib.observability"): (
        "lazy storage RPC metric recording; observability imports no execution at load",
        frozenset(),
    ),
    ("lib.storage.v2_client", "lib.observability"): (
        "lazy storage RPC metric recording; observability imports no execution at load",
        frozenset(),
    ),
    # Explicit child-invocation archive scopes are validated against the
    # record authority. `_records` imports shared task-result/swarm contract
    # projections at load; duplicating a narrower record read here would
    # create a second record-access path. The edge is lazy (only an explicit
    # archive_scope reaches it), so the exact targets are registered rather
    # than hidden; any new execution target still fails the gate.
    ("lib.storage_authority_sql.operations_pkg._archives",
     "lib.storage_authority_sql.operations_pkg._invocations"): (
        "child-invocation archive scope validation reuses the record authority",
        frozenset({
            "lib.swarm.message_contract",
            "lib.swarm.persistence_contract",
            "lib.task_replay.persistence_projection",
            "lib.task_replay.task_result_checkpoint_contract",
        }),
    ),
}

# Composition roots wire routes into the app; they are the ONE place a lib
# module may touch the delivery layer.
_COMPOSITION_ROOTS = frozenset({(ROOT / "lib" / "app" / "app_assembly.py").resolve()})

# Replacing a module object's class defeats static symbol navigation and
# hides import cost from local reading; explicit re-export facades are the
# supported pattern. The one legacy facade is frozen here.
_MODULE_CLASS_REPLACEMENT_ALLOWED = frozenset({
    (ROOT / "lib" / "llm_dispatch" / "api.py").resolve(),
})

# lib/__init__.py runs on EVERY lib.* import and historically accumulated
# import-time config reads (a second, implicit configuration system). It may
# only shrink; when it does, tighten these constants in the same change.
_LIB_INIT = ROOT / "lib" / "__init__.py"
_LIB_INIT_MAX_LINES = 339
_LIB_INIT_MAX_ENV_READS = 11

# Loose modules parked directly at lib/ root bypass the domain-package
# routing table and turn the root into a junk drawer. The count may only
# shrink — new modules belong in (or as) a routed domain package. (The one
# sanctioned exception class is the sidecar-shared contract set above:
# lib/event_envelope.py joined it 2026-09-18 when the event-format stamp was
# wired into the sidecar write authority.)
_LIB_TOPLEVEL_MAX_FILES = 110


def _under(path: Path, root: Path) -> bool:
    try:
        path.resolve().relative_to(root)
        return True
    except ValueError:
        return False


def _imported_modules(tree: ast.AST):
    """Yield (lineno, dotted module) for every import, including function-level."""
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                yield node.lineno, alias.name
        elif isinstance(node, ast.ImportFrom):
            yield node.lineno, str(node.module or "")


def _matches(module: str, prefix: str) -> bool:
    return module == prefix or module.startswith(prefix + ".")


def _is_execution_module(module: str) -> bool:
    return any(_matches(module, prefix) for prefix in _EXECUTION_LAYER_PREFIXES)


def _storage_import_graph(
    root: Path,
) -> tuple[set[str], dict[str, set[str]], dict[str, set[str]]]:
    """Return modules, load-time edges and all-import edges for the lib tree."""
    from scripts import code_structure_metrics as csm

    names: list[str] = []
    lib_root = root / "lib"
    for directory, dirnames, filenames in os.walk(lib_root):
        dirnames[:] = [
            name for name in dirnames
            if not name.startswith(".") and name not in EXCLUDED_DIRECTORIES
        ]
        base = Path(directory)
        names.extend(
            (base / name).relative_to(root).as_posix()
            for name in filenames if name.endswith(".py")
        )
    trees: dict[str, ast.Module] = {}
    for name in names:
        text = csm._read(root, name)
        if text is None:
            continue
        try:
            trees[name] = ast.parse(text, filename=name)
        except SyntaxError:
            continue
    modules = {csm.module_name(name) for name in trees}
    eager = csm._eager_graph(trees)
    all_imports = {module: set() for module in modules}
    for name, tree in trees.items():
        module = csm.module_name(name)
        for node in csm._all_imports(tree):
            for target in csm._resolve(
                node, module, name.endswith("__init__.py"), modules
            ):
                if target != module:
                    all_imports[module].add(target)
    return modules, eager, all_imports


def _reachable(graph: dict[str, set[str]], root: str) -> set[str]:
    seen: set[str] = set()
    stack = [root]
    while stack:
        node = stack.pop()
        if node in seen:
            continue
        seen.add(node)
        stack.extend(graph.get(node, ()))
    return seen


def _path_to(
    graph: dict[str, set[str]], root: str, target: str,
) -> list[str] | None:
    previous: dict[str, str | None] = {root: None}
    queue = deque([root])
    while queue:
        node = queue.popleft()
        if node == target:
            path: list[str] = []
            while node is not None:
                path.append(node)
                node = previous[node]
            return list(reversed(path))
        for child in sorted(graph.get(node, ())):
            if child not in previous:
                previous[child] = node
                queue.append(child)
    return None


def _approved_targets(
    approved_edges: dict[tuple[str, str], tuple[str, frozenset[str]]],
    module: str,
    dependency: str,
) -> frozenset[str]:
    approved = approved_edges.get((module, dependency))
    return approved[1] if approved else frozenset()


def _storage_execution_edge(
    *, module: str, dependency: str, eager: dict[str, set[str]],
    approved_edges: dict[tuple[str, str], tuple[str, frozenset[str]]],
) -> list[str]:
    """Return a violation when importing ``dependency`` reaches execution."""
    allowed = _approved_targets(approved_edges, module, dependency)
    if _is_execution_module(dependency):
        if dependency in allowed:
            return []
        return [
            f"storage module {module} imports execution module {dependency}; "
            "move shared types/constants to a neutral contract or inject the "
            "execution port"
        ]
    reached = _reachable(eager, dependency)
    executions = sorted(node for node in reached if _is_execution_module(node))
    unapproved = [node for node in executions if node not in allowed]
    if not unapproved:
        return []
    target = unapproved[0]
    path = _path_to(eager, dependency, target) or [dependency, target]
    return [
        f"storage module {module} reaches execution through "
        f"{' -> '.join(path)}; move the shared leaf to a neutral contract or "
        "register an approved runtime exception with a reason"
    ]


def storage_execution_boundary_violations(
    *,
    root: Path = ROOT,
    storage_roots: tuple[str, ...] = _STORAGE_IMPORT_ROOTS,
    load_roots: tuple[str, ...] = _STORAGE_LOAD_ROOTS,
    lazy_entry: str | None = _STORAGE_LAZY_ENTRY,
    approved_edges: dict[tuple[str, str], tuple[str, frozenset[str]]] | None = None,
) -> list[str]:
    """Fail when the storage layer imports or transitively loads execution.

    Load-time reachability is the primary proof: ``lib.storage`` and the SQL
    archive roots must not eagerly import the task/agent execution graph.
    Plain AST imports are also checked, including function-level ones, so a
    lazy import cannot bypass the gate. The archive entry additionally checks
    each imported module's load-time closure, which is how the old
    ``_archives -> _turns_core`` path reintroduced execution.
    """
    approved_edges = (
        approved_edges if approved_edges is not None
        else _STORAGE_RUNTIME_APPROVED_EDGES
    )
    modules, eager, all_imports = _storage_import_graph(root)
    violations: list[str] = []
    for module in sorted(modules):
        if not any(_matches(module, prefix) for prefix in storage_roots):
            continue
        if any(_matches(module, prefix) for prefix in _STORAGE_IMPORT_EXCLUDED_PREFIXES):
            continue
        for dependency in sorted(all_imports.get(module, ())):
            violations.extend(_storage_execution_edge(
                module=module,
                dependency=dependency,
                eager=eager,
                approved_edges=approved_edges,
            ))
    for load_root in load_roots:
        if load_root not in modules:
            continue
        reached = _reachable(eager, load_root)
        for execution in sorted(
            node for node in reached if _is_execution_module(node)
        ):
            if execution in _approved_targets(
                approved_edges, load_root, execution
            ):
                continue
            path = _path_to(eager, load_root, execution) or [load_root, execution]
            violations.append(
                f"{load_root} eagerly reaches execution through "
                f"{' -> '.join(path)}; move the shared leaf to a neutral "
                "contract or register an approved exception"
            )
    if lazy_entry and lazy_entry in modules:
        for dependency in sorted(all_imports.get(lazy_entry, ())):
            violations.extend(_storage_execution_edge(
                module=lazy_entry,
                dependency=dependency,
                eager=eager,
                approved_edges=approved_edges,
            ))
    return sorted(set(violations))


def import_direction_violations(
    paths: list[Path],
    *,
    lib_root: Path | None = None,
    routes_root: Path | None = None,
    sidecar_root: Path | None = None,
    composition_roots: frozenset[Path] | None = None,
    shared_modules: frozenset[str] | None = None,
    shared_paths: frozenset[Path] | None = None,
) -> list[str]:
    """Enforce the layer import direction lib ← routes, sidecar ↛ execution."""
    violations: list[str] = []
    lib_root = (lib_root or ROOT / "lib").resolve()
    routes_root = (routes_root or ROOT / "routes").resolve()
    sidecar_root = (sidecar_root or _SIDECAR_ROOT).resolve()
    composition_roots = composition_roots if composition_roots is not None \
        else _COMPOSITION_ROOTS
    shared_modules = shared_modules if shared_modules is not None \
        else _SIDECAR_SHARED_MODULES
    shared_paths = shared_paths if shared_paths is not None \
        else _SIDECAR_SHARED_PATHS
    for path in paths:
        if path.suffix != ".py":
            continue
        resolved = path.resolve()
        in_sidecar = _under(resolved, sidecar_root)
        in_lib = _under(resolved, lib_root)
        in_routes = _under(resolved, routes_root)
        if not (in_sidecar or in_lib or in_routes):
            continue
        try:
            tree = ast.parse(path.read_text(encoding="utf-8"),
                             filename=str(path))
        except (FileNotFoundError, SyntaxError, OSError):
            continue
        for lineno, module in _imported_modules(tree):
            if in_sidecar:
                offender = next(
                    (prefix for prefix in _SIDECAR_FORBIDDEN_IMPORTS
                     if _matches(module, prefix)
                     and module not in shared_modules),
                    None,
                )
                if offender:
                    violations.append(
                        f"{path.name}:{lineno}: the storage sidecar is a "
                        f"separate process and cannot import {offender} "
                        f"({module}); share pure logic through a "
                        "dependency-light contract module"
                    )
                continue
            if in_lib:
                if resolved in shared_paths:
                    if (
                        _matches(module, "lib") or _matches(module, "routes")
                    ) and module not in shared_modules:
                        violations.append(
                            f"{path.name}:{lineno}: sidecar-shared contract "
                            f"modules may only import the standard library "
                            f"or other shared modules ({module})"
                        )
                    continue
                if _matches(module, "routes") and resolved not in composition_roots:
                    violations.append(
                        f"{path.name}:{lineno}: backend libraries never "
                        f"import routes ({module}); invert the dependency "
                        "through a registration callback or port"
                    )
            elif in_routes and _matches(module, "lib.storage_authority_sql"):
                violations.append(
                    f"{path.name}:{lineno}: HTTP routes reach storage "
                    f"through the client layer, not sidecar internals "
                    f"({module})"
                )
    return violations


def module_facade_mutation_violations(
    paths: list[Path],
    *,
    allowed: frozenset[Path] | None = None,
) -> list[str]:
    """Forbid new ``sys.modules[...].__class__ = ...`` module replacements."""
    allowed = allowed if allowed is not None \
        else _MODULE_CLASS_REPLACEMENT_ALLOWED
    violations: list[str] = []
    for path in paths:
        if path.suffix != ".py" or path.resolve() in allowed:
            continue
        try:
            tree = ast.parse(path.read_text(encoding="utf-8"),
                             filename=str(path))
        except (FileNotFoundError, SyntaxError, OSError):
            continue
        for node in ast.walk(tree):
            if not isinstance(node, ast.Assign):
                continue
            for target in node.targets:
                if (
                    isinstance(target, ast.Attribute)
                    and target.attr == "__class__"
                    and isinstance(target.value, ast.Subscript)
                    and isinstance(target.value.value, ast.Attribute)
                    and target.value.value.attr == "modules"
                    and isinstance(target.value.value.value, ast.Name)
                    and target.value.value.value.id == "sys"
                ):
                    violations.append(
                        f"{path.name}:{node.lineno}: module-object class "
                        "replacement defeats static navigation; use an "
                        "explicit re-export facade"
                    )
    return violations


def lib_toplevel_ratchet_violations(*, maximum: int = _LIB_TOPLEVEL_MAX_FILES) -> list[str]:
    """Count live authored root modules, including unstaged work, exactly once."""
    try:
        out = subprocess.run(
            ["git", "ls-files", "--cached", "--others", "--exclude-standard",
             "-z", "--", ":(top,glob)lib/*.py"], cwd=ROOT,
            capture_output=True, text=True, check=True,
        )
    except (OSError, subprocess.CalledProcessError) as exc:
        detail = getattr(exc, 'stderr', '') or str(exc)
        if 'not a git repository' in detail.lower():
            # Isolated harness trees (unit tests, scratch exports) have no
            # git basis — the count check only means anything on a real
            # checkout, so it skips there instead of manufacturing a
            # violation out of the harness.
            return []
        return [f"cannot enumerate lib/ top-level modules: {exc}"]
    count = sum(
        1 for rel in set(out.stdout.split("\0"))
        if rel and rel.count("/") == 1 and (ROOT / rel).is_file()
    )
    if count > maximum:
        return [
            f"lib/ top-level modules grew {maximum} -> {count}; new modules "
            "belong in (or as) a routed domain package — see lib/AGENTS.md"
        ]
    if count < maximum:
        return [
            f"lib/ top-level modules SHRANK {maximum} -> {count} — tighten "
            "_LIB_TOPLEVEL_MAX_FILES in scripts/check_architecture.py in "
            "the same change"
        ]
    return []


# One owner answers "is this a registered project root?": lib/router/
# registered_projects.py (folder roots + coordination bindings). The recent-
# project list is navigation history; reading it, or the folder store, to
# admit a project created the 2026-11-17 attachment refusal. Each name below
# may appear only in its listed owners (definition, facade, HTTP adapter).
_PROJECT_REGISTRY_READERS = {
    "get_recent_projects": frozenset({
        "lib/project_mod/config.py",
        "lib/project_mod/__init__.py",
        "routes/api_v1/project.py",
        "healthcheck.py",
    }),
    "owner_folders": frozenset({
        "lib/conversations/folders.py",
        "lib/router/project_lifecycle.py",
        "lib/router/registered_projects.py",
        "routes/api_v1/folders.py",
    }),
}
_PROJECT_REGISTRY_PATTERN = re.compile(
    r"\b(" + "|".join(map(re.escape, _PROJECT_REGISTRY_READERS)) + r")\b"
)

# Module-level import cycles among lib/ and routes/ (strongly connected
# components of load-time imports; scripts/code_structure_metrics.py). These
# two are the measured 2026-11-17 baseline: the handler registry, which the
# executor imports for its decorator side effects, and the optimizer
# analyzer's monkeypatch-parity facade. No other cycle may form and these may
# not grow; when one shrinks or disappears, tighten it here in the same change.
_FROZEN_IMPORT_CYCLES = (
    frozenset({
        "lib.tasks_pkg.executor", "lib.tasks_pkg.handlers",
        "lib.tasks_pkg.handlers._adapter", "lib.tasks_pkg.handlers.browser",
        "lib.tasks_pkg.handlers.channels", "lib.tasks_pkg.handlers.code_exec",
        "lib.tasks_pkg.handlers.local_serve", "lib.tasks_pkg.handlers.mcp",
        "lib.tasks_pkg.handlers.memory", "lib.tasks_pkg.handlers.misc._agents",
        "lib.tasks_pkg.handlers.misc._brain", "lib.tasks_pkg.handlers.misc._human",
        "lib.tasks_pkg.handlers.motion_video", "lib.tasks_pkg.handlers.paper_build",
        "lib.tasks_pkg.handlers.paper_citations", "lib.tasks_pkg.handlers.paper_edits",
        "lib.tasks_pkg.handlers.paper_quality", "lib.tasks_pkg.handlers.poll",
        "lib.tasks_pkg.handlers.project", "lib.tasks_pkg.handlers.retained_agents",
        "lib.tasks_pkg.handlers.search._handlers", "lib.tasks_pkg.handlers.search._settings",
        "lib.tasks_pkg.handlers.skills", "lib.tasks_pkg.handlers.tool_effect_inspection",
        "lib.tasks_pkg.handlers.tool_gateway", "lib.tasks_pkg.handlers.tool_result_artifacts",
    }),
    frozenset({
        "lib.optimizer.analyzer", "lib.optimizer.analyzer._audit",
        "lib.optimizer.analyzer._cache", "lib.optimizer.analyzer._domains",
        "lib.optimizer.analyzer._issues", "lib.optimizer.analyzer._logs",
        "lib.optimizer.analyzer._metrics", "lib.optimizer.analyzer._model",
        "lib.optimizer.analyzer._signals",
    }),
)


def project_registry_owner_violations(paths: list[Path], *, root: Path | None = None) -> list[str]:
    """Reject reading recent projects or the folder store outside their owners."""
    root = root or ROOT
    violations: list[str] = []
    for path in paths:
        if path.suffix != ".py":
            continue
        relative = path.resolve().relative_to(root.resolve()).as_posix()
        try:
            source = path.read_text(encoding="utf-8")
        except OSError:
            continue
        for line_number, line in enumerate(source.splitlines(), start=1):
            for match in _PROJECT_REGISTRY_PATTERN.finditer(line):
                if relative not in _PROJECT_REGISTRY_READERS[match.group(1)]:
                    violations.append(
                        f"{relative}:{line_number}: {match.group(1)} is read only by its "
                        "owners; ask lib.router.registered_projects whether a path is a "
                        "registered project (recent projects are navigation history)"
                    )
    return violations


def import_cycle_violations(
    cycles: list[list[str]] | None = None,
    *,
    frozen: tuple[frozenset[str], ...] = _FROZEN_IMPORT_CYCLES,
) -> list[str]:
    """Every load-time import cycle must be one frozen baseline cycle, exactly."""
    if cycles is None:
        import sys
        if str(ROOT) not in sys.path:
            sys.path.insert(0, str(ROOT))
        from scripts.code_structure_metrics import import_cycles
        try:
            cycles = import_cycles(ROOT)
        except (OSError, subprocess.CalledProcessError) as exc:
            detail = getattr(exc, 'stderr', b'') or str(exc)
            if b'not a git repository' in (detail if isinstance(detail, bytes) else detail.encode()).lower():
                # Isolated harness trees have no module graph to compare (as lib_toplevel).
                return []
            return [f"cannot enumerate modules for the import-cycle check: {exc}"]
    violations: list[str] = []
    for cycle in cycles:
        members = frozenset(cycle)
        if members in frozen:
            continue
        known = next((base for base in frozen if members <= base), None)
        if known is None:
            violations.append(
                "new module-level import cycle: " + " -> ".join(sorted(members))
                + "; move the shared piece to a leaf module or import lazily at the use site"
            )
        else:
            violations.append(
                f"import cycle shrank to {sorted(members)}; tighten _FROZEN_IMPORT_CYCLES "
                "in scripts/check_architecture.py in the same change"
            )
    present = {frozenset(cycle) for cycle in cycles}
    for base in frozen:
        if not any(members & base for members in present):
            violations.append(
                f"frozen import cycle {sorted(base)[0]}... is gone; remove it from "
                "_FROZEN_IMPORT_CYCLES in scripts/check_architecture.py"
            )
    return violations


def lib_init_ratchet_violations(
    *,
    init_path: Path | None = None,
    max_lines: int = _LIB_INIT_MAX_LINES,
    max_env_reads: int = _LIB_INIT_MAX_ENV_READS,
) -> list[str]:
    """One-way ratchet on lib/__init__.py import-time side effects."""
    init_path = init_path or _LIB_INIT
    try:
        source = init_path.read_text(encoding="utf-8")
    except OSError as exc:
        return [f"cannot read lib/__init__.py: {exc}"]
    lines = len(source.splitlines())
    env_reads = len(re.findall(
        r"os\.environ|os\.getenv|\bgetenv\(", source))
    violations: list[str] = []
    if lines > max_lines or env_reads > max_env_reads:
        violations.append(
            f"lib/__init__.py side-effect debt grew "
            f"(lines {lines}/{max_lines}, env reads "
            f"{env_reads}/{max_env_reads}); configuration belongs in the "
            "declared config owners, not import time"
        )
    elif lines < max_lines or env_reads < max_env_reads:
        violations.append(
            f"lib/__init__.py side-effect debt SHRANK "
            f"(lines {lines}/{max_lines}, env reads "
            f"{env_reads}/{max_env_reads}) — tighten "
            "_LIB_INIT_MAX_LINES/_LIB_INIT_MAX_ENV_READS in "
            "scripts/check_architecture.py in the same change"
        )
    return violations



def route_llm_bypass_violations(
    paths: list[Path],
    *,
    routes_root: Path | None = None,
) -> list[str]:
    """Forbid provider execution in HTTP adapters.

    Routes may reset/read dispatcher state and call the provider-discovery
    service, including an owner's explicit listing import. Model execution,
    provider pins, and slot reservation belong to a task/application execution
    owner with the shared lifecycle contract.
    """
    violations: list[str] = []
    routes_root = (routes_root or (ROOT / "routes")).resolve()
    for path in paths:
        try:
            path.resolve().relative_to(routes_root)
        except ValueError:
            continue
        if path.suffix != ".py":
            continue
        try:
            source = path.read_text(encoding="utf-8")
            tree = ast.parse(source, filename=str(path))
        except (FileNotFoundError, SyntaxError):
            continue
        for node in ast.walk(tree):
            if isinstance(node, ast.ImportFrom):
                module = str(node.module or "")
                imported = {alias.name for alias in node.names}
                if module == "lib.llm_dispatch":
                    forbidden = imported - _ROUTE_LLM_READ_ONLY_IMPORT_NAMES
                    if forbidden:
                        violations.append(
                            f"{path.name}:{node.lineno}: HTTP routes "
                            "must call a task/application execution owner, not "
                            f"LLM dispatch directly: {sorted(forbidden)}"
                        )
                elif module.startswith("lib.llm_dispatch.") \
                        and not module.startswith("lib.llm_dispatch.discovery") \
                        and not imported <= _ROUTE_DISCOVERY_IMPORT_NAMES.get(module, frozenset()):
                    violations.append(
                        f"{path.name}:{node.lineno}: HTTP routes "
                        f"cannot import dispatcher internals: {module}"
                    )
                elif module == "lib.llm" and imported & _ROUTE_LLM_DISPATCH_IMPORT_NAMES:
                    violations.append(
                        f"{path.name}:{node.lineno}: HTTP routes "
                        "cannot invoke provider transport directly"
                    )
            elif isinstance(node, ast.Attribute) and node.attr in {
                "pick_and_reserve", "pick_key_for_model",
            }:
                violations.append(
                    f"{path.name}:{node.lineno}: HTTP routes "
                    f"cannot reserve provider slots directly: {node.attr}"
                )
    return violations


def _relative_contract_path(value: Any, *, field: str) -> Path:
    if not isinstance(value, str) or not value or value.startswith(("/", "\\")):
        raise ValueError(f"{field} must be a non-empty repository-relative path")
    parts = Path(value).parts
    if ".." in parts:
        raise ValueError(f"{field} must not escape the repository")
    return ROOT / value


def load_frontend_architecture_contract() -> dict[str, Any]:
    """Load and validate the conversation ownership/debt contract."""
    try:
        document = json.loads(
            FRONTEND_ARCHITECTURE_CONTRACT.read_text(encoding="utf-8")
        )
    except (OSError, json.JSONDecodeError) as exc:
        raise ValueError(f"cannot read frontend architecture contract: {exc}") from exc
    if not isinstance(document, dict) or document.get("contract") != (
        "tofu.frontend-conversation-architecture/v1"
    ):
        raise ValueError("unexpected frontend conversation architecture contract")

    owners = document.get("owners")
    if not isinstance(owners, dict) or not owners:
        raise ValueError("frontend architecture contract must declare owners")
    for owner, relative_path in owners.items():
        path = _relative_contract_path(relative_path, field=f"owners.{owner}")
        if not path.exists():
            raise ValueError(f"owners.{owner} does not exist: {relative_path}")

    layers = document.get("targetLayers")
    if not isinstance(layers, list) or not layers:
        raise ValueError("frontend architecture contract must declare targetLayers")
    layer_ids = {
        item.get("id") for item in layers if isinstance(item, dict)
    }
    if None in layer_ids or len(layer_ids) != len(layers):
        raise ValueError("targetLayers ids must be unique non-empty values")
    for item in layers:
        if not isinstance(item, dict):
            raise ValueError("targetLayers entries must be objects")
        _relative_contract_path(item.get("root"), field=f"targetLayers.{item.get('id')}")
        dependencies = item.get("mayDependOn")
        if not isinstance(dependencies, list) or any(
            value not in layer_ids or value == item.get("id")
            for value in dependencies
        ):
            raise ValueError(f"invalid dependencies for layer {item.get('id')}")

    debts = document.get("legacyDebt")
    if not isinstance(debts, list) or not debts:
        raise ValueError("frontend architecture contract must declare legacyDebt")
    debt_ids: set[str] = set()
    for debt in debts:
        if not isinstance(debt, dict):
            raise ValueError("legacyDebt entries must be objects")
        debt_id = debt.get("id")
        if not isinstance(debt_id, str) or not debt_id or debt_id in debt_ids:
            raise ValueError("legacyDebt ids must be unique non-empty strings")
        debt_ids.add(debt_id)
        if debt.get("metric") not in {"file_count", "byte_count", "regex_count"}:
            raise ValueError(f"legacyDebt.{debt_id} has an unsupported metric")
        roots = debt.get("roots")
        if not isinstance(roots, list) or not roots:
            raise ValueError(f"legacyDebt.{debt_id} must declare roots")
        for index, root in enumerate(roots):
            _relative_contract_path(root, field=f"legacyDebt.{debt_id}.roots[{index}]")
        suffixes = debt.get("suffixes")
        if not isinstance(suffixes, list) or not suffixes or any(
            not isinstance(value, str) or not value.startswith(".")
            for value in suffixes
        ):
            raise ValueError(f"legacyDebt.{debt_id} must declare suffixes")
        maximum = debt.get("maximum")
        target = debt.get("target")
        if (
            isinstance(maximum, bool) or not isinstance(maximum, int)
            or isinstance(target, bool) or not isinstance(target, int)
            or target < 0 or maximum < target
        ):
            raise ValueError(f"legacyDebt.{debt_id} has invalid limits")
        if debt.get("metric") == "regex_count":
            try:
                re.compile(str(debt.get("pattern") or ""))
            except re.error as exc:
                raise ValueError(
                    f"legacyDebt.{debt_id} has an invalid pattern: {exc}"
                ) from exc
    return document


def _debt_source_paths(debt: dict[str, Any]) -> list[Path]:
    suffixes = frozenset(debt["suffixes"])
    paths: list[Path] = []
    for relative_root in debt["roots"]:
        root = ROOT / relative_root
        if root.is_file() and root.suffix in suffixes:
            paths.append(root)
            continue
        if root.is_dir():
            paths.extend(
                path for path in root.rglob("*")
                if path.is_file() and path.suffix in suffixes
                and not any(part in EXCLUDED_DIRECTORIES for part in path.parts)
                and path not in GENERATED
            )
    return sorted(set(paths))


def measure_frontend_legacy_debt(debt: dict[str, Any]) -> tuple[int, list[tuple[Path, int]]]:
    """Return an aggregate plus per-file evidence for one debt metric."""
    paths = [path for path in _debt_source_paths(debt) if path.is_file()]
    metric = debt["metric"]
    if metric == "file_count":
        return len(paths), [(path, 1) for path in paths]
    if metric == "byte_count":
        rows = []
        for path in paths:
            try:
                rows.append((path, path.stat().st_size))
            except FileNotFoundError:
                # Concurrent generators use atomic/temp-file lifecycles. A
                # path removed after enumeration is no longer architecture.
                continue
        return sum(value for _, value in rows), rows
    pattern = re.compile(debt["pattern"])
    rows = []
    for path in paths:
        try:
            source = path.read_text(encoding="utf-8")
        except FileNotFoundError:
            continue
        count = len(pattern.findall(source))
        if count:
            rows.append((path, count))
    return sum(value for _, value in rows), rows


def frontend_legacy_debt_violations() -> tuple[list[str], list[str]]:
    """Measure every shrinking legacy metric and return output plus failures."""
    document = load_frontend_architecture_contract()
    output: list[str] = []
    violations: list[str] = []
    for debt in document["legacyDebt"]:
        measured, rows = measure_frontend_legacy_debt(debt)
        maximum = debt["maximum"]
        target = debt["target"]
        output.append(
            f"frontend-debt {debt['id']}: {measured} "
            f"(maximum {maximum}, target {target})"
        )
        if measured <= maximum:
            continue
        largest = sorted(rows, key=lambda item: (-item[1], str(item[0])))[:5]
        evidence = ", ".join(
            f"{path.relative_to(ROOT)}={value}" for path, value in largest
        )
        violations.append(
            f"frontend legacy debt {debt['id']} grew from {maximum} to {measured}; "
            f"{debt['remedy']} Largest owners: {evidence}"
        )
    return output, violations


def authored_sources() -> list[Path]:
    paths: list[Path] = [
        path
        for path in ROOT.iterdir()
        if path.is_file() and path.suffix in SOURCE_SUFFIXES
    ]
    for source_root in SOURCE_ROOTS:
        for directory, names, files in os.walk(source_root):
            names[:] = [
                name for name in names
                if not name.startswith(".") and name not in EXCLUDED_DIRECTORIES
            ]
            base = Path(directory)
            paths.extend(
                path
                for name in files
                if (path := base / name).suffix in SOURCE_SUFFIXES
                and path not in GENERATED
            )
    return sorted(paths)


def main() -> int:
    violations: list[str] = []
    debt_output: list[str] = []
    try:
        debt_output, debt_violations = frontend_legacy_debt_violations()
        violations.extend(debt_violations)
    except ValueError as exc:
        violations.append(str(exc))
    for path in RETIRED_PATHS:
        if path.exists():
            violations.append(f"{path.relative_to(ROOT)}: retired path exists")

    sources = authored_sources()
    violations.extend(route_llm_bypass_violations(sources))
    violations.extend(import_direction_violations(sources))
    violations.extend(storage_execution_boundary_violations())
    violations.extend(module_facade_mutation_violations(sources))
    violations.extend(lib_init_ratchet_violations())
    violations.extend(lib_toplevel_ratchet_violations())
    violations.extend(project_registry_owner_violations(
        sources + sorted(ROOT.glob("bundles/*/tofu_*/**/*.py"))))
    violations.extend(import_cycle_violations())
    checked_sources = 0
    for path in sources:
        try:
            source = path.read_text(encoding="utf-8")
        except FileNotFoundError:
            # A concurrently removed temp/generated file is absent from the
            # current architecture. Do not turn a safe unlink into a crash.
            continue
        except OSError as exc:
            violations.append(
                f"{path.relative_to(ROOT)}: cannot read authored source: {exc}"
            )
            continue
        checked_sources += 1
        for line_number, line in enumerate(
            source.splitlines(), start=1
        ):
            for pattern, reason in FORBIDDEN_TEXT:
                match = pattern.search(line)
                if match:
                    violations.append(
                        f"{path.relative_to(ROOT)}:{line_number}: "
                        f"{reason}: {match.group(0)!r}"
                    )
                    break
            if len(violations) >= 100:
                break
        if len(violations) >= 100:
            break

    if violations:
        print("architecture-check: FAILED")
        if debt_output:
            print("\n".join(debt_output))
        print("\n".join(f"- {item}" for item in violations))
        return 1
    print("\n".join(debt_output))
    print(f"architecture-check: OK ({checked_sources} authored files)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
