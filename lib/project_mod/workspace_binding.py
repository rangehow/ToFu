"""Conversation-to-lane workspace binding records.

A lane is a Git worktree of the canonical repository. The lane CLI records
which lane a conversation is working in under the repository's common Git
directory; the task layer restores that record at task start and whenever the
record changes, so project tools resolve relative paths in the lane instead of
the shared checkout.

Entry points
    ``Binding``, ``record_path``, ``read_binding``, ``write_binding``,
    ``binding_for_root``, ``clear_binding``, ``clear_path_bindings``.

Dependencies: standard library. Lane identity/validation stays with
``lib.project_mod.lanes``; this module only owns the durable record.

Contract: docs/modules/project_integration.md, "Lane workspace binding".
"""
from __future__ import annotations

import dataclasses
import hashlib
import json
import os
import tempfile
import time
from pathlib import Path

SCHEMA_VERSION = 1
RECORD_DIR = 'tofu-workspaces'
_RECORD_SUFFIX = '.json'


@dataclasses.dataclass(frozen=True)
class Binding:
    """One conversation's bound lane of one canonical repository."""

    conversation: str
    canonical: Path
    root: Path
    branch: str
    user_id: int = 0


def common_dir(canonical) -> Path | None:
    """The repository's common Git directory for CANONICAL, without running Git."""
    checkpoint = Path(canonical).expanduser()
    marker = checkpoint / '.git'
    try:
        if marker.is_dir():
            return marker.resolve()
        if not marker.is_file():
            return None
        text = marker.read_text(encoding='utf-8').strip()
    except OSError:
        return None
    if not text.startswith('gitdir:'):
        return None
    git_dir = Path(text[len('gitdir:'):].strip()).expanduser()
    if not git_dir.is_absolute():
        git_dir = (checkpoint / git_dir).resolve()
    try:
        common = (git_dir / 'commondir').read_text(encoding='utf-8').strip()
    except OSError:
        return git_dir
    return (git_dir / common).resolve() if not Path(common).is_absolute() else Path(common)


def record_path(canonical, conversation: str) -> Path | None:
    """The binding record path for CONVERSATION in CANONICAL's repository."""
    common = common_dir(canonical)
    if common is None or not str(conversation or '').strip():
        return None
    digest = hashlib.sha256(str(conversation).encode('utf-8')).hexdigest()[:16]
    return common / RECORD_DIR / f'{digest}{_RECORD_SUFFIX}'


def read_binding(canonical, conversation: str) -> Binding | None:
    """Read and shape-check CONVERSATION's binding; None when absent or malformed."""
    path = record_path(canonical, conversation)
    if path is None:
        return None
    try:
        payload = json.loads(path.read_text(encoding='utf-8'))
    except (OSError, ValueError):
        return None
    if not isinstance(payload, dict) or payload.get('version') != SCHEMA_VERSION:
        return None
    if str(payload.get('conversation') or '') != str(conversation):
        return None
    try:
        canonical_path = Path(str(payload['canonical'])).expanduser().resolve()
        root = Path(str(payload['root'])).expanduser().resolve()
    except (KeyError, OSError, RuntimeError):
        return None
    if canonical_path != Path(canonical).expanduser().resolve():
        return None
    if not root.is_dir():
        return None
    user_id = payload.get('userId')
    return Binding(str(conversation), canonical_path, root,
                   str(payload.get('branch') or ''),
                   user_id if isinstance(user_id, int) and user_id > 0 else 0)


def write_binding(canonical, conversation: str, root, branch: str, *,
                  user_id: int = 0) -> Path:
    """Atomically record CONVERSATION's lane ROOT under CANONICAL's Git directory."""
    path = record_path(canonical, conversation)
    if path is None:
        raise ValueError('workspace binding needs a canonical Git checkout and conversation')
    canonical_path = Path(canonical).expanduser().resolve()
    root_path = Path(root).expanduser().resolve()
    if not root_path.is_dir():
        raise ValueError(f'workspace binding root is not a directory: {root_path}')
    payload = {
        'version': SCHEMA_VERSION,
        'conversation': str(conversation),
        'canonical': str(canonical_path),
        'root': str(root_path),
        'branch': str(branch or ''),
        'userId': int(user_id) if int(user_id or 0) > 0 else 0,
        'updatedAt': int(time.time()),
    }
    path.parent.mkdir(parents=True, exist_ok=True)
    descriptor, temporary = tempfile.mkstemp(dir=path.parent, prefix='.tmp-')
    try:
        with os.fdopen(descriptor, 'w', encoding='utf-8') as handle:
            json.dump(payload, handle, ensure_ascii=False, sort_keys=True)
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(temporary, 0o600)
        os.replace(temporary, path)
    finally:
        try:
            os.unlink(temporary)
        except OSError:
            pass
    return path


def clear_binding(canonical, conversation: str) -> bool:
    """Remove CONVERSATION's binding; True when a record was removed."""
    path = record_path(canonical, conversation)
    if path is None:
        return False
    try:
        path.unlink()
        return True
    except FileNotFoundError:
        return False
    except OSError:
        return False


def binding_for_root(canonical, root) -> Binding | None:
    """The conversation bound to ROOT, when one record names it."""
    common = common_dir(canonical)
    if common is None:
        return None
    target = Path(root).expanduser().resolve()
    for path in (common / RECORD_DIR).glob(f'*{_RECORD_SUFFIX}'):
        try:
            payload = json.loads(path.read_text(encoding='utf-8'))
            recorded = Path(str(payload.get('root') or '')).expanduser().resolve()
        except (OSError, ValueError, RuntimeError):
            continue
        if recorded != target:
            continue
        conversation = str(payload.get('conversation') or '')
        if conversation:
            return read_binding(canonical, conversation)
    return None


def bound_roots(canonical, *, excluding: str = '') -> set[Path]:
    """Lane roots bound to a conversation; EXCLUDING may release its own lane."""
    common = common_dir(canonical)
    if common is None:
        return set()
    roots: set[Path] = set()
    for path in (common / RECORD_DIR).glob(f'*{_RECORD_SUFFIX}'):
        try:
            payload = json.loads(path.read_text(encoding='utf-8'))
            if excluding and str(payload.get('conversation') or '') == str(excluding):
                continue
            root = Path(str(payload.get('root') or '')).expanduser().resolve()
        except (OSError, ValueError, RuntimeError):
            continue
        if root.is_dir():
            roots.add(root)
    return roots


def clear_path_bindings(canonical, root) -> int:
    """Remove every record pointing at ROOT, so a reused lane path starts clean."""
    common = common_dir(canonical)
    if common is None:
        return 0
    target = Path(root).expanduser().resolve()
    removed = 0
    for path in (common / RECORD_DIR).glob(f'*{_RECORD_SUFFIX}'):
        try:
            payload = json.loads(path.read_text(encoding='utf-8'))
            recorded = Path(str(payload.get('root') or '')).expanduser().resolve()
        except (OSError, ValueError, RuntimeError):
            continue
        if recorded != target:
            continue
        try:
            path.unlink()
            removed += 1
        except OSError:
            continue
    return removed
