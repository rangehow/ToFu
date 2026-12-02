"""Project Co-Pilot configuration, constants and shared state."""

import os
import threading

from contextlib import contextmanager
import contextvars
from types import MappingProxyType

# A task owns its policy; the LRU is only a projection. Each call freezes the
# policy so detached/background eviction can never broaden authorization.
_execution_root_view = contextvars.ContextVar('project_execution_root_view', default=None)


def _freeze_root_policy(key, policy):
    with _lock:
        roots = MappingProxyType({name: MappingProxyType(dict(state))
                                 for name, state in policy['roots'].items()})
        return (key, policy['primaryPath'], roots, policy)


def _scoped_root_policy(key):
    view = _execution_root_view.get()
    return view if view is not None and view[0] == key else None


@contextmanager
def execution_root_scope(key, policy):
    """Per-call authorization snapshot, independent of live-task/LRU pinning."""
    token = _execution_root_view.set(_freeze_root_policy(key, policy))
    try:
        yield
    finally:
        _execution_root_view.reset(token)


def build_root_policy(primary, extras=None, readonly_paths=None):
    """Build collision-safe labels with the same exact-root access contract."""
    from lib.project_mod import _rust_bridge
    res = _rust_bridge.call('cfg_build_root_policy', {
        'primary': str(primary),
        'extras': [str(p) for p in (extras or [])],
        'readonly_paths': [str(p) for p in (readonly_paths or []) if p],
        'cwd': os.getcwd(),
        'home': os.environ.get('HOME'),
    })
    roots = {name: _make_root_state(path, access) for name, path, access in res['entries']}
    return {'primaryPath': res['primaryPath'], 'roots': roots}


def register_root_policy(key, policy):
    """Project task-owned policy into the bounded cache, preserving labels.

    Every tool admission re-registers its task's policy, so this holds the
    process-wide ``_lock`` for dictionary updates only.
    """
    roots = policy['roots']
    with _lock:
        _conv_roots[key] = roots
        _conv_roots.move_to_end(key)
        _conv_primary[key] = policy['primaryPath']
        _evict_conv_roots_over_cap()


from lib.log import get_logger

logger = get_logger(__name__)

# ═══════════════════════════════════════════════════════
#  Constants
# ═══════════════════════════════════════════════════════

IGNORE_DIRS = {
    '.git', '.tofu', 'node_modules', '__pycache__', '.venv', 'venv', 'env',
    '.idea', '.vscode', '.next', 'dist', 'build', '.cache',
    '.tox', '.mypy_cache', '.pytest_cache', 'target', 'vendor',
    '.bundle', 'coverage', '.nyc_output', '.eggs', '.sass-cache',
    'bower_components', '.parcel-cache', '.turbo', '.vercel',
    '.output', '.nuxt', '.svelte-kit', '.angular', 'obj', 'bin',
    '.project_indexes',
    # Bulk runtime/output dirs that explode rg's scan time on FUSE/NFS.
    #   Mirrors the project's .gitignore but also applies in non-git roots
    #   (rg only auto-respects .gitignore inside a .git repo, and we're
    #   often run from exported/copied trees with no .git).  Keeping these
    #   here ensures the same exclusion via rg's `-g '!dir/'` AND grep's
    #   `--exclude-dir` paths in _build_rg_cmd / _build_grep_cmd.
    'logs', 'data', '.project_sessions', 'swebench_workdir',
    'abtest_workdir', '.eval-runs', 'eval-runs', 'evaluation_results',
    'sb-cli-reports', 'jobs', 'trials', 'overleaf_cache', '.ruff_cache',
    'uploads', '.migrate_backup',
}

BINARY_EXTENSIONS = {
    '.pyc', '.pyo', '.class', '.o', '.so', '.dll', '.exe', '.bin',
    '.dat', '.db', '.sqlite', '.sqlite3',
    '.jpg', '.jpeg', '.png', '.gif', '.bmp', '.ico', '.webp', '.svg',
    '.mp3', '.mp4', '.avi', '.mov', '.wav', '.flac', '.ogg',
    '.zip', '.tar', '.gz', '.bz2', '.7z', '.rar', '.xz',
    '.woff', '.woff2', '.ttf', '.eot', '.otf',
    '.pdf', '.doc', '.docx', '.xls', '.xlsx', '.ppt', '.pptx',
    '.min.js', '.min.css', '.map',
}

