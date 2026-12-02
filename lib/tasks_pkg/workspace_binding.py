"""Bind one task's project tools to its conversation's lane.

The lane CLI records a conversation's lane in the repository's common Git
directory (``lib.project_mod.workspace_binding``). This owner restores that
record onto the live task: ``config['projectPath']``, the task-owned root
policy and the canonical root's read-only fence all move together, so a
relative path, default search root and ``run_command`` start directory resolve
in the lane without the model repeating the checkout path.

Entry points
    ``restore_task_binding``, ``active_project_path``, ``release_task_binding``.

Dependencies: ``lib.project_mod.config`` (root policy),
``lib.project_mod.lanes`` (lane identity), ``lib.project_mod.workspace_binding``
(record I/O), ``lib.tasks_pkg.workspace_delivery`` (execution root key; lazy).

Contract: docs/modules/project_integration.md, "Lane workspace binding".
"""
from __future__ import annotations

import os
from pathlib import Path

from lib.log import get_logger
from lib.project_mod.config import build_root_policy, register_root_policy
from lib.project_mod.workspace_binding import (
    clear_binding,
    read_binding,
    record_path,
)

logger = get_logger(__name__)

_SIGNATURE_KEY = '_workspaceBindingSignature'
_LOADED_KEY = '_workspaceBindingLoaded'
_BINDING_KEY = '_workspaceBinding'


def _resolved(value) -> str:
    try:
        return os.path.realpath(os.path.abspath(os.path.expanduser(str(value))))
    except (OSError, ValueError, TypeError):
        return str(value or '')


def _canonical_for(task: dict, cfg: dict) -> Path | None:
    """The canonical root even when a resumed config kept only the lane path."""
    current = task.get(_BINDING_KEY) or {}
    value = ((cfg or {}).get('canonicalProjectPath')
             or current.get('canonical')
             or (cfg or {}).get('projectPath'))
    if not value:
        return None
    path = Path(str(value)).expanduser()
    try:
        path = path.resolve()
    except (OSError, RuntimeError):
        return None
    return path if path.is_dir() else None


def _signature(path: Path | None):
    if path is None:
        return None
    try:
        stat = path.stat()
    except OSError:
        return None
    return stat.st_mtime_ns, stat.st_size


def _dedupe(paths, *, excluded=()) -> list[str]:
    from lib.tasks_pkg import _core_rust_bridge as _bridge
    pairs = [[v, _resolved(v)] for v in (paths or ()) if isinstance(v, str) and v]
    if not pairs:
        return []
    return list(_bridge.call(
        'delivery_and_events.dedupe_resolved_pairs',
        {'pairs': pairs, 'excluded_resolved': sorted(excluded)},
    ))


def _apply(task: dict, cfg: dict, *, canonical: Path, root: Path,
           branch: str) -> dict:
    from lib.tasks_pkg.workspace_delivery import execution_root_key

    root_text, canonical_text = str(root), str(canonical)
    previous = task.get(_BINDING_KEY) or {}
    leaving = {_resolved(previous['root'])} if previous.get('root') else set()
    excluded = {_resolved(root), _resolved(canonical)} | leaving
    extras = _dedupe([
        canonical_text,
        *[value for value in (cfg.get('projectPaths') or [])
          if _resolved(value) not in excluded],
    ])
    readonly = _dedupe([
        canonical_text,
        *[value for value in (cfg.get('readOnlyPaths') or [])
          if _resolved(value) not in {_resolved(canonical)} | leaving],
    ])
    policy = build_root_policy(root_text, extras, readonly)
    cfg['projectPath'] = root_text
    cfg['projectPaths'] = extras
    cfg['readOnlyPaths'] = readonly
    cfg['canonicalProjectPath'] = canonical_text
    task['config'] = cfg
    task['_workspaceRootPolicy'] = policy
    register_root_policy(execution_root_key(task), policy)
    task[_BINDING_KEY] = {
        'canonical': canonical_text,
        'root': root_text,
        'branch': str(branch or ''),
    }
    return cfg