IGNORE_FILES = {
    '.DS_Store', 'Thumbs.db', 'desktop.ini',
    'package-lock.json', 'yarn.lock', 'pnpm-lock.yaml',
    'poetry.lock', 'Cargo.lock', 'composer.lock', 'Gemfile.lock',
}

MAX_FILE_SIZE    = 512 * 1024
MAX_SCAN_FILES   = 5000
MAX_TREE_ENTRIES = 500
MAX_GREP_RESULTS = 50
LINE_COUNT_LIMIT = 50_000        # skip line counting for files above this
# Per-project undo/redo history store. Resolved through the single runtime-base
# authority so a relocated / frozen / read-only install writes it next to the DB
# instead of under a read-only <repo>/lib. Byte-identical to the legacy
# <repo>/lib/.project_sessions for an in-tree install (see project_sessions_root).
try:
    from lib.runtime.runtime_paths import project_sessions_root as _sessions_root
    SESSIONS_DIR = _sessions_root()
except Exception as _rp_e:  # pragma: no cover — defensive (keeps import robust)
    logger.debug('[Config] project_sessions_root() unavailable, using in-tree: %s', _rp_e)
    SESSIONS_DIR = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
                                '.project_sessions')

MAX_COMMAND_TIMEOUT = None      # no timeout limit for run_command
MAX_COMMAND_OUTPUT  = 100_000   # max chars of command output to return
SHELL_PREFIX = os.environ.get('SHELL_PREFIX', '')  # e.g. 'source ~/.bashrc &&'

# Raw dangerous-command patterns, Unix and Windows: the fail-closed fallback
# of ``command_analysis.dangerous_command_rule`` for text whose shell
# structure is unknown (the parser cannot delimit it, or a wrapper's options
# are not understood). Parsed commands are judged by their program words and
# operands instead, so a word inside data never matches. A new rule there
# needs its pattern here; keep each pattern anchored on a literal word so the
# scan stays linear on long text.
#
# NOTE: there is deliberately NO ``rm -rf /`` pattern here. Delete commands
# are guarded by the argument-PARSING ``_is_catastrophic_delete`` (depth
# rule: ``/`` / ``/mnt`` / any <2-component target refused, scoped deep
# paths allowed — plus workspace containment for restricted principals),
# which runs in every enforcement point (run_command, desktop agent,
# safety pre-hook). This list used to carry the blunt regex
# ``\brm\s+-rf\s+/``, which fired on EVERY absolute-path delete: it
# hard-blocked legitimate scoped cleanup such as ``rm -rf /tmp/wt_fill``
# (a temp git-worktree path an agent is expected to manage) with the
# generic "matches dangerous pattern" error BEFORE the parser could allow
# it — while catching nothing the parser doesn't catch better (flag-order
# smuggles like ``rm /mnt -r -f``, ``sudo rm -rf /``). Do not re-add a
# substring/regex delete rule here; extend the parser instead.
DANGEROUS_PATTERNS = [
    # ── Unix ──
    r'\bmkfs\b',               # format disk
    r'\bdd\s+.*of=/',          # dd overwrite
    r'>\s*/dev/sd',            # overwrite block device
    r':\(\)\s*\{\s*:\s*\|\s*:\s*&\s*\}\s*;\s*:',  # fork bomb
    r'\bshutdown\b',
    r'\breboot\b',
    r'\binit\s+0\b',
    r'\bchmod\s+-[a-zA-Z]*R[a-zA-Z]*\s+(?:\S+\s+)?/[*.]?(?:\s|$)',  # chmod -R … /
    # ── Windows ──
    r'\bformat\s+[a-zA-Z]:',  # format C:
    r'\brd\s+/s\s+/q\b',      # rd /s /q (recursive delete)
    r'\bdel\s+/s\s+/q\b',     # del /s /q (recursive delete)
    r'\bdiskpart\b',           # disk partitioning
]

CODE_EXTENSIONS = {
    '.py', '.js', '.ts', '.java', '.go', '.rs', '.c', '.cpp',
    '.h', '.rb', '.php', '.swift', '.kt', '.scala', '.vue',
    '.jsx', '.tsx', '.html', '.css', '.json', '.yaml', '.toml',
    '.md', '.txt', '.sh', '.dockerfile',
}

# Data / bulk files — not binary but not worth reading in full
DATA_EXTENSIONS = {
    '.jsonl', '.ndjson', '.csv', '.tsv', '.parquet',
    '.log', '.logs', '.out', '.err',
    '.sql', '.dump',
    '.xml', '.xsd', '.dtd',
    '.arff', '.sav', '.rec', '.ftr', '.feather',
}
# Max chars returned to LLM for data files in tool_read_file


# ═══════════════════════════════════════════════════════
#  State
# ═══════════════════════════════════════════════════════

_lock = threading.RLock()
if hasattr(os, 'register_at_fork'):
    # Python's RLock fork hook resets ownership in place, preserving the aliases
    # imported by other modules. Never acquire it before fork: its owner may be
    # another parent thread waiting for the forking thread. Leave state and
    # invalidatable journal projections intact; disk remains authoritative.
    os.register_at_fork(after_in_child=_lock._at_fork_reinit)

_state = {
    'path': None, 'tree': None,
    'fileCount': 0, 'dirCount': 0, 'totalSize': 0,
    'languages': {}, 'scannedAt': 0,
    # Async scanning
    'scanning': False, 'scanProgress': '', 'scanDetail': '',
    # Modification history for undo (后悔药)
    'sessionId': None, 'modifications': [],
}

# ═══════════════════════════════════════════════════════
#  Multi-Root Workspace Support
# ═══════════════════════════════════════════════════════
# Each root is stored as:  { name: { path, tree, fileCount, ... } }
# The _state above remains the "primary" root for backward compat.
# _roots dict stores *all* roots including the primary.
#
# ═══════════════════════════════════════════════════════
#  Per-Conversation Root Registries (2026-05-05 fix)
# ═══════════════════════════════════════════════════════
# The global _roots dict was shared across every task on the server.
# Under concurrency (e.g. SWE-bench 9 parallel workers), ``set_project``
# would clear _roots for the primary-change case, wiping *other* tasks'
# registrations.  A task whose system prompt was built with root name
# ``instance-A`` would later have its ``instance-A:src/foo.py`` tool
# call rejected as ``Unknown workspace root`` because another task had
# since clobbered _roots with its own primary.
#
# Fix: keep a dedicated per-conversation registry (_conv_roots) that
# each task writes to via its conv_id.  ``resolve_namespaced_path``
# consults the conv's registry FIRST, then falls back to the shared
# _roots (single-user UI / legacy code path).  Concurrent tasks cannot
# clobber each other because their scopes are disjoint.
#
# Keys are full conv_ids (short prefixes risk collision with real conv
# ids).  Stale entries are GC'd on-demand with ``clear_conv_state()``.

_roots = {}  # name → per-root state dict (global / legacy)

# conv_id → {name → root_state}.  Populated by ensure_project_state_for_conv.
# The ``None`` key is reserved for the legacy / unknown-conv path and
# aliases the global _roots registry.
#
# Uses OrderedDict for LRU-style eviction to prevent unbounded growth
# (e.g. SWE-bench runs 1236 unique convs).  Each entry is tiny (a few
# dicts), so we cap at MAX_CONV_ROOTS to bound memory + let old entries
# age out.  Re-registration via set_conv_roots refreshes recency.
import collections as _collections  # re-used below for the LRU

MAX_CONV_ROOTS = 512
_conv_roots: _collections.OrderedDict = _collections.OrderedDict()

# conv_id → primary abs_path (used as fallback by resolve_namespaced_path
# when no ':' prefix is present).
_conv_primary: dict[str, str] = {}


def _make_root_state(abs_path, access='rw'):
    """Create a fresh per-root state dict.

    ``access`` is the per-root write policy: ``'rw'`` (default, writable) or
    ``'ro'`` (read-only — reads/greps/find are allowed, but every write,
    edit, and destructive run_command targeting this root is
    refused). It lives on the root_state so it travels with the root through
    both the global ``_roots`` registry and the per-conv ``_conv_roots`` one
    — the same isolation seam every other multi-root attribute uses.
    """
    return {
        'path': abs_path, 'tree': None,
        'fileCount': 0, 'dirCount': 0, 'totalSize': 0,
        'languages': {}, 'scannedAt': 0,
        'scanning': False, 'scanProgress': '', 'scanDetail': '',
        'access': 'ro' if access == 'ro' else 'rw',
    }