def _apply_canonical(task: dict, cfg: dict) -> dict:
    from lib.tasks_pkg.workspace_delivery import execution_root_key

    current = task.get(_BINDING_KEY) or {}
    canonical = _canonical_for(task, cfg)
    if not canonical or not canonical.is_dir():
        task.pop(_BINDING_KEY, None)
        return cfg
    root = _resolved(current.get('root')) if current.get('root') else ''
    canonical_text = str(canonical)
    extras = _dedupe([
        value for value in (cfg.get('projectPaths') or [])
        if _resolved(value) not in {root, _resolved(canonical)}
    ])
    readonly = _dedupe([
        value for value in (cfg.get('readOnlyPaths') or [])
        if _resolved(value) != _resolved(canonical)
    ])
    policy = build_root_policy(canonical_text, extras, readonly)
    cfg['projectPath'] = canonical_text
    cfg['projectPaths'] = extras
    cfg['readOnlyPaths'] = readonly
    cfg['canonicalProjectPath'] = canonical_text
    task['config'] = cfg
    task['_workspaceRootPolicy'] = policy
    register_root_policy(execution_root_key(task), policy)
    task.pop(_BINDING_KEY, None)
    return cfg


def _needs_canonical(task: dict, cfg: dict) -> bool:
    """Whether TASK's current root is a lane binding or a vanished path."""
    current = str(cfg.get('projectPath') or '')
    return (bool(task.get(_BINDING_KEY)) or not current
            or not Path(current).expanduser().is_dir())


def restore_task_binding(task: dict, cfg: dict | None = None, *,
                         force: bool = False) -> dict:
    """Apply the conversation's recorded lane to TASK; cheap when unchanged.

    A conversation with no record is left untouched. A record that no longer
    names a lane of the same repository is removed and the task returns to the
    canonical checkout. A platform Worker already executing in its own task
    checkout is never rebound.
    """
    cfg = cfg if cfg is not None else task.setdefault('config', {})
    conversation = str(task.get('convId') or task.get('conversation') or '')
    canonical = _canonical_for(task, cfg)
    if not conversation or canonical is None:
        return cfg
    path = record_path(canonical, conversation)
    signature = _signature(path)
    if (not force and task.get(_LOADED_KEY)
            and task.get(_SIGNATURE_KEY) == signature):
        return cfg
    task[_LOADED_KEY] = True
    task[_SIGNATURE_KEY] = signature
    binding = read_binding(canonical, conversation)
    if binding is None:
        # A malformed record, or one whose lane root disappeared, must not
        # linger: a later lane may reuse the same path and inherit it.
        if path is not None and path.exists():
            clear_binding(canonical, conversation)
            task[_SIGNATURE_KEY] = _signature(path)
        if _needs_canonical(task, cfg):
            return _apply_canonical(task, cfg)
        return cfg
    current = _resolved(cfg.get('projectPath'))
    rebindable = {_resolved(canonical), _resolved(binding.root)}
    previous = task.get(_BINDING_KEY) or {}
    if (previous.get('root') and previous.get('canonical')
            and _resolved(previous['canonical']) == _resolved(canonical)):
        # A lane command may bind this same conversation to a new lane; the
        # task's current root is then the lane it is moving away from.
        rebindable.add(_resolved(previous['root']))
    if current not in rebindable:
        # This task is executing in another checkout (for example a platform
        # Worker's task checkout); a conversation record never rebinds it.
        return cfg
    from lib.project_mod import lanes
    try:
        repository = lanes.repository(canonical)
    except (lanes.LaneError, OSError):
        return cfg
    if (binding.root == canonical
            or not lanes.is_lane(repository, binding.root)
            or _resolved(binding.canonical) != _resolved(canonical)):
        logger.info('[WorkspaceBinding] retiring stale lane record for %s', canonical)
        clear_binding(canonical, conversation)
        task[_SIGNATURE_KEY] = _signature(path)
        if _needs_canonical(task, cfg):
            return _apply_canonical(task, cfg)
        return cfg
    return _apply(task, cfg, canonical=canonical, root=binding.root,
                  branch=binding.branch)


def active_project_path(task: dict, fallback: str = '') -> str:
    """The task's current execution root, preferring its task-owned policy."""
    policy = task.get('_workspaceRootPolicy') or {}
    primary = policy.get('primaryPath')
    if isinstance(primary, str) and primary:
        return primary
    return fallback or ''


def release_task_binding(task: dict) -> dict:
    """Clear the conversation's record and return TASK to its canonical roots."""
    cfg = task.setdefault('config', {})
    conversation = str(task.get('convId') or task.get('conversation') or '')
    canonical = _canonical_for(task, cfg)
    if canonical is not None and conversation:
        clear_binding(canonical, conversation)
        task[_SIGNATURE_KEY] = _signature(record_path(canonical, conversation))
    return _apply_canonical(task, cfg)