def get_roots():
    """Return a snapshot of all GLOBAL workspace roots.

    For per-conversation roots, use ``get_conv_roots(conv_id)``.
    """
    with _lock:
        return {name: dict(st) for name, st in _roots.items()}


def get_conv_roots(conv_id):
    """Return a snapshot of a conversation's workspace roots.

    Falls back to the global _roots if no conv-specific registry exists.
    """
    view = _scoped_root_policy(conv_id)
    if view is not None:
        return {name: dict(state) for name, state in view[2].items()}
    with _lock:
        if conv_id:
            return {n: dict(s) for n, s in _conv_roots.get(conv_id, {}).items()}
        return {n: dict(s) for n, s in _roots.items()}


def get_root_path(name, conv_id=None):
    """Get the absolute path of a named root, or None.

    If ``conv_id`` is given, look it up in that conv's registry first;
    otherwise (or if not found) fall back to the shared global registry.
    """
    view = _scoped_root_policy(conv_id)
    if view is not None:
        return next((state['path'] for label, state in view[2].items()
                     if label.lower() == name.lower()), None)
    with _lock:
        if conv_id:
            conv_map = _conv_roots.get(conv_id)
            if conv_map:
                r = conv_map.get(name)
                if r:
                    return r['path']
                # Case-insensitive match within the conv's registry
                for rn, rs in conv_map.items():
                    if rn.lower() == name.lower():
                        return rs['path']
        if conv_id:
            return None
        r = _roots.get(name)
        return r['path'] if r else None


def _normalise_readonly_set(readonly_paths):
    """Return a set of abspath'd, expanduser'd read-only root paths (Rust)."""
    from lib.project_mod import _rust_bridge
    return set(_rust_bridge.call('cfg_normalise_readonly_set', {
        'paths': list(readonly_paths or ()),
    }, sanitize=True))


def set_conv_roots(conv_id, primary_path, extras=None, readonly_paths=None):
    """Register the root layout for a conversation (scoped registry).

    This is the per-conv equivalent of ``set_project`` + ``add_project_root``.
    It does NOT touch the global _roots; concurrent conversations never
    clobber each other's namespace.

    Args:
        conv_id:      Conversation identifier (required for scoping).
        primary_path: Absolute path of the primary root.
        extras:       Optional iterable of absolute paths for extra roots.
        readonly_paths: Optional iterable of absolute paths (any of which may
            be the primary or an extra) that must be registered read-only.
            A root whose abspath is in this set gets ``access='ro'``.
    """
    if not conv_id or not primary_path:
        return
    policy = build_root_policy(primary_path, extras, readonly_paths)
    abs_primary = policy['primaryPath']
    extras_list = list(extras or [])
    conv_map = policy['roots']
    # Most-recent LRU position; eviction pins live-task convs (see
    # _evict_conv_roots_over_cap) and never picks the newest registration.
    register_root_policy(conv_id, policy)
    logger.debug('[Config] set_conv_roots conv=%s primary=%s extras=%d names=%s',
                 conv_id if conv_id else '?',
                 abs_primary, len(extras_list), list(conv_map.keys()))


def add_conv_root(conv_id, path, name=None, access='rw'):
    """Add ONE extra root into a conversation's OWN scoped registry (Rust plan)."""
    from lib.project_mod import _rust_bridge
    if not conv_id:
        return None
    abs_path = os.path.abspath(os.path.expanduser(path))
    if not os.path.isdir(abs_path):
        return None
    with _lock:
        view = _scoped_root_policy(conv_id)
        conv_map = view[3]['roots'] if view is not None else _conv_roots.get(conv_id)
        if conv_map is None:
            return None
        plan = _rust_bridge.call('cfg_add_root_plan', {
            'existing_map': {k: {'path': v['path']} for k, v in conv_map.items()},
            'abs_path': abs_path, 'preferred_name': name, 'access': access,
        })
        rname = plan['name']
        if plan['action'] == 'existing':
            conv_map[rname]['access'] = plan['access']
            if view is not None:
                _execution_root_view.set(_freeze_root_policy(conv_id, view[3]))
            return rname
        conv_map[rname] = _make_root_state(abs_path, access=plan['access'])
        if view is not None:
            _execution_root_view.set(_freeze_root_policy(conv_id, view[3]))
        if conv_id in _conv_roots:
            _conv_roots.move_to_end(conv_id)
    logger.info('[Config] add_conv_root conv=%s [%s] %s',
                conv_id if conv_id else '?', rname, abs_path)
    return rname


def _conv_has_live_task(conv_id):
    """True when *conv_id* currently owns a pending/running task.

    Used to PIN a live conversation's root registry against LRU eviction:
    evicting the registry of a conv whose task is mid-flight makes its next
    ``name:rel/path`` tool call resolve against the (concurrency-clobbered)
    global ``_roots`` — either raising ``UnknownWorkspaceRootError`` (caught
    by the tools.py self-heal) OR, if the global holds a colliding-basename
    root, SILENTLY misrouting the write to the wrong tree (the self-heal is
    exception-only and never sees this). Both are prevented by not evicting a
    live conv while an idle one is available.

    Reuses the SAME runtime-task signal the GET-path reconcile uses
    (manager._latest_task_for_conv + the chat TaskRuntime status), so
    "is this conv live?" has one definition across the codebase.

    Fails OPEN: if the probe cannot run (import cycle, runtime absent), it
    returns False so eviction is NEVER blocked — an unbounded _conv_roots is
    a worse failure than a rare mis-eviction, and the self-heal still covers
    the latter.
    """
    if not conv_id:
        return False
    try:
        from lib.tasks_pkg.manager.runtime import (
            _latest_task_for_conv,
            chat_task_runtime,
        )
        # Isolation uses a task ID as the registry namespace. Probe it first;
        # conversation keys retain the existing latest-task lookup fallback.
        t = chat_task_runtime.get(conv_id)
        if t is None:
            tid = _latest_task_for_conv(conv_id)
            if not tid:
                return False
            t = chat_task_runtime.get(tid)
        return bool(t and t.get('status') in ('pending', 'running'))
    except Exception as e:
        logger.debug('[Config] live-task probe failed for conv=%s: %s — '
                     'treating as idle (eviction not blocked)',
                     conv_id if conv_id else '?', e)
        return False


def _evict_conv_roots_over_cap():
    """Evict oldest IDLE conv registries until within ``MAX_CONV_ROOTS``.

    Called under ``_lock``. Walks _conv_roots oldest→newest and drops the
    first entry whose conv has NO live task (see ``_conv_has_live_task``),
    preserving the LIVE ones regardless of age. If every over-cap candidate
    from the oldest end is live (pathological: >MAX_CONV_ROOTS simultaneously
    running tasks), it falls back to evicting the strict oldest and logs a
    WARNING — bounding memory takes precedence, and the self-heal covers the
    displaced conv.
    """
    while len(_conv_roots) > MAX_CONV_ROOTS:
        # Find the oldest entry that is NOT protected by a live task.
        victim = None
        for cid in _conv_roots:  # OrderedDict iterates oldest→newest
            if not _conv_has_live_task(cid):
                victim = cid
                break
        if victim is None:
            # All entries are live — evict strict-oldest to bound memory.
            victim, _ = _conv_roots.popitem(last=False)
            _conv_primary.pop(victim, None)
            logger.warning('[Config] LRU cap %d exceeded but ALL conv roots '
                           'have live tasks — force-evicted oldest live conv '
                           '%s (self-heal will cover it if it resolves a '
                           'namespaced path)', MAX_CONV_ROOTS, victim[:12])
            continue
        _conv_roots.pop(victim, None)
        _conv_primary.pop(victim, None)
        logger.debug('[Config] LRU-evicted idle conv root state for %s '
                     '(over %d cap)', victim[:12], MAX_CONV_ROOTS)


def clear_conv_state(conv_id):
    """Drop a conversation's root registry (call on task/conv teardown)."""
    if not conv_id:
        return
    with _lock:
        _conv_roots.pop(conv_id, None)
        _conv_primary.pop(conv_id, None)


def ensure_project_state_for_conv(conv_id, path, extras=None, readonly_paths=None):
    """Convenience alias for :func:`set_conv_roots` (kept for test stability)."""
    set_conv_roots(conv_id, path, extras=extras, readonly_paths=readonly_paths)


def is_readonly_path(abs_target, conv_id=None):
    """Return True if *abs_target* resolves inside a root marked read-only.

    Resolution mirrors the path resolver's scoping: when ``conv_id`` is given
    and that conv has a registered root set, the conv-local registry is
    consulted (strict isolation); otherwise the global ``_roots`` registry is
    used. The target is matched against the DEEPEST containing root (so an
    ``rw`` sub-root nested under an ``ro`` parent wins, and vice-versa).

    A target inside no registered root returns False — it is not read-only,
    and the write path's auto-register / sandbox logic handles it as before.
    """
    if not abs_target:
        return False
    target = os.path.realpath(os.path.abspath(os.path.expanduser(abs_target)))
    roots = list(get_conv_roots(conv_id).values())
    return readonly_in_roots(target, roots)


def readonly_in_roots(abs_target, roots):
    """One deepest-root access decision for binding and every write boundary."""
    from lib.project_mod import _rust_bridge
    return bool(_rust_bridge.call('cfg_readonly_in_roots', {
        'abs_target': str(abs_target),
        'roots': [[state['path'], state.get('access', 'rw')] for state in roots],
    }))


def resolve_namespaced_path(rel_path, conv_id=None):
    """Parse ``rootname:some/rel/path`` → ``(abs_base, rel)``."""
    from lib.project_mod import _rust_bridge
    view = _scoped_root_policy(conv_id)
    if view is not None:
        roots_map = {label: state['path'] for label, state in view[2].items()}
        primary = view[1]
        scoped_view = True
        no_reg = False
    else:
        with _lock:
            scoped_view = False
            no_reg = bool(conv_id and conv_id not in _conv_roots)
            if conv_id and conv_id in _conv_roots:
                roots_map = {rn: rs['path'] for rn, rs in _conv_roots[conv_id].items()}
            elif conv_id:
                roots_map = {}
            else:
                roots_map = {rn: rs['path'] for rn, rs in _roots.items()}
            primary = _conv_primary.get(conv_id) if conv_id else _state['path']
    try:
        res = _rust_bridge.call('cfg_resolve_namespaced', {
            'rel_path': rel_path,
            'roots_map': roots_map,
            'primary': primary,
            'scoped_view': scoped_view,
            'conv_id_without_registry': no_reg,
        })
        return res[0], res[1]
    except ValueError as err:
        msg = str(err)
        if msg.startswith('UNKNOWN_ROOT:'):
            raise UnknownWorkspaceRootError(msg[len('UNKNOWN_ROOT:'):]) from err
        raise


class ReadOnlyRootError(ValueError):
    """Raised when a write/edit/create targets a root marked read-only.

    Subclasses ``ValueError`` so the existing ``except ValueError`` handlers
    in the write tools surface the message straight to the model as a tool
    result (same path as ``UnknownWorkspaceRootError`` and the system-path
    rejections in ``_resolve_write_path``). The model then knows to write
    elsewhere instead of retrying the same blocked target.
    """
    pass


class UnknownWorkspaceRootError(ValueError):
    """Raised when a ``rootname:rel/path`` spec references an unregistered root.

    Subclasses ``ValueError`` so existing ``except ValueError`` handlers still
    work, but allows task-executor layers to distinguish this recoverable,
    LLM-facing path error from other validation failures. The raise site in
    ``lib/project_mod/tools.py`` logs a single WARNING with full context; the
    task-exec layers that re-raise should log at INFO (or not at all) to
    avoid quadruple-logging the same event in ``logs/error.log``.
    """
    pass


def get_state():
    from lib.project_mod import _rust_bridge
    with _lock:
        base_snap = {k: v for k, v in _state.items() if k != 'modifications'}
        mods_count = len(_state.get('modifications', []))
        roots_snap = {rn: {'path': rs['path'], 'fileCount': rs['fileCount'],
                           'scanning': rs['scanning'], 'access': rs.get('access', 'rw')}
                      for rn, rs in _roots.items()}
    s = _rust_bridge.call('cfg_project_global_state', {
        'base_state': base_snap, 'roots': roots_snap, 'mods_count': mods_count,
    }, sanitize=True)
    primary = s.get('path')
    try:
        from lib.cross_dc import get_cluster_for_path, get_latency_class, get_latency_s
        if primary:
            lat_class = get_latency_class(primary)
            if lat_class != 'unknown':
                s['crossDC'] = {
                    'latencyClass': lat_class,
                    'cluster': get_cluster_for_path(primary),
                    'latencyMs': round(get_latency_s(primary) * 1000, 1) if get_latency_s(primary) else None,
                }
    except Exception as e:
        logger.debug('[Config] cross_dc info unavailable: %s', e)
    _attach_git_branches(s, primary)
    return s


def get_state_for_conv(conv_id, held_roots=()):
    """Return project state scoped to *conv_id*'s OWN root registry (Rust projection)."""
    from lib.project_mod import _rust_bridge
    if not conv_id:
        return get_state()
    with _lock:
        state_snap = {k: v for k, v in _state.items() if k != 'modifications'}
        state_snap['modifications'] = [None] * len(_state.get('modifications', []))
        conv_map = _conv_roots.get(conv_id)
        conv_snap = ({rn: {'path': rs['path'], 'fileCount': rs['fileCount'],
                           'scanning': rs['scanning'], 'access': rs.get('access', 'rw')}
                      for rn, rs in conv_map.items()} if conv_map else None)
        conv_prim = _conv_primary.get(conv_id) if conv_map else None
    projected = _rust_bridge.call('cfg_project_state_for_conv', {
        'base_state': state_snap, 'conv_map': conv_snap,
        'conv_primary': conv_prim, 'held_roots': list(held_roots or ()),
    }, sanitize=True)
    if projected['mode'] == 'global':
        return get_state()
    s, primary = projected['state'], projected['primary']
    if projected['mode'] == 'held':
        return _attach_git_branches(s, primary)
    try:
        from lib.cross_dc import get_cluster_for_path, get_latency_class, get_latency_s
        if primary:
            lat_class = get_latency_class(primary)
            if lat_class != 'unknown':
                s['crossDC'] = {
                    'latencyClass': lat_class,
                    'cluster': get_cluster_for_path(primary),
                    'latencyMs': round(get_latency_s(primary) * 1000, 1) if get_latency_s(primary) else None,
                }
    except Exception as e:
        logger.debug('[Config] cross_dc info unavailable (conv=%s): %s',
                     conv_id if conv_id else '?', e)
    _attach_git_branches(s, primary)
    return s


def _attach_git_branches(state, primary):
    """Attach ``gitBranch`` / ``gitBranches`` to a project state payload (Rust path collect)."""
    from lib.project_mod import _rust_bridge
    try:
        from lib.project_mod.scanner import git_current_branch
    except Exception as e:  # pragma: no cover - import-time cycle guard
        logger.debug('[Config] git branch probe unavailable: %s', e)
        return state
    paths = _rust_bridge.call('cfg_collect_branch_paths', {
        'primary': primary, 'extra_roots': list(state.get('extraRoots') or ()),
    })
    branches = [{'path': p, 'branch': b} for p in paths if (b := git_current_branch(p))]
    if branches:
        state['gitBranch'] = branches[0]['branch']
        state['gitBranches'] = branches
    return state


def get_project_path():
    with _lock:
        return _state['path']


# ═══════════════════════════════════════════════════════
#  Recent Projects (server-side persistence)
# ═══════════════════════════════════════════════════════

def get_recent_projects(*, user_id: int):
    """Return list of recent projects sorted by last_used desc.

    No LIMIT — callers (frontend) decide how many to display. Keeping
    the full list server-side ensures a newly-added project never gets
    hidden by an artificial window size.
    """
    from lib.project_mod.recent_repository import RecentProjectRepository

    return RecentProjectRepository(user_id).list()


def save_recent_project(path, *, user_id: int):
    """Insert or update a recent project entry."""
    from lib.project_mod.recent_repository import RecentProjectRepository

    RecentProjectRepository(user_id).touch(path)


def save_recent_projects(paths, *, user_id: int):
    """Touch a bounded project-path batch in one owner-scoped transaction."""
    from lib.project_mod.recent_repository import RecentProjectRepository

    return RecentProjectRepository(user_id).touch_many(paths)


def clear_recent_projects(*, user_id: int):
    """Delete all recent project entries."""
    from lib.project_mod.recent_repository import RecentProjectRepository

    RecentProjectRepository(user_id).clear()



def relink_project_path(old_path, new_path, *, user_id: int):
    """Re-key recent, conversation, and Project Brain state after a move."""
    from lib.project_mod.recent_repository import RecentProjectRepository

    return RecentProjectRepository(user_id).relink(old_path, new_path)

# ═══════════════════════════════════════════════════════
#  Modification History (后悔药 / Undo)
