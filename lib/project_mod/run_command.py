"""run_command tool + its command-execution machinery.

Extracted from ``lib/project_mod/tools.py`` (2026-06-24) to slim that
dispatch facade.  This module owns the entire shell-execution subsystem:

  - command output cleanup for LLM consumption (``_clean_command_output``)
  - destructive / catastrophic-command guards + rm-trash wrapping
  - project-file snapshot/diff + change recording
  - ``tool_run_command`` and its simple + interactive runners
  - process-tree kill, grep hardening, stdin-reader detection
  - exact-value redaction of the vault credentials injected into a child
    (``_CommandRedaction``: results, progress, captures, background results)

``tools.py`` re-exports the dispatch-facing symbols from here for backward
compat, so external callers (``from lib.project_mod.tools import
tool_run_command``) are unaffected.  There is no dependency back on
``tools.py`` — the dispatch layer depends on this module, not the reverse.
"""

import base64
import contextvars
import os
from pathlib import Path
import re as _re
import stat
import subprocess
import time
from lib.git_runtime import without_automatic_git_maintenance
from lib.project_mod import _rust_bridge
from lib.project_mod.workspace_lease import WorkspaceLeaseCancelled


class CommandAdmissionRefusal(ValueError):
    """A pre-execution admission refusal: the command never started.

    Raised while acquiring workspace dependency setup admission
    (``workspace_delivery._prepare_repository_runtime``) and when Git read
    preparation (``prepare_git_inspections``) refuses the command, before the
    command or setup body runs. It subclasses ``ValueError`` so existing callers
    and tests that catch/assert ``ValueError`` keep working, while the tool
    effect boundary can distinguish a provably-never-executed refusal (settle
    ``not_started``) from an ordinary handler failure whose effect is unknown.
    The message text is the model-facing refusal and is unchanged.
    """


class CommandAdmissionCancelled(CommandAdmissionRefusal, WorkspaceLeaseCancelled):
    """Owner Stop during dependency setup admission, before setup or command entry."""


from lib.log import get_logger
from lib.project_mod.command_log import command_identity, command_log_fields
from lib.project_mod.config import (
    IGNORE_DIRS,
    MAX_COMMAND_OUTPUT,
    MAX_COMMAND_TIMEOUT,
    SHELL_PREFIX,
)
from lib.project_mod.foreground_command_records import (
    record_foreground_command, release_foreground_command,
)
from lib.project_mod.foreground_command_slots import command_task_view
from lib.project_mod.modifications import _record_modification
from lib.runtime.work_process_priority import work_process_argv
from lib.tools.process_environment import inherited_child_environment
from lib.project_mod.snapshot_content import (
    UNDO_BATCH_CONTENT_BYTES, anchored_directory, anchored_parent, file_fingerprint,
)

# ── Pure command analysis lives in command_analysis.py (2026-07-11) ──
# Only the symbols this module uses internally or that `tools.py` / tests
# still import from here are re-imported; everything else is imported from
# `lib.project_mod.command_analysis` directly by its consumers.
from lib.project_mod.command_analysis import (  # noqa: F401
    _bound_scan_segments,
    _clean_command_output,
    _extract_device_ids,
    _extract_progress_label,
    _extract_progress_pct,
    _extract_write_targets,
    _filter_changes_by_targets,
    _format_cuda_device_range,
    _grep_filesystem_segment,
    _has_unquoted_shell_metachars,
    _is_catastrophic_delete,
    _is_dangerous_command,
    _is_destructive_command,
    harden_git_inspections,
    _line_fingerprint,
    _mask_quoted_literals,
    _split_pipeline,
    _split_pipeline_spans,
    _unbounded_recursive_scan_target,
)
from lib.project_mod.tool_admission import recorded_command_source
from lib.project_mod.grep_redirect import plan_grep_redirect

logger = get_logger(__name__)


_TIMEOUT_SCAN_ARGS = {}


_DIRECTORY_LISTING_SHORT_FLAGS = frozenset('aAFlh1')
_DIRECTORY_LISTING_LONG_FLAGS = frozenset({
    '--all', '--almost-all', '--classify', '--group-directories-first',
    '--human-readable',
})
_LS_FAST_PATH_EXECUTABLES = frozenset({'ls', '/bin/ls', '/usr/bin/ls'})
_FIND_FAST_PATH_EXECUTABLES = frozenset({
    'find', '/bin/find', '/usr/bin/find',
})
_PYTHON_COMMAND_EXECUTABLE_RE = _re.compile(
    r'^python(?:\d+(?:\.\d+)*)?(?:\.exe)?$', _re.IGNORECASE)


def _looks_like_python_command(command):
    """Cheap import gate for the optional Python cache planner (Rust engine)."""
    return bool(_rust_bridge.call('runcmd_looks_like_python', {'command': str(command or '')}))


def _has_dynamic_shell_syntax(source):
    """Whether *source* needs shell expansion/control semantics (Rust engine)."""
    return bool(_rust_bridge.call('runcmd_has_dynamic_syntax', {'source': str(source or '')}))


def _safe_fast_path_relative_path(path):
    return _rust_bridge.call('runcmd_safe_rel_path', {'path': str(path or '')})


def parse_safe_directory_listing_command(command):
    """Return a bounded directory-listing request for a plain ``ls`` command (Rust engine)."""
    return _rust_bridge.call('runcmd_parse_safe_ls', {'command': str(command or '')})


def _parse_find_tail_ops(tail_segments):
    """Parse whitelisted pipe tails (``head``/``wc -l``/``sort``) into ops (Rust engine)."""
    res = _rust_bridge.call('runcmd_parse_find_tail', {'tail_segments': list(tail_segments)})
    return [tuple(op) for op in res] if res is not None else None


def re_fullmatch_int(token):
    """``head -5`` numeric form (a leading dash followed by digits)."""
    return len(token) > 1 and token[0] == '-' and token[1:].isdigit()


def parse_safe_file_find_command(command):
    """Translate the safe, index-compatible subset of GNU ``find`` (Rust engine)."""
    res = _rust_bridge.call('runcmd_parse_safe_find', {'command': str(command or '')})
    if res is not None and res.get('tail') is not None:
        res['tail'] = [tuple(op) for op in res['tail']]
    return res


def _timeout_scan_wrapper_args(timeout_binary):
    """Probe one timeout binary and return only options it advertises."""
    cached = _TIMEOUT_SCAN_ARGS.get(timeout_binary)
    if cached is not None:
        return cached
    try:
        probe = subprocess.run(
            [timeout_binary, '--help'], capture_output=True, text=True,
            timeout=2, check=False)
        help_text = f'{probe.stdout}\n{probe.stderr}'
    except (OSError, subprocess.SubprocessError):
        help_text = ''
    result = tuple(_rust_bridge.call('runcmd_parse_timeout_help', {'help_text': help_text}))
    if len(_TIMEOUT_SCAN_ARGS) >= 4:
        _TIMEOUT_SCAN_ARGS.clear()
    _TIMEOUT_SCAN_ARGS[timeout_binary] = result
    return result


def _get_cmd_env(cwd=None, credential_env=None, strip_credential_vars=None,
                 owner_user_id=None, project_root=None, venv_start=None, project_path=None,
                 task=None):
    """Build a credential-scoped child environment for one command (Rust env/venv core)."""
    env = inherited_child_environment()
    for var in strip_credential_vars or ():
        env.pop(var, None)
    try:
        from lib.skills.env import exec_env_overlay
        env.update(exec_env_overlay(
            project_path=cwd, owner_user_id=owner_user_id))
    except Exception as _env_e:
        logger.debug('[run_command] skill env overlay skipped: %s', _env_e)
    if credential_env:
        env.update(credential_env)

    from lib.tools.process_environment import (
        apply_tool_paths, bind_runtime_base, tool_cache_root, validate_environment,
    )
    from lib.project_mod.abs_path_guard import is_restricted
    from runtime_path_policy import get_runtime_base
    bind_runtime_base(env)
    root = os.path.realpath(project_root or cwd) if (project_root or cwd) else None
    restricted = is_restricted()
    env = _rust_bridge.call('rc_sanitize_cmd_env_base', {
        'env': env,
        'strip_credential_vars': [],
        'allow_global_pip': os.environ.get('TOFU_ALLOW_GLOBAL_PIP', '').strip().lower() in (
            '1', 'true', 'yes', 'on'),
        'is_posix': os.name != 'nt',
        'conv_id': str(task.get('convId') or '') if task else None,
        'task_id': str(task.get('id') or '') if task else None,
        'owner_user_id': str(owner_user_id or '') if task else None,
        'root': root,
        'cwd': cwd,
        'managed_workspaces_base': os.path.join(str(get_runtime_base()), 'data', 'conversation_workspaces'),
        'restricted': bool(restricted),
    })
    cache_root = (os.path.join(root, '.tofu', 'tool-cache') if root else None) if restricted else tool_cache_root()
    if cache_root:
        from lib.tools.tool_cache_retention import command_uv_cache
        env.setdefault('UV_CACHE_DIR', command_uv_cache(cache_root))
    apply_tool_paths(env, cache_root=cache_root)
    from lib.tasks_pkg.conversation_delivery import storage_free_runtime
    if root and not storage_free_runtime(task or {}):
        from lib.project_mod.task_spares import checkout_scratch
        scratch = checkout_scratch(root)
        if scratch is not None:
            from lib.tools.process_environment import tool_cache_defaults
            from chromium_env import playwright_registry
            scratch = os.path.abspath(scratch)
            registry = playwright_registry(env)
            for key in ('TMPDIR', 'TMP', 'TEMP'):
                env[key] = scratch
            task_caches = tool_cache_defaults(os.path.join(scratch, 'cache'))
            for key in ('UV_CACHE_DIR', 'XDG_CACHE_HOME', 'npm_config_cache', 'PIP_CACHE_DIR'):
                env[key] = task_caches[key]
            env['NPM_CONFIG_CACHE'] = task_caches['npm_config_cache']
            if registry and playwright_registry(env) != registry:
                env['PLAYWRIGHT_BROWSERS_PATH'] = registry
    from lib.project_mod.toolchains import apply_project_toolchains
    apply_project_toolchains(env, root)
    env.pop('VIRTUAL_ENV', None)
    env.pop('PYTHONHOME', None)
    if cwd and root:
        venv_res = _rust_bridge.call('rc_find_project_venv', {
            'cwd': cwd, 'root': root, 'venv_start': venv_start,
            'restricted': bool(restricted),
            'existing_path': env.get('PATH', os.defpath),
        })
        if venv_res['status'] == 'unavailable':
            from lib.project_mod.python_unavailable import block_unavailable_python
            block_unavailable_python(env, cache_root=cache_root)
        elif venv_res['status'] == 'found':
            env['VIRTUAL_ENV'] = venv_res['VIRTUAL_ENV']
            env['PATH'] = venv_res['PATH']
            env['PYTHONPATH'] = venv_res['PYTHONPATH']
    try:
        if cwd and restricted:
            from lib.project_mod import portable_sandbox
            portable_sandbox.prepare_env(env, cwd)
    except Exception as e:
        logger.debug('[RunCommand] portable sandbox env prep skipped: %s', e)
    from lib.tools.hope_queue_policy_launcher import apply_hope_queue_policy
    apply_hope_queue_policy(
        env, owner_user_id=owner_user_id, project_path=project_path, cwd=cwd)
    validate_environment(env)
    return env



# ── Read & write tools are now in read_tools.py / write_tools.py ──
# All functions re-exported at the top of this file.






# ═══════════════════════════════════════════════════════
#  Filesystem snapshot helpers for run_command tracking
# ═══════════════════════════════════════════════════════

# Max depth to scan for file changes after run_command (avoid scanning huge trees)
_SNAPSHOT_MAX_FILES = 5000
_SNAPSHOT_MAX_DEPTH = 6
_SCOPED_SNAPSHOT_MAX_TARGETS = 64
from runtime_guards import resolve_resource_budget
_SNAPSHOT_MAX_ENTRIES = resolve_resource_budget(
    'TOFU_COMMAND_SNAPSHOT_MAX_ENTRIES', minimum=1, maximum=20000)
_SNAPSHOT_MAX_SECONDS = resolve_resource_budget(
    'TOFU_COMMAND_SNAPSHOT_MAX_SECONDS', minimum=1, maximum=5)
_snapshot_clock = time.monotonic

# Directories to exclude from snapshot IN ADDITION to IGNORE_DIRS.
# Most false positives from autonomously-mutating files (e.g. log rotation)
# are handled by _filter_changes_by_targets() which compares snapshot diffs
# against the command's actual write targets.  This set is only for dirs
# whose internal churn is so extreme that even snapshotting them is wasteful
# (thousands of small files changing every second).
_SNAPSHOT_EXTRA_IGNORE = {
    'pgdata',           # legacy PostgreSQL data dir (if present from old installs)
}


# ── rm → trash rewrite (recoverable deletion) ───────────────────────
# Make ordinary deletes reversible: instead of executing ``rm`` directly,
# we prepend a shell function that MOVES targets into a per-workspace
# ``.tofu_trash/`` directory. This is self-contained (no trash-cli / gio
# dependency, works on headless FUSE mounts) and survives flag variations
# because the agent's literal ``rm ...`` call hits our function first.
# Disable with ``TOFU_RM_TRASH=0``. Each delete lazily prunes trash entries
# older than ``TOFU_TRASH_TTL_DAYS`` (default 7; 0 = keep forever).
_RM_TRASH_ENABLED = os.environ.get('TOFU_RM_TRASH', '1') not in ('0', 'false', 'False')
_TRASH_DIRNAME = os.environ.get('TOFU_TRASH_DIRNAME', '.tofu_trash')
# Lazy retention: on each delete, prune trash timestamp-dirs older than this
# many days so the recoverable-delete bin can't grow unbounded. Set to 0 to
# disable pruning (keep forever). Default 7 days.
try:
    _TRASH_TTL_DAYS = int(os.environ.get('TOFU_TRASH_TTL_DAYS', '7'))
except (ValueError, TypeError) as e:
    logger.debug('Invalid TOFU_TRASH_TTL_DAYS, defaulting to 7: %s', e)
    _TRASH_TTL_DAYS = 7


def _trash_workspace_root(cwd):
    """Resolve the enclosing workspace (git) root for the recoverable-delete bin (Rust engine)."""
    if not cwd:
        return cwd
    return _rust_bridge.call('runcmd_trash_root', {'cwd': cwd})


def _maybe_wrap_rm_with_trash(command, cwd):
    """Prepend an ``rm`` shell-function shim that trashes instead of deletes (Rust engine)."""
    if not _RM_TRASH_ENABLED or not command:
        return command
    return _rust_bridge.call('runcmd_wrap_rm_trash', {
        'command': command,
        'cwd': cwd or '',
        'trash_dirname': _TRASH_DIRNAME,
        'ttl_days': _TRASH_TTL_DAYS,
        'enabled': bool(_RM_TRASH_ENABLED),
    })


def _snapshot_scope_rel_targets(write_targets):
    """Return bounded literal paths, or None when shell expansion is required (Rust engine)."""
    if not write_targets:
        return None
    res = _rust_bridge.call('runcmd_snapshot_scope_targets', {
        'write_targets': list(write_targets),
        'max_targets': _SCOPED_SNAPSHOT_MAX_TARGETS,
    }, sanitize=True)
    return set(res) if res is not None else None


def _snapshot_targets(base_path, targets):
    clean = _snapshot_scope_rel_targets(targets)
    if clean is None:
        raise ValueError('Snapshot targets must be bounded literal relative paths')
    return _snapshot_project_files(base_path, _targets=clean)


class _FileSnapshot(dict):
    """Only a complete walk can prove that an unobserved path is absent."""
    def __init__(self):
        super().__init__()
        self.complete = True
        self.fingerprints = {}
        self.root_identity = None

    def capture(self, relative, metadata):
        if stat.S_ISREG(metadata.st_mode):
            self[relative] = (metadata.st_mtime, metadata.st_size)
            self.fingerprints[relative] = file_fingerprint(metadata)
        else:
            self.complete = False


def _snapshot_project_files(base_path, *, _targets=None):
    """Stream a bounded DFS; count directories and ignored entries as work.

    Retain at most 5,000 file metadata pairs and depth + 1 directory iterators.
    An error or budget exhaustion marks absence evidence incomplete. Readers
    must never interpret that omission as a file creation/deletion.
    """
    snapshot = _FileSnapshot()
    remaining = _SNAPSHOT_MAX_ENTRIES
    deadline = _snapshot_clock() + _SNAPSHOT_MAX_SECONDS
    base = os.path.abspath(base_path)
    try:
        root = os.stat(base, follow_symlinks=False)
        if not stat.S_ISDIR(root.st_mode):
            snapshot.complete = False
            return snapshot
        snapshot.root_identity = (root.st_dev, root.st_ino)
    except OSError:
        snapshot.complete = False
        return snapshot

    def exhausted():
        if (remaining <= 0 or len(snapshot) >= _SNAPSHOT_MAX_FILES
                or _snapshot_clock() >= deadline):
            snapshot.complete = False
            return True
        return False

    def visit(directory, depth):
        nonlocal remaining
        if exhausted():
            return
        try:
            relative_directory = os.path.relpath(directory, base)
            with anchored_directory(base, relative_directory, snapshot.root_identity) as descriptor, os.scandir(descriptor) as entries:
                for entry in entries:
                    if exhausted():
                        return
                    remaining -= 1
                    try:
                        if entry.is_dir(follow_symlinks=False):
                            if entry.name in IGNORE_DIRS or entry.name in _SNAPSHOT_EXTRA_IGNORE:
                                continue
                            if depth >= _SNAPSHOT_MAX_DEPTH:
                                snapshot.complete = False
                            else:
                                visit(os.path.join(directory, entry.name), depth + 1)
                        elif entry.is_file(follow_symlinks=False):
                            st = entry.stat(follow_symlinks=False)
                            snapshot.capture(os.path.relpath(os.path.join(directory, entry.name), base), st)
                    except OSError:
                        snapshot.complete = False
                    if remaining <= 0:
                        snapshot.complete = False
                        return
        except (OSError, ValueError, NotImplementedError) as exc:
            snapshot.complete = False
            logger.debug('[Snapshot] scan failed for %s: %s', directory, exc)

    if _targets is None:
        visit(base, 0)
        return snapshot
    planned_targets = _rust_bridge.call('rc_filter_snapshot_targets', {
        'targets': list(_targets), 'sep': os.sep,
        'ignore_dirs': list(IGNORE_DIRS), 'extra_ignore': list(_SNAPSHOT_EXTRA_IGNORE),
        'max_depth': _SNAPSHOT_MAX_DEPTH,
    })
    for item in planned_targets:
        if exhausted():
            break
        relative, parts_len = item['relative'], int(item['parts_len'])
        if item['depth_exceeded']:
            snapshot.complete = False
            continue
        if item['ancestor_ignored']:
            continue
        if remaining < parts_len:
            snapshot.complete = False
            break
        remaining -= parts_len
        try:
            with anchored_parent(base, relative, snapshot.root_identity) as (parent, name):
                metadata = os.stat(name, dir_fd=parent, follow_symlinks=False)
            if stat.S_ISDIR(metadata.st_mode):
                if not item['leaf_ignored']:
                    if parts_len > _SNAPSHOT_MAX_DEPTH:
                        snapshot.complete = False
                    else:
                        visit(os.path.join(base, relative), parts_len)
            elif stat.S_ISREG(metadata.st_mode):
                if len(snapshot) >= _SNAPSHOT_MAX_FILES:
                    snapshot.complete = False
                    break
                snapshot.capture(relative, metadata)
        except FileNotFoundError:
            pass
        except (OSError, ValueError, NotImplementedError):
            snapshot.complete = False
    return snapshot


def _diff_snapshots(base_path, before, after):
    """Compare two snapshots to find created, deleted, and modified files (Rust engine)."""
    return _rust_bridge.call('runcmd_diff_snapshots', {
        'before': {k: list(v) for k, v in before.items()},
        'before_complete': bool(getattr(before, 'complete', True)),
        'after': {k: list(v) for k, v in after.items()},
        'after_complete': bool(getattr(after, 'complete', True)),
    })


def _record_run_command_changes(base_path, changes, conv_id=None, task_id=None):
    """Record file changes detected by run_command for undo support.

    For deleted files, saves the original content so it can be recreated.
    For modified files, saves the original content for restoration.
    For created files, records them so they can be deleted on undo.
    """
    recorded = []
    fingerprint_byte_budget = [UNDO_BATCH_CONTENT_BYTES]
    for change in changes:
        action = change['change_type']
        if action not in ('created', 'deleted', 'modified'):
            continue
        original = None if action == 'created' else change.get('original_content')
        if _record_modification(
                base_path, 'run_command', change['rel_path'],
                original_content=original, conv_id=conv_id,
                task_id=task_id, action=action,
                fingerprint_byte_budget=fingerprint_byte_budget):
            recorded.append({'path': change['rel_path'], 'action': action})
    return recorded


# ═══════════════════════════════════════════════════════
#  Tool Implementation: run_command
# ═══════════════════════════════════════════════════════

# Stdin detection uses /proc/<pid>/syscall for definitive read(0,...) detection.
# Checked each iteration of the select() loop (~every 0.2s). No timing heuristics.


def _display_command(command):
    """Bounded single-line command echo for the result header (Rust engine)."""
    return _rust_bridge.call('runcmd_display_command', {'command': command or ''})


_injected_credentials = contextvars.ContextVar(
    'tofu_run_command_injected_credentials', default=None)


class _CredentialValues:
    """Exact values of injected vault credentials and their redaction markers (Rust-backed)."""

    def __init__(self, markers):
        self.markers = dict(markers)
        self.text_pairs = sorted(self.markers.items(), key=lambda pair: -len(pair[0]))
        self.byte_pairs = [(value.encode('utf-8'), marker.encode('utf-8'))
                           for value, marker in self.text_pairs]
        self._b64_pairs = [
            [base64.b64encode(v).decode('ascii'), base64.b64encode(m).decode('ascii')]
            for v, m in self.byte_pairs
        ]

    @classmethod
    def from_env(cls, credential_env):
        res = _rust_bridge.call('rc_credential_markers', {
            'credential_env': dict(credential_env or {}),
        }, sanitize=True)
        return cls(res['markers'])

    def __bool__(self):
        return bool(self.markers)

    def merged(self, other):
        return _CredentialValues({**other.markers, **self.markers})

    def redact(self, text):
        if not self.text_pairs or not text:
            return text
        return _rust_bridge.call('runcmd_redact_text', {
            'text': text,
            'pairs': [[v, m] for v, m in self.text_pairs],
        })

    def stream(self, *, text):
        return _RedactingStream(
            self.text_pairs if text else self._b64_pairs,
            '' if text else b'',
            is_text=text,
        )

    def redact_bytes(self, data):
        stream = self.stream(text=False)
        return stream.feed(data) + stream.flush()

    def redact_cut(self, head, tail):
        h_b64, t_b64 = _rust_bridge.call('runcmd_redact_cut_bytes', {
            'head_b64': base64.b64encode(head).decode('ascii'),
            'tail_b64': base64.b64encode(tail).decode('ascii'),
            'pairs_b64': self._b64_pairs,
        })
        return base64.b64decode(h_b64), base64.b64decode(t_b64)


def credential_redactor(credential_env):
    """Exact-value redactor for ``{ENV_VAR: value}``; None when it holds none."""
    values = _CredentialValues.from_env(credential_env)
    return values if values else None


def injected_credential_redactor():
    """Redactor for the vault values this context's command received, if any."""
    return _injected_credentials.get()


class _RedactingStream:
    """Exact-value redaction across the chunks of one output stream (Rust-backed)."""

    def __init__(self, pairs, empty, *, is_text=None):
        self._pairs = pairs
        self.pending = empty
        self._is_text = isinstance(empty, str) if is_text is None else is_text

    def feed(self, chunk):
        if self._is_text:
            emitted, self.pending = _rust_bridge.call('runcmd_redact_stream_text', {
                'pending': self.pending,
                'chunk': chunk,
                'pairs': [[v, m] for v, m in self._pairs],
            })
            return emitted
        e_b64, p_b64 = _rust_bridge.call('runcmd_redact_stream_bytes', {
            'pending_b64': base64.b64encode(self.pending).decode('ascii'),
            'chunk_b64': base64.b64encode(chunk).decode('ascii'),
            'pairs_b64': self._pairs,
        })
        self.pending = base64.b64decode(p_b64)
        return base64.b64decode(e_b64)

    def flush(self):
        rest, self.pending = self.pending, self.pending[:0]
        return rest


class _RedactedProgress:
    """``on_chunk`` adapter whose streamed progress carries no injected value."""

    def __init__(self, on_chunk, values):
        self._on_chunk = on_chunk
        self._values = values
        self._streams = {}

    def __call__(self, stream, text):
        redactor = self._streams.get(stream)
        if redactor is None:
            redactor = self._streams[stream] = self._values.stream(text=True)
        text = redactor.feed(text)
        if text:
            self._on_chunk(stream, text)

    def flush(self):
        for stream, redactor in self._streams.items():
            _safe_on_chunk(self._on_chunk, stream, redactor.flush())


class _CommandRedaction:
    """One run_command call's redaction of the vault values it injects.

    Activated at the injection seam with the exact resolved ``credential_env``:
    captures, formatted results, streamed progress and the returned text
    replace each value with ``[redacted credential: NAME]``. A recorded
    background wrapper keeps the values active in its worker's private
    context, because that worker rebuilds the result from the record files
    after this call returns.
    """

    def __init__(self):
        self.values = None
        self._token = None
        self._progress = None
        self._keep_for_record = False

    def activate(self, credential_env, command, on_chunk):
        values = _CredentialValues.from_env(credential_env)
        if not values:
            return on_chunk
        current = _injected_credentials.get()
        self.values = values if current is None else current.merged(values)
        self._token = _injected_credentials.set(self.values)
        try:
            self._keep_for_record = recorded_command_source(command) is not None
        except ValueError:
            self._keep_for_record = False  # execution refuses a changed wrapper
        if on_chunk is None:
            return None
        self._progress = _RedactedProgress(on_chunk, self.values)
        return self._progress

    def close(self):
        if self._progress is not None:
            self._progress.flush()
        if self._token is not None and not self._keep_for_record:
            _injected_credentials.reset(self._token)
        self._token = None

    def text(self, result):
        if self.values is None or not isinstance(result, str):
            return result
        return self.values.redact(result)


def _format_aborted_output(command, stdout, stderr, task, notices):
    """A whole-task abort result that names a system cause instead of the user.

    A server restart killed paused lanes' commands with ``aborted by user``,
    and each lane reported a Stop nobody gave (2026-11-06 14:10).
    """
    from lib.turn_verdict import system_abort_label
    cause = system_abort_label(task.get('_abort_reason') if task is not None else '')
    if cause:
        return _format_run_output(command, stdout, stderr, -1,
                                  interrupted_by=cause, notices=notices)
    return _format_run_output(command, stdout, stderr, -1, aborted=True, notices=notices)


def _format_run_output(command, stdout, stderr, exit_code, timed_out=False,
                       aborted=False, interrupted_by='', notices=()):
    """Format command output into the standard result text (Rust engine)."""
    injected = _injected_credentials.get()
    redact_pairs = [[v, m] for v, m in injected.text_pairs] if injected is not None else []
    return _rust_bridge.call('runcmd_format_output', {
        'command': command or '',
        'stdout': stdout or '',
        'stderr': stderr or '',
        'exit_code': int(exit_code),
        'timed_out': bool(timed_out),
        'aborted': bool(aborted),
        'interrupted_by': interrupted_by or '',
        'notices': [str(n) for n in notices],
        'max_output': MAX_COMMAND_OUTPUT,
        'redact_pairs': redact_pairs,
    })


def validate_command_cwd(base, command, *, roots=None):
    """Reject invalid local cwd without spawning or silently changing intent (Rust engine)."""
    if base and not os.path.isdir(base):
        registered = [
            [label, state['path'], os.path.abspath(state['path'])]
            for label, state in (roots or {}).items()
        ]
        return _rust_bridge.call('runcmd_format_invalid_cwd', {
            'base': base,
            'command': command,
            'abs_base': os.path.abspath(base),
            'registered': registered,
        })
    return None


def _network_probe_execution_source(command):
    """The complete HTTP-probe plan for the exact source this call executes."""
    if os.name != 'posix' or SHELL_PREFIX:
        return None
    from .command_network_probe import prepare_network_probe
    original = recorded_command_source(command)
    admitted = command if original is None else original
    planned = prepare_network_probe(admitted)
    if planned is None:
        return None
    if original is None:
        return planned
    # The trusted adapter already verified its exact wrapper. Only replace
    # one verbatim original body; drift/ambiguous embedding runs unchanged.
    if command.count(original) != 1:
        return None
    return command.replace(original, planned, 1)


# Log forensics join a command to its later log lines (file history, process
# records) through this line; a 120-char cut usually ended inside the
# redundant `cd <cwd> && ` prefix, so the command could not be identified.
def command_execution_source(command):
    """The text the runner executes for *command*: literal Git reads hardened.

    A recorded background wrapper is bound to exact bytes and never rewritten
    after binding, so the background adapter binds this text instead of the
    model's original. Both lanes then run identically.
    """
    if os.name == 'posix' and not SHELL_PREFIX:
        from .command_network_probe import prepare_file_transfers
        return prepare_file_transfers(harden_git_inspections(command))
    return command


def _with_command_execution_source(function):
    """Run the prepared execution text instead of the model's original command.

    Literal Git reads are hardened and curl/wget transfers prepared
    (``command_execution_source``) before the dispatcher's file-history
    snapshot and the runner see the command. A recorded background wrapper is
    already bound to prepared bytes and is never rewritten. Tool calls take no
    workspace lease (docs/runbooks/GIT_WORKSPACE_GUARD.md, "Tool calls take
    no workspace leases").
    """
    import functools

    @functools.wraps(function)
    def wrapped(base, command, *args, **kwargs):
        if command and command.strip() and recorded_command_source(command) is None:
            command = command_execution_source(command)
        return function(base, command, *args, **kwargs)

    return wrapped


@_with_command_execution_source
def tool_run_command(base, command, timeout=None, stdin_callback=None, task=None,
                     on_chunk=None, on_spawn=None,
                     credentials=None, on_grep_intercept=None,
                     runtime_context=None, environment_root=None,
                     env_overrides=None):
    """Execute a shell command with optional interactive stdin support.

    Args:
        base: Working directory for the command.
        command: Shell command string to execute.
        timeout: Timeout in seconds (0 = unlimited, None = auto-detect).
        stdin_callback: Optional callback ``fn(prompt_text) -> str`` that is
            called when the subprocess appears to be waiting for stdin input.
            The callback should block until the user provides input (or return
            None to send EOF).  If not provided, stdin is closed immediately
            (original non-interactive behavior).
        task: Optional task dict — when provided, the subprocess is killed
            if ``task['aborted']`` becomes True (cooperative abort).
        credentials: Vault entry-name array selected for this child only.
        on_chunk: Optional callback ``fn(stream, text)`` invoked for each
            output chunk as soon as it is read from the subprocess.  ``stream``
            is ``'stdout'`` or ``'stderr'``.  Used to forward output to the
            frontend as a streaming SSE ``tool_progress`` event so the user
            sees output incrementally instead of waiting for the command to
            finish.  Exceptions raised inside the callback are logged and
            swallowed — they must NOT abort the command.
        on_spawn: Optional callback ``fn(exec_start_ms, deadline_ms|None)``
            invoked ONCE, the instant the subprocess is actually spawned, with
            the EFFECTIVE budget — i.e. after the cross-DC multiplier and the
            ``MAX_COMMAND_TIMEOUT`` clamp have been applied. This is the only
            point at which the real deadline exists: the caller's requested
            ``timeout`` is NOT it (a DolphinFS path multiplies it ×3), and the
            round's ``tStart`` is NOT the start (a write-approval gate can sit
            minutes between announce and spawn). Both values are epoch
            MILLISECONDS so they compare directly against the browser's
            ``Date.now()``. ``deadline_ms`` is None when the command runs
            unbounded, which is the DEFAULT. Exceptions are logged and
            swallowed — telemetry must never abort the command.
        on_grep_intercept: Internal display-only callback
            ``fn(number_of_segments)`` invoked after filesystem grep segments
            have been rewritten to the runtime ``search_files`` engine. It is
            never written to stdout/stderr or the model-visible tool result.

    Vault values injected through ``credentials`` never reach the returned
    text, ``on_chunk`` progress or a background-command result
    (``_CommandRedaction``).
    """
    redaction = _CommandRedaction()
    try:
        result = _run_command_tool(
            base, command, timeout=timeout, stdin_callback=stdin_callback, task=task,
            on_chunk=on_chunk, on_spawn=on_spawn,
            credentials=credentials, on_grep_intercept=on_grep_intercept,
            runtime_context=runtime_context, environment_root=environment_root,
            env_overrides=env_overrides, redaction=redaction)
    finally:
        redaction.close()
        # A finished command may have installed a package (apt, uv, npm): the
        # refresh event of the environment-capability snapshot. The next tool
        # assembly (the next turn) re-probes; this turn's tools never change.
        from lib.tools.environment_capabilities import mark_environment_stale
        mark_environment_stale('run_command')
        # The shared tool cache's retention event; restricted principals use a
        # per-checkout cache that retires with its checkout.
        from lib.tools.tool_cache_retention import invokes_package_installer, schedule_prune
        if invokes_package_installer(command):
            from lib.project_mod.abs_path_guard import is_restricted
            # A managed checkout's installers wrote only its task-local caches;
            # the shared tool cache is not their retention owner.
            from lib.project_mod.task_spares import _scratch_path
            managed_checkout = bool(base) and _scratch_path(Path(base)) is not None
            if not is_restricted() and not managed_checkout:
                from lib.tools.process_environment import tool_cache_root
                schedule_prune(tool_cache_root())
    return redaction.text(result)


def _run_command_tool(base, command, *, timeout, stdin_callback, task, on_chunk,
                      on_spawn, credentials, on_grep_intercept,
                      runtime_context, environment_root, env_overrides,
                      redaction):
    """``tool_run_command`` body; ``redaction`` activates at the credential seam."""
    if not command or not command.strip():
        return 'Error: Empty command.'

    if ((runtime_context is not None and runtime_context.cancellation_requested)
            or (task is not None and task.get('aborted'))):
        return _format_run_output(
            command, '', '', -1, timed_out=False, aborted=True)

    if not base:
        base = os.path.expanduser('~')

    cwd_error = validate_command_cwd(base, command)
    if cwd_error:
        return cwd_error

    try:
        from lib.credentials_vault import resolve_run_command_env
        requested_credentials = [] if credentials is None else credentials
        strip_credential_vars, credential_env = resolve_run_command_env(
            requested_credentials)
    except (TypeError, ValueError) as e:
        logger.debug('[run_command] credential request rejected: %s', e)
        return f'Error: Credential request rejected: {e}'
    except Exception as e:
        logger.error('[run_command] credential resolution failed: %s', e)
        return 'Error: Credential request rejected: vault unavailable.'
    on_chunk = redaction.activate(credential_env, command, on_chunk)

    # ── Resolve timeout ──
    timeout = _rust_bridge.call('rc_resolve_timeout', {
        'timeout': timeout if isinstance(timeout, (int, float)) and not isinstance(timeout, bool) else None,
        'max_command_timeout': MAX_COMMAND_TIMEOUT,
    })

    if _is_dangerous_command(command):
        return 'Error: Command blocked for safety: matches dangerous pattern.'

    # Build the child environment once, before the delete guard reads it.
    # Besides avoiding duplicate policy work, this is the explicit seam where
    # command egress can select one direct/proxy route without mutating
    # process-global environment state. Only lightweight probes race;
    # ``exec_command`` is still spawned once.
    try:
        from lib.project_mod.git_command_scope import leading_cd_directory
        from lib.mcp.queue_policy import canonical_project_path
        child_env = _get_cmd_env(
            base, credential_env, strip_credential_vars, task=task,
            owner_user_id=(task or {}).get('_userId'),
            project_root=environment_root,
            project_path=canonical_project_path(task or {}),
            venv_start=leading_cd_directory(command, base) if base else None)
        if env_overrides:
            child_env.update({str(key): str(value)
                              for key, value in env_overrides.items()})
    except Exception as _env_e:
        logger.error(
            'run_command environment setup failed (cwd=%s): %s',
            base, _env_e, exc_info=True)
        return (f'$ {command}\n\n'
                f'Error starting command: {_env_e}\n'
                f'[exit code: -1]')

    # Catastrophic top-level deletion guard — refuse `rm /mnt`, `rm -rf /`,
    #   `rmdir /home`, etc. OUTRIGHT. These are never legitimate and are the
    #   exact failure mode that wiped shared paths during a benchmark run.
    #   Checked before the trash rewrite so a shallow target is never even
    #   moved to trash — it is rejected. Variables expand as in the child
    #   environment the command starts with, never this server's.
    from lib.project_mod.command_analysis import (
        _catastrophic_delete_detail, delete_refusal_message)
    _cat = _catastrophic_delete_detail(command, cwd=base, environment=child_env)
    if _cat is not None:
        logger.error('[run_command] BLOCKED catastrophic delete (reason=%s) %s', _cat[1],
                     command_log_fields(command, cwd=base, task=task,
                                        runtime_context=runtime_context))
        return 'Error: ' + delete_refusal_message(_cat)

    # Plan the direct-find budget before classifying an ancestor scan.  The
    # guard must judge the command that will actually execute: previously it
    # rejected ``find`` here, then (unreachably) added a native timeout much
    # later.  Keep the plan execution-side only so logs and the shell echo
    # still show the caller's original command.
    _scan_timeout_plan = None
    _scan_guard_source = command
    if (timeout is None
            and os.name == 'posix'
            and os.environ.get('TOFU_RUN_SCAN_SEGMENT_TIMEOUT', '1') != '0'):
        from lib.project_mod.grep_redirect import resolve_timeout_binary
        _timeout_binary = resolve_timeout_binary()
        if _timeout_binary:
            try:
                _scan_seconds = int(os.environ.get(
                    'TOFU_RUN_SCAN_SEGMENT_TIMEOUT_S', '40'))
            except (TypeError, ValueError) as _scan_timeout_e:
                logger.debug('[run_command] invalid scanner segment timeout: %s',
                             _scan_timeout_e)
                _scan_seconds = 40
            # Detect a direct find with pure parsing first.  Host-option
            # probing launches ``timeout --help`` and must not happen on a
            # command the outer resource guard will refuse before any spawn.
            # Both this plan and the guard read command text only, so a
            # find-shaped line in a heredoc body is neither bounded nor judged.
            _, _find_segments = _bound_scan_segments(
                command, _timeout_binary, _scan_seconds, ())
            if _find_segments:
                _timeout_args = _timeout_scan_wrapper_args(_timeout_binary)
                _scan_guard_source, _planned_bounded_scans = _bound_scan_segments(
                    command, _timeout_binary, _scan_seconds, _timeout_args)
                _scan_timeout_plan = (
                    _timeout_binary, _scan_seconds, _timeout_args)

    if timeout is None and os.environ.get('TOFU_RUN_SCAN_GUARD', '1') != '0':
        _scan = _unbounded_recursive_scan_target(_scan_guard_source, base)
        if _scan is not None:
            logger.warning('[run_command] BLOCKED unbounded recursive scan %s',
                           command_log_fields(command, cwd=base, task=task,
                                              runtime_context=runtime_context))
            return _rust_bridge.call('rc_format_scan_guard_refusal', {'scan_target': _scan})

    # Filesystem-grep TRANSPARENT RUNTIME REDIRECT. Planning only replaces
    #   the grep executable token (GNU fallback splice) or the whole grep
    #   argv (rg translation) with spawn-free equivalents; the search starts
    #   when the shell reaches that segment, so earlier writes, cd,
    #   substitutions, redirections, pipelines and &&/|| retain native shell
    #   ordering. When the call carries no explicit timeout the splice is
    #   wrapped in the host-probed coreutils ``timeout`` (exit 124), the
    #   same segment-budget contract direct ``find`` scans get.
    #   Stream filters (`ps aux | grep python`) are not intercepted.
    #   TOFU_RUN_GREP_GUARD=0 disables the layer; TOFU_GREP_REDIRECT=0
    #   reverts to refuse-always; TOFU_GREP_RG=0 forces the GNU splice.
    _grep_spliced = None
    if os.environ.get('TOFU_RUN_GREP_GUARD', '1') != '0':
        _plan = None
        if os.environ.get('TOFU_GREP_REDIRECT', '1') != '0':
            try:
                # An explicit caller timeout stays authoritative and
                # suppresses the segment wrap; otherwise the planner
                # applies the env deadline itself.
                _grep_timeout_wrap = False if timeout is not None else None
                _plan = plan_grep_redirect(
                    command, base, timeout_wrap=_grep_timeout_wrap)
            except Exception as _gr_e:
                logger.error('[run_command] grep redirect planning failed: %s',
                             _gr_e, exc_info=True)
                _plan = None
        if _plan is not None and _plan.rewritten is not None:
            logger.info('[run_command] spliced %d filesystem grep(s) '
                        '(backend=%s, planning %.3fs) %s', _plan.n_redirected,
                        _plan.backend or 'gnu', _plan.elapsed,
                        command_log_fields(command, cwd=base, task=task,
                                           runtime_context=runtime_context))
            _grep_spliced = _plan.rewritten
            if on_grep_intercept is not None:
                try:
                    on_grep_intercept(_plan.n_redirected)
                except Exception as _gr_cb_e:
                    logger.debug('[run_command] grep intercept callback failed: %s',
                                 _gr_cb_e)
        else:
            _gseg = (_plan.refused_segment if _plan is not None else None) \
                or _grep_filesystem_segment(command)
            if _gseg is not None:
                logger.warning('[run_command] BLOCKED filesystem grep (reason=%s) %s',
                               getattr(_plan, 'refusal_reason', None),
                               command_log_fields(command, cwd=base, task=task,
                                                  runtime_context=runtime_context))
                return _rust_bridge.call('rc_format_grep_guard_refusal', {
                    'gseg': _gseg,
                    'refusal_reason': _plan.refusal_reason if _plan is not None else None,
                })

    # Cross-DC timeout adjustment — multiply timeout for remote DolphinFS clusters
    try:
        from lib.cross_dc import get_timeout_multiplier
        multiplier = get_timeout_multiplier(base)
        if multiplier > 1.0 and timeout is not None:
            original_timeout = timeout
            timeout = int(timeout * multiplier)
            logger.info('[run_command] Cross-DC timeout adjustment: %ds → %ds (×%.0f) for %s',
                        original_timeout, timeout, multiplier, base)
    except Exception as e:
        logger.debug('[run_command] Cross-DC check skipped: %s', e)

    # Non-silent grep hardening: when the user runs a recursive `grep -r ...`
    #   in a non-pipeline form, inject `-I` (skip binary) and `--exclude-dir=`
    #   for each entry in IGNORE_DIRS so cross-DC FUSE mounts don't time out.
    #   Real grep still does the work — output format and regex flavor are
    #   unchanged. The injected flags appear in the `$ ...` echo so the change
    #   is visible. Skipped when the grep redirect already spliced this
    #   command: the splice carries its own guards and the echo must not
    #   claim flags the executed search does not use.
    # Disable with TOFU_RUN_HARDEN_GREP=0.
    hardened = command if (stdin_callback or _grep_spliced is not None) \
        else _maybe_harden_grep_command(command)
    if hardened != command:
        logger.info('[run_command] hardened grep %s → cmd_bytes=%d cmd_sha256=%s',
                    command_log_fields(command, cwd=base, task=task,
                                       runtime_context=runtime_context),
                    *command_identity(hardened))
        _safe_on_chunk(on_chunk, 'stderr',
                       '[run_command] auto-added grep flags for FUSE/binary safety\n')
        command = hardened

    # Scanner segment budget: direct `find` remains a real streaming
    #   command, but cannot wedge forever in a FUSE/NFS syscall loop. The
    #   timeout wraps only the find segment, so downstream sort/head/xargs
    #   keep normal pipe backpressure. A caller-provided run_command timeout
    #   is already authoritative and suppresses this internal budget.
    _exec_source = _grep_spliced if _grep_spliced is not None else command

    _probe_source = _network_probe_execution_source(command)
    if _probe_source is not None:
        # The complete probe plan; no replay or approval/display rewrite.
        # First-option -q prevents implicit curlrc from adding hidden writes.
        _exec_source = _probe_source
    if _scan_timeout_plan is not None:
        _timeout_binary, _scan_seconds, _timeout_args = _scan_timeout_plan
        _exec_source, _bounded_scans = _bound_scan_segments(
            _exec_source, _timeout_binary, _scan_seconds, _timeout_args)
        if _bounded_scans:
            logger.info('[run_command] bounded %d find segment(s) to %ds %s',
                        _bounded_scans, _scan_seconds,
                        command_log_fields(command, cwd=base, task=task,
                                           runtime_context=runtime_context))
            _safe_on_chunk(
                on_chunk, 'stderr',
                f'[run_command] find scan capped at {_scan_seconds}s '
                'to prevent network-filesystem stalls\n')

    # cp → parallel engine splice. A standalone cp segment inside a compound
    #   command is replaced by the owned parallel-copy helper (measured 2.9x
    #   on FUSE tree copies; rsync/tar-pipe measured SLOWER than plain cp).
    #   Only the provably-equivalent argv surface is rewritten — everything
    #   else keeps native cp byte-for-byte. A LONE cp command never reaches
    #   this: tools.py executes it in-process one layer up (zero spawn).
    #   Disable with TOFU_RUN_CP_FASTPATH=0.
    if os.environ.get('TOFU_RUN_CP_FASTPATH', '1') != '0':
        try:
            from lib.project_mod import copy_engine as _copy_engine
            _cp_spliced = _copy_engine.plan_cp_splice(_exec_source)
            if _cp_spliced is not None:
                logger.info('[run_command] routed cp segment(s) to the '
                            'parallel copy engine %s',
                            command_log_fields(command, cwd=base, task=task,
                                               runtime_context=runtime_context))
                _exec_source = _cp_spliced
        except Exception as _cp_e:
            logger.debug('[run_command] cp splice planning skipped: %s',
                         _cp_e)

    # rm → trash rewrite: ordinary deletes become recoverable (moved to a
    #   per-workspace .tofu_trash/ instead of unlinked). Applied to the
    #   EXECUTED command only — the displayed/logged `command` stays clean so
    #   the model sees its own `rm ...` echoed back, not the shim. Catastrophic
    #   deletes are already rejected above and never reach here. The grep
    #   redirect splice and scanner budget ride the same exec-side-only seam.
    exec_command = _maybe_wrap_rm_with_trash(_exec_source, base)

    if _probe_source is not None:
        # curl has environment-selected file sinks outside curlrc/argv too.
        # Explicit setup of these names does not qualify for the probe plan.
        for name in ('SSLKEYLOGFILE', 'QLOGDIR', 'CURL_MEMDEBUG'):
            child_env.pop(name, None)

    network_prepared = None
    network_env_baseline = dict(child_env)
    try:
        from lib.project_mod.network_command import (
            apply_network_environment,
            format_network_preflight_failure,
            prepare_network_command,
        )
        network_prepared = prepare_network_command(
            command, child_env, task=task, cwd=base)
        if network_prepared is not None and network_prepared.error:
            logger.warning(
                '[CommandNet] route unavailable target=%s routes=%s '
                'decision=%s',
                network_prepared.target.display_origin,
                network_prepared.attempted_route_ids,
                network_prepared.decision_reason)
            return format_network_preflight_failure(
                command, network_prepared)
        apply_network_environment(child_env, network_prepared)
        if network_prepared is not None and network_prepared.selected:
            route = network_prepared.route
            logger.info(
                '[CommandNet] selected route=%s mode=%s target=%s '
                'decision=%s probe_ms=%.0f',
                route.route_id, route.mode,
                network_prepared.target.display_origin,
                network_prepared.decision_reason,
                network_prepared.probe_ms)
            _safe_on_chunk(
                on_chunk, 'stderr',
                '[network] selected %s for %s (%s)\n'
                % (route.mode, network_prepared.target.display_origin,
                   network_prepared.decision_reason))
    except Exception as _network_e:
        # The network layer is an optimization/policy adapter, not a second
        # command authority. An internal planner fault preserves historical
        # inherited-environment execution and remains visible in operations.
        network_prepared = None
        child_env.clear()
        child_env.update(network_env_baseline)
        logger.warning(
            '[CommandNet] planning failed; using inherited route: %s',
            _network_e, exc_info=True)

    shell_prefix = SHELL_PREFIX
    full_command = f'{shell_prefix} {exec_command}' if shell_prefix else exec_command

    python_cache_activation = None
    if _looks_like_python_command(command):
        try:
            from lib.project_mod.python_bytecode_cache import (
                prepare_python_bytecode_cache,
            )
            python_cache_activation = prepare_python_bytecode_cache(
                command, base, task, child_env)
        except Exception as _cache_e:
            logger.debug('[python-cache] planning skipped: %s', _cache_e)

    # Portable sandbox (restricted/agent-run principals only). On a host
    #   that allows it this wraps the command in a real isolation backend
    #   (bwrap/podman); on a locked host it is a no-op here and containment
    #   comes from the HOME/TMPDIR jail + rm shim applied in _get_cmd_env.
    #   Local desktop/CLI callers are NOT restricted → completely unaffected.
    try:
        from lib.project_mod.abs_path_guard import is_restricted
        if is_restricted() and base:
            from lib.project_mod import portable_sandbox
            full_command = portable_sandbox.wrap_command(
                full_command,
                base,
                writable_cache_dir=(
                    python_cache_activation.namespace
                    if python_cache_activation is not None else None
                ),
            )
    except Exception as _sb_e:  # never let sandbox wiring break command exec
        logger.debug('[run_command] portable_sandbox.wrap skipped: %s', _sb_e)

    timeout_str = f'{timeout}s' if timeout else 'unlimited'
    logger.info('run_command: %s (timeout=%s, interactive=%s)',
                command_log_fields(command, cwd=base, task=task,
                                   runtime_context=runtime_context),
                timeout_str, bool(stdin_callback))

    def _finalize_command():
        if python_cache_activation is None:
            return
        try:
            from lib.project_mod.python_bytecode_cache import (
                release_python_bytecode_cache,
            )
            release_python_bytecode_cache(python_cache_activation)
        except Exception as _cache_e:
            logger.debug('[python-cache] release skipped: %s', _cache_e)

    def _finalize_network_output(result_text):
        if network_prepared is None:
            return result_text
        try:
            from lib.project_mod.network_command import finalize_network_command
            return finalize_network_command(network_prepared, result_text)
        except Exception as _network_e:
            logger.warning(
                '[CommandNet] outcome finalization failed: %s',
                _network_e, exc_info=True)
            return result_text

    from lib.project_mod.git_inspection_execution import (
        GitInspectionPreparationError, prepare_git_inspections,
    )
    preparation_finished = False
    try:
        # Source transformation is internal to execution. Approval, snapshots
        # and display stay bound to the command as written.
        with prepare_git_inspections(full_command, base,
                                     environment=child_env) as execution_full_command:
            preparation_finished = True
            if not stdin_callback:
                result_text = _run_command_simple(
                    command, execution_full_command, timeout, base, task=task,
                    on_chunk=on_chunk, on_spawn=on_spawn,
                    runtime_context=runtime_context, child_env=child_env,
                    credential_env=credential_env,
                    strip_credential_vars=strip_credential_vars)
            else:
                result_text = _run_command_interactive(
                    command, execution_full_command, timeout, base, stdin_callback,
                    on_chunk=on_chunk, task=task, on_spawn=on_spawn,
                    runtime_context=runtime_context, child_env=child_env,
                    credential_env=credential_env,
                    strip_credential_vars=strip_credential_vars)
            return _finalize_network_output(result_text)
    except (GitInspectionPreparationError, ValueError) as error:
        if preparation_finished:
            raise  # Exceptions in the executed body are never preparation refusals.
        # Git scope resolution signals ValueError. Nothing has run yet, so this
        # is a known no-effect refusal, never a possible side effect.
        raise CommandAdmissionRefusal(
            f'Error [git-inspection-preparation]: {error}. Command was not started.') from error
    finally:
        _finalize_command()


def _pop_cmd_interrupt(task, proc_pid=None):
    """Consume a pending PER-COMMAND interrupt request, if any (Rust)."""
    if not task:
        return None
    intr = task.get('_cmd_interrupt')
    if not intr:
        return None
    res = _rust_bridge.call('rc_pop_cmd_interrupt', {
        'intr': intr, 'proc_pid': proc_pid,
    }, sanitize=True)
    if res['action'] == 'void':
        task.pop('_cmd_interrupt', None)
        logger.debug('[run_command] voided stale _cmd_interrupt for pid=%s (current=%s)',
                     res.get('flag_pid'), proc_pid)
        return None
    if res['action'] == 'consume':
        task.pop('_cmd_interrupt', None)
        return res['label']
    return None


def _safe_on_spawn(on_spawn, timeout, *, deadline_epoch=None):
    """Invoke ``on_spawn(exec_start_ms, deadline_ms)``, swallowing any exception.

    Called at the ONE instant both facts are true: the subprocess exists, and
    ``timeout`` already carries the effective budget (post cross-DC multiplier,
    post clamp). ``deadline_ms`` is None for an unbounded command.

    Mirrors ``_safe_on_chunk``: the callback comes from the SSE layer, and a
    bug in event emission MUST NOT abort the subprocess.
    """
    if not on_spawn:
        return
    try:
        now_ms = time.time() * 1000.0
        deadline_ms = (now_ms + timeout * 1000.0) if timeout else None
        if deadline_epoch is not None:
            deadline_ms = min(deadline_ms, deadline_epoch * 1000.0) if deadline_ms else deadline_epoch * 1000.0
        on_spawn(now_ms, deadline_ms)
    except Exception as e:
        logger.debug('[run_command] on_spawn callback raised: %s', e)


def _safe_on_chunk(on_chunk, stream, text):
    """Invoke an on_chunk callback, swallowing any exception.

    The callback is user-supplied (comes from the SSE layer).  A bug in the
    frontend-event emission MUST NOT abort the subprocess.

    Also the LIVENESS heartbeat for long commands. Both run loops funnel every
    output chunk through here, so it is the one place that proves "this
    subprocess is still producing" — the signal a swarm sub-agent has no other
    way to emit while blocked inside a tool (measured: a ``pytest`` child ran
    >1h and the agent looked silent the whole time). The heartbeat is a no-op
    outside a swarm, and deliberately sits ABOVE the ``on_chunk`` guard below:
    output proves life whether or not anyone subscribed to it.
    """
    if text:
        try:
            from lib.swarm.liveness import notify_tool_progress
            notify_tool_progress('subprocess_output')
        except Exception as e:
            logger.debug('[run_command] liveness heartbeat skipped: %s', e)
    if not on_chunk or not text:
        return
    try:
        on_chunk(stream, text)
    except Exception as e:
        logger.debug('[run_command] on_chunk callback raised: %s', e)


class _BoundedCommandStream:
    """Bound subprocess capture while the full stream flows through on_chunk."""

    def __init__(self, limit=MAX_COMMAND_OUTPUT):
        self.limit = max(1, int(limit))
        self.head_limit = self.limit * 3 // 4
        self.tail_limit = max(1, self.limit - self.head_limit)
        self.head = bytearray()
        self.tail = bytearray()
        self.total = 0
        # Redacted before capture, so the head/tail cut never splits a value.
        injected = _injected_credentials.get()
        self._redaction = injected.stream(text=False) if injected is not None else None

    def append(self, chunk):
        data = bytes(chunk or b'')
        if self._redaction is not None:
            data = self._redaction.feed(data)
        if not data:
            return
        self.total += len(data)
        room = self.head_limit - len(self.head)
        if room > 0:
            self.head.extend(data[:room])
            data = data[room:]
        if data:
            self.tail.extend(data)
            if len(self.tail) > self.tail_limit:
                del self.tail[:-self.tail_limit]

    def render(self):
        # A held-back tail is no complete value; it ends the capture so far.
        pending = self._redaction.pending if self._redaction is not None else b''
        if self.total <= self.limit:
            return bytes(self.head + self.tail) + pending
        marker = (
            f'\n\n… [stream capture truncated: {self.total:,} bytes total] …\n\n'
        ).encode('utf-8')
        return bytes(self.head) + marker + bytes(self.tail) + pending


def run_command_process(argv, *, command, timeout, base, task=None,
                        on_chunk=None, on_spawn=None, runtime_context=None,
                        child_env, namespace_supervisor=False, deadline_epoch=None, process_guard=None, extra_pass_fds=()):
    """Run trusted structured launch arguments through the command lifecycle.

    Internal adapters own argv/environment admission. This port never parses
    argv as a host shell or retries a failed launch with the display command.
    It shares bounded output, Stop, command interruption, timeout and settlement
    with ordinary project commands; it grants no project write publication.
    """
    if (not isinstance(argv, (tuple, list)) or not argv
            or not all(isinstance(arg, str) and '\0' not in arg for arg in argv)
            or not os.path.isabs(argv[0])):
        raise ValueError('process launch requires absolute structured arguments')
    if process_guard is not None and not callable(process_guard):
        raise ValueError('process guard must be callable')
    if (not isinstance(extra_pass_fds, (tuple,list)) or any(type(fd) is not int or fd < 3 for fd in extra_pass_fds)):
        raise ValueError('borrowed process descriptors must be integer FDs above standard streams')
    if extra_pass_fds and os.name != 'posix':
        raise ValueError('borrowed process descriptors require POSIX')
    for fd in extra_pass_fds: os.fstat(fd)
    return _run_command_simple(
        command, '', timeout, base, task=task, on_chunk=on_chunk,
        on_spawn=on_spawn, runtime_context=runtime_context, child_env=child_env,
        process_argv=tuple(argv), namespace_supervisor=namespace_supervisor,
        deadline_epoch=deadline_epoch, process_guard=process_guard, extra_pass_fds=tuple(extra_pass_fds))


def _run_command_simple(command, full_command, timeout, base, task=None, on_chunk=None,
                        on_spawn=None, runtime_context=None, child_env=None,
                        credential_env=None,
                        strip_credential_vars=None, process_argv=None,
                        namespace_supervisor=False, deadline_epoch=None, process_guard=None, extra_pass_fds=()):
    """Execute command with abort-awareness + incremental output streaming.

    Reads stdout/stderr in non-blocking 64 KB chunks using ``safe_select_pipes``
    (same primitive as the interactive path).  Each chunk is appended to the
    accumulator AND forwarded to ``on_chunk(stream, text)`` if provided, so
    callers can stream output to the frontend as it arrives instead of
    waiting for the command to finish.

    When *task* is provided, the subprocess PID is published through this
    command's view of the task (``foreground_command_slots``) so Stop, the
    interrupt route and the stall watchdog reach exactly this command while
    sibling commands of the same round run.  The loop checks
    ``task['aborted']`` on every tick (~0.2s) and terminates if set.
    """
    from lib.compat import get_command_shell_args, safe_select_pipes, set_pipe_nonblocking
    from lib.tools.process_environment import validate_environment
    task = command_task_view(task)
    if ((task is not None and task.get('aborted')) or (runtime_context is not None
            and runtime_context.cancellation_requested)):
        return _format_run_output(command, '', '', -1, aborted=True)
    if deadline_epoch is not None and time.time() >= deadline_epoch:
        return _format_run_output(command, '', '', -1, timed_out=True)
    from .workspace_lease import workspace_lease_fds
    # Tool calls hold no workspace lease. An internal lease holder's child
    # inherits the descriptors, so its exclusion lasts until the group exits.
    inherited_lease_fds = workspace_lease_fds()
    has_workspace_leases = bool(inherited_lease_fds)
    try:
        command_environment = without_automatic_git_maintenance(validate_environment(
            child_env if child_env is not None else _get_cmd_env(
                base, credential_env, strip_credential_vars, task=task,
                owner_user_id=(task or {}).get('_userId'))))
        proc = subprocess.Popen(
            work_process_argv(process_argv if process_argv is not None
                              else get_command_shell_args(full_command)),
            **({'pass_fds': tuple(dict.fromkeys((*inherited_lease_fds, *extra_pass_fds)))} if os.name == 'posix' else {}),
            shell=False,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            stdin=subprocess.DEVNULL,
            text=False,  # binary mode for non-blocking I/O
            cwd=base,
            env=command_environment,
            start_new_session=True,  # own process group for clean kill
        )
    except (FileNotFoundError, NotADirectoryError) as e:
        logger.warning('run_command: cannot start (cwd=%s): %s', base, e)
        return (f'$ {command}\n\n'
                f'Error starting command: {e}\n'
                f'[exit code: -1]')
    except Exception as e:
        logger.error('run_command Popen error (cwd=%s): %s', base, e, exc_info=True)
        return (f'$ {command}\n\n'
                f'Error starting command: {e}\n'
                f'[exit code: -1]')

    if os.name == 'posix':
        # start_new_session=True establishes this identity even if the leader
        # exits before cancellation reaches cleanup; descendants retain it.
        proc._tofu_owned_pgid = proc.pid

        proc._tofu_inherited_workspace_lease = has_workspace_leases
        # Released only after retirement/exit; boot retires what a dead
        # server left behind (crash, hard deadline, execv restart).
        proc._tofu_foreground_record = record_foreground_command(
            proc, task=task, runtime_context=runtime_context, command=command)
    # Register the process before invoking callbacks. A callback may publish or
    # persist live state; during that work Stop must already have a PID/PGID it
    # can signal.
    if task is not None:
        task['_subprocess_pid'] = proc.pid
        task['_subprocess_pgid'] = getattr(proc, '_tofu_owned_pgid', None)

    if process_guard is not None:
        try:
            process_guard(proc)
        except Exception as exc:
            guard_notices = _retire_command_group(proc, namespace_supervisor=namespace_supervisor)
            release_foreground_command(getattr(proc, '_tofu_foreground_record', None))
            for stream in (proc.stdout, proc.stderr):
                if stream is not None: stream.close()
            if task is not None and task.get('_subprocess_pid') == proc.pid:
                task.pop('_subprocess_pid', None);task.pop('_subprocess_pgid', None)
            return _format_run_output(command, '',
                f'Process guard failed after allocation: {type(exc).__name__}', -1,
                notices=guard_notices)

    # Spawn clock — the subprocess now EXISTS and `timeout` already holds the
    # effective budget, so this is the earliest and only point at which a
    # truthful deadline can be published.
    _safe_on_spawn(on_spawn, timeout, deadline_epoch=deadline_epoch)

    # Set stdout/stderr to non-blocking.  On platforms where this fails

    unregister_cancel = None
    # (Windows), safe_select_pipes degrades to short-timeout polling.
    nonblocking_ok = all(
        set_pipe_nonblocking(fd) for fd in (proc.stdout, proc.stderr)
    )
    if not nonblocking_ok:
        logger.debug('run_command: non-blocking pipe setup failed — using polling I/O')

    stdout_chunks = _BoundedCommandStream()
    stderr_chunks = _BoundedCommandStream()
    start_time = time.monotonic()
    timed_out = False
    aborted = False
    interrupted_by = ''
    group_notices = []

    def _drain_after_kill():
        """Best-effort tail drain after a kill — grab whatever was already
        buffered in the pipe before SIGTERM landed."""
        for fd, bucket, sname in (
            (proc.stdout, stdout_chunks, 'stdout'),
            (proc.stderr, stderr_chunks, 'stderr'),
        ):
            try:
                rest = fd.read()
            except (BlockingIOError, OSError, ValueError) as _e_audit:
                logger.debug('[tools] _drain_after_kill caught %s: %s', type(_e_audit).__name__, _e_audit)
                rest = None
            if rest:
                bucket.append(rest)
                _safe_on_chunk(on_chunk, sname,
                               rest.decode('utf-8', errors='replace'))

    try:
        if runtime_context is not None:
            unregister_cancel = runtime_context.register_cancel_callback(
                lambda: _signal_process_tree_termination(
                    proc, namespace_supervisor=namespace_supervisor))
        open_pipes = [proc.stdout, proc.stderr]
        while True:
            # ── timeout ──
            elapsed = time.monotonic() - start_time
            if ((timeout is not None and elapsed >= timeout)
                    or (deadline_epoch is not None and time.time() >= deadline_epoch)):
                logger.info('run_command timed out after %ss — killing PID %d',
                            timeout, proc.pid)
                group_notices += _retire_command_group(
                    proc, namespace_supervisor=namespace_supervisor)
                _drain_after_kill()
                timed_out = True
                break

            # ── abort ──
            if ((task and task.get('aborted')) or (runtime_context is not None
                    and runtime_context.cancellation_requested)):
                logger.info('[run_command] Task aborted — killing subprocess PID %d %s',
                            proc.pid, command_log_fields(command, cwd=base, task=task,
                                                         runtime_context=runtime_context))
                group_notices += _retire_command_group(
                    proc, namespace_supervisor=namespace_supervisor)
                _drain_after_kill()
                aborted = True
                break

            # ── per-command interrupt (user button / stall watchdog) ──
            #   Unlike abort this does NOT touch task['aborted']: the partial
            #   result goes back to the model and the turn CONTINUES.
            _intr_by = _pop_cmd_interrupt(task, proc.pid)
            if _intr_by:
                logger.info('[run_command] Command interrupted (%s) — killing '
                            'subprocess PID %d %s',
                            _intr_by[:60], proc.pid,
                            command_log_fields(command, cwd=base, task=task,
                                               runtime_context=runtime_context))
                group_notices += _retire_command_group(
                    proc, namespace_supervisor=namespace_supervisor)
                _drain_after_kill()
                interrupted_by = _intr_by
                break

            retcode = proc.poll()

            # ── drain available output ──
            got_output = False
            try:
                readable = safe_select_pipes(open_pipes, timeout=0.2)
            except (ValueError, OSError) as _e_audit:
                logger.debug('[tools] _run_command_simple caught %s: %s', type(_e_audit).__name__, _e_audit)
                readable = []

            for fd in readable:
                try:
                    chunk = fd.read(65536)
                except (BlockingIOError, OSError) as _e_audit:
                    logger.debug('[tools] _run_command_simple caught %s: %s', type(_e_audit).__name__, _e_audit)
                    chunk = None
                if chunk == b'':
                    open_pipes.remove(fd)  # End-of-file: no writer remains to wait for.
                if chunk:
                    got_output = True
                    if task is not None:
                        task.note_output()
                    if fd is proc.stdout:
                        stdout_chunks.append(chunk)
                        _safe_on_chunk(on_chunk, 'stdout',
                                       chunk.decode('utf-8', errors='replace'))
                    else:
                        stderr_chunks.append(chunk)
                        _safe_on_chunk(on_chunk, 'stderr',
                                       chunk.decode('utf-8', errors='replace'))

            # ── exit condition: process ended and no more buffered data ──
            if retcode is not None and not got_output and getattr(proc, '_tofu_inherited_workspace_lease', False):
                from lib.project_mod.process_group import group_has_live_members
                if group_has_live_members(proc._tofu_owned_pgid):
                    time.sleep(0.02)  # Pipes may already be EOF; avoid a hot observation loop.
                    continue  # The lease holder's child group still inherits its descriptors.
            if retcode is not None and not got_output:
                # Retire leftovers before the final drain, which then also
                # keeps whatever they wrote while handling SIGTERM.
                group_notices += _retire_lingering_group(proc)
                for fd, bucket, sname in (
                    (proc.stdout, stdout_chunks, 'stdout'),
                    (proc.stderr, stderr_chunks, 'stderr'),
                ):
                    try:
                        rest = fd.read()
                    except (BlockingIOError, OSError) as _e_audit:
                        logger.debug('[tools] _run_command_simple caught %s: %s', type(_e_audit).__name__, _e_audit)
                        rest = None
                    if rest:
                        bucket.append(rest)
                        _safe_on_chunk(on_chunk, sname,
                                       rest.decode('utf-8', errors='replace'))
                break
    except Exception as e:
        logger.error('run_command loop error: %s', e, exc_info=True)
        try:
            group_notices += _retire_command_group(
                proc, namespace_supervisor=namespace_supervisor)
        except Exception as ke:
            logger.debug('run_command: _kill_process_tree during cleanup failed: %s', ke)
        else:
            release_foreground_command(getattr(proc, '_tofu_foreground_record', None))
        # Clean up task ref
        if task is not None:
            task.pop('_subprocess_pid', None)
            task.pop('_subprocess_pgid', None)
        return (f'$ {command}\n\n'
                f'Error executing command: {e}\n'
                + ''.join(f'[{notice}]\n' for notice in group_notices)
                + '[exit code: -1]')
    finally:
        for fd in (proc.stdout, proc.stderr):
            try:
                fd.close()
            except (OSError, AttributeError) as _e_audit:
                logger.debug('[tools] _run_command_simple caught %s: %s', type(_e_audit).__name__, _e_audit)
                pass

        if unregister_cancel is not None:
            unregister_cancel()
    # Clean up task ref
    if task is not None:
        task.pop('_subprocess_pid', None)
        task.pop('_subprocess_pgid', None)

    release_foreground_command(getattr(proc, '_tofu_foreground_record', None))
    stdout = stdout_chunks.render().decode('utf-8', errors='replace')
    stderr = stderr_chunks.render().decode('utf-8', errors='replace')

    if interrupted_by:
        return _format_run_output(command, stdout, stderr, -1,
                                  interrupted_by=interrupted_by, notices=group_notices)
    if timed_out:
        return _format_run_output(command, stdout, stderr, -1, timed_out=True,
                                  notices=group_notices)
    if aborted:
        return _format_aborted_output(command, stdout, stderr, task, group_notices)

    logger.info('run_command done: exit=%d, stdout=%dch, stderr=%dch',
                proc.returncode, len(stdout), len(stderr))
    from lib.project_mod.toolchains import missing_toolchain_notices
    return _format_run_output(command, stdout, stderr, proc.returncode,
                              notices=group_notices + missing_toolchain_notices(
                                  command_environment, proc.returncode))


def _signal_namespace_child(proc):
    """Kill the supervised namespace init through a race-safe host pidfd.

    The trusted launch is prlimit -> unshare --fork, with one direct namespace
    child. Killing that init also kills detached namespace descendants. Leave
    unshare alive to wait/reap it; a process-group signal would kill the waiter.
    """
    import signal
    from rootless_vm.pidfd import open_process, send_signal

    if proc.poll() is not None:
        return False
    try:
        with open(f'/proc/{proc.pid}/task/{proc.pid}/children', encoding='ascii') as handle:
            children = handle.read().split()
        if len(children) != 1:
            return False
        child = int(children[0])
        descriptor = open_process(child)
        try:
            # Recheck ancestry after acquiring the stable handle. Never signal
            # a recycled PID or an unrelated process supplied by guest output.
            with open(f'/proc/{proc.pid}/task/{proc.pid}/children', encoding='ascii') as handle:
                if str(child) not in handle.read().split():
                    return False
            send_signal(descriptor, signal.SIGKILL)
            return True
        finally:
            os.close(descriptor)
    except (OSError, ValueError):
        return False


def _signal_process_tree_termination(proc, *, namespace_supervisor=False):
    """Request process-group termination without waiting on the caller thread."""
    import signal

    if proc.poll() is not None:
        return
    if namespace_supervisor:
        # A cancel racing namespace bootstrap remains visible to the read loop.
        # Do not kill the supervising waiter before it can reap its child.
        _signal_namespace_child(proc)
        return
    try:
        pgid = os.getpgid(proc.pid)
        # Signal the groups the command's descendants created first: once the
        # shell exits, its children are re-parented and can no longer be found.
        for group in _escaped_descendant_groups(proc, pgid):
            try:
                os.killpg(group, signal.SIGTERM)
            except OSError:
                pass  # Exited; retirement awaits whatever remains.
        os.killpg(pgid, signal.SIGTERM)
    except OSError:
        try:
            proc.terminate()
        except OSError:
            pass


def _escaped_descendant_groups(proc, pgid) -> tuple[int, ...]:
    """Groups the command's descendants created outside ``pgid``, remembered on ``proc``.

    Discovery stops once the leader is reaped, since its PID may then name
    another process; groups found earlier (the cancel callback's TERM) stay
    known to the retirement that follows. A failed discovery is logged and
    never prevents retiring the owned group.
    """
    known = getattr(proc, '_tofu_escaped_pgids', ())
    if os.name != 'posix' or proc.returncode is not None:
        return known
    from lib.project_mod.process_group import (
        ProcessGroupRetirementError, escaped_descendant_groups,
    )
    try:
        found = escaped_descendant_groups(proc.pid, pgid)
    except (OSError, ProcessGroupRetirementError) as error:
        logger.warning('[run_command] escaped-group discovery failed for pgid=%s: %s',
                       pgid, error)
        return known
    groups = tuple(dict.fromkeys((*known, *found)))
    proc._tofu_escaped_pgids = groups
    return groups


def _kill_process_tree(proc, *, namespace_supervisor=False):
    """Retire the owned group and inherited resources, not merely its leader."""
    guard = getattr(proc, '_file_read_cleanup', None)
    if callable(guard) and not namespace_supervisor:
        try:
            guard(proc)
            # A settled tracer/leader is not proof inherited group FDs closed.
        except Exception as exc:
            logger.warning('File-read tracer cleanup failed: %s', type(exc).__name__)
    pid = proc.pid
    if namespace_supervisor:
        deadline = time.monotonic() + 3
        while proc.poll() is None and time.monotonic() < deadline:
            if _signal_namespace_child(proc):
                try:
                    proc.wait(timeout=3)
                    return
                except subprocess.TimeoutExpired:
                    break
            time.sleep(0.02)
    if os.name == 'posix':
        from lib.project_mod.process_group import retire_process_group
        pgid = getattr(proc, '_tofu_owned_pgid', None)
        if pgid is None:
            try:
                pgid = os.getpgid(pid)
            except ProcessLookupError:
                proc.wait(timeout=2)
                return  # Unregistered direct caller has no surviving group witness.
        escaped = _escaped_descendant_groups(proc, pgid)
        retire_process_group(pgid, wait_leader=lambda seconds: proc.wait(timeout=seconds),
                             escaped_groups=escaped)
        logger.info('[run_command] Retired process group pgid=%d (pid=%d, escaped groups=%s)',
                    pgid, pid, list(escaped))
        return
    # Windows lacks POSIX groups; keep its direct-child compatibility boundary.
    if proc.poll() is None:
        proc.kill()
    proc.wait(timeout=2)


# A command's result carries typed warnings about its own process group. They
# sit before the terminal status lines, which every result parser end-anchors.
GROUP_LINGERING_STOPPED = 'process-group-lingering-stopped'
GROUP_RETIREMENT_INCOMPLETE = 'process-group-retirement-incomplete'
_GROUP_WARNING_LINE = _re.compile(r'\n\[(warning process-group-[a-z-]+: [^\n]*)\]$')
_TERMINAL_TRAILER = _re.compile(
    r'(?:\n\[Command (?:timed out|aborted by user|interrupted by [^\n]+)\])?'
    r'\n\[exit code: -?[0-9]{1,10}\]\s*$')


def split_group_warnings(result: str) -> tuple[str, list[str]]:
    """Detach the process-group warnings that precede a result's terminal trailer."""
    trailer = _TERMINAL_TRAILER.search(result or '')
    if trailer is None:
        return result, []
    body, warnings = result[:trailer.start()], []
    while (match := _GROUP_WARNING_LINE.search(body)):
        warnings.insert(0, match.group(1))
        body = body[:match.start()]
    return body + result[trailer.start():], warnings


def _retirement_incomplete(proc, pgid, error) -> str:
    """Keep the group's record for the boot sweep and say what is still alive."""
    # The record file stays on disk: this call no longer releases it.
    proc._tofu_foreground_record = None
    logger.warning('[run_command] process group pgid=%s not quiescent after '
                   'SIGTERM/SIGKILL; result kept, record retained: %s', pgid, error)
    return (f'warning {GROUP_RETIREMENT_INCOMPLETE}: processes of this command\'s '
            f'process group {pgid} were still running after SIGTERM and SIGKILL, '
            'for example blocked in uninterruptible I/O on a network filesystem. '
            'The result above is unchanged. They exit when that wait ends and stay '
            f'recorded for retirement; list them with `pgrep -a -g {pgid}` before '
            'relying on files they hold.')


def _retire_command_group(proc, *, namespace_supervisor=False) -> list[str]:
    """Kill and retire the command's group without replacing its decided outcome.

    Output, exit status, timeout, interrupt and Stop are settled before this
    runs. A group that is not yet quiescent (a member in an uninterruptible
    wait outlives SIGKILL) becomes a typed warning on that result.
    """
    from lib.project_mod.process_group import ProcessGroupRetirementError
    try:
        _kill_process_tree(proc, namespace_supervisor=namespace_supervisor)
    except (ProcessGroupRetirementError, subprocess.TimeoutExpired, OSError) as error:
        return [_retirement_incomplete(
            proc, getattr(proc, '_tofu_owned_pgid', None) or proc.pid, error)]
    return []


def _retire_lingering_group(proc) -> list[str]:
    """Stop what an exited command left running in its own process group.

    The reaped leader cannot be waited on, so members get the TERM grace
    period by group observation before KILL. Detached work has its own
    owners (``background=true``, ``setsid``); a group member left behind
    would otherwise run unrecorded once this call settles.
    """
    pgid = getattr(proc, '_tofu_owned_pgid', None)
    if pgid is None:
        return []
    from lib.project_mod.process_group import (
        ProcessGroupRetirementError, group_has_live_members, retire_process_group,
    )
    try:
        if not group_has_live_members(pgid):
            return []
        retire_process_group(pgid)
    except (ProcessGroupRetirementError, OSError) as error:
        return [_retirement_incomplete(proc, pgid, error)]
    logger.warning('[run_command] stopped processes left running in pgid=%d '
                   'after its leader exited', pgid)
    return [f'warning {GROUP_LINGERING_STOPPED}: the command exited but left '
            'processes running in its process group; they were stopped '
            '(SIGTERM, then SIGKILL). Start long-lived processes with '
            'run_command background=true.']


# ─────────────────────────────────────────────────────────────────────────
# Non-silent `grep -r` hardening for run_command
# ─────────────────────────────────────────────────────────────────────────
# Real grep is kept (no rewrite to rg).  We only inject flags the user did
# not already pass:
#   -I                       — skip binary files
#   --exclude-dir=<name>     — one per IGNORE_DIRS entry (mirrors search_files)
#   --color=never            — keeps output stable for downstream pipes
# Activated only when:
#   - the command's first token is a bare grep family binary (grep / egrep /
#     fgrep, with optional path prefix like /usr/bin/grep)
#   - the user passed `-r` / `-R` / `--recursive` (non-recursive grep doesn't
#     suffer from the FUSE timeout problem and the injected exclude-dir flags
#     would be useless)
#   - the command contains no unquoted shell metachars that imply a pipeline
#     (`|`, `;`, `&`, `<`, `>`, backtick, `$(`) — we never modify pipelines.
#   - its command text (command_analysis.command_rewrite_text) is exactly one
#     command: a comment's words are never read as grep flags.
#   - shlex.split parses cleanly — malformed quoting bails to no-op.
# Kill switch: TOFU_RUN_HARDEN_GREP=0.

_GREP_HARDEN_BINARIES = frozenset({'grep', 'egrep', 'fgrep'})


def _maybe_harden_grep_command(command):
    """Return a possibly-augmented copy of ``command`` for grep -r invocations (Rust engine)."""
    if os.environ.get('TOFU_RUN_HARDEN_GREP', '1') == '0' or not command:
        return command
    return _rust_bridge.call('runcmd_harden_grep', {
        'command': command,
        'ignore_dirs': list(IGNORE_DIRS),
    })


# Commands that read stdin as a data source (piped input) rather than for
# interactive prompting.  When these are detected as "reading stdin", it's
# almost always a false positive — they inherited our stdin pipe and are
# treating it as a data stream (e.g. `rg` reads stdin when it's not a tty).
_NON_INTERACTIVE_COMMANDS = frozenset({
    'rg', 'grep', 'egrep', 'fgrep', 'ag', 'ack',
    'sort', 'uniq', 'wc', 'head', 'tail', 'cat', 'tac', 'rev',
    'awk', 'gawk', 'mawk', 'sed', 'tr', 'cut', 'paste', 'join',
    'xargs', 'tee', 'comm', 'diff', 'patch',
    'jq', 'yq', 'csvtool', 'column',
    'md5sum', 'sha256sum', 'sha1sum', 'base64',
    'less', 'more', 'bat', 'hexdump', 'xxd', 'od',
    'perl', 'ruby',  # often used as one-liners in pipes
})


# Sentinel returned when only non-interactive commands are reading stdin.
# The caller should close stdin (send EOF) so they can proceed.
_STDIN_NON_INTERACTIVE = 'non_interactive'


def _is_any_child_reading_stdin(parent_pid, stdin_pipe_ino, *, stop_event=None):
    """Check if any descendant of *parent_pid* is blocked in read(2) on our stdin pipe (Rust)."""
    from lib.compat import HAS_PROCFS
    if not HAS_PROCFS or (stop_event is not None and stop_event.is_set()):
        return None
    try:
        pids_to_check = _collect_descendants(parent_pid)
    except OSError as e:
        logger.debug('[StdinDetect] _collect_descendants failed: %s', e)
        return None
    if stop_event is not None and stop_event.is_set():
        return None
    res = _rust_bridge.call('rc_is_child_reading_stdin', {
        'pids': [int(p) for p in pids_to_check],
        'stdin_pipe_ino': int(stdin_pipe_ino),
        'non_interactive': list(_NON_INTERACTIVE_COMMANDS),
    })
    if stop_event is not None and stop_event.is_set():
        return None
    if res['kind'] == 'interactive':
        return (int(res['pid']), res['comm'])
    if res['kind'] == 'non_interactive':
        return _STDIN_NON_INTERACTIVE
    return None


def _collect_descendants(parent_pid):
    """Return *parent_pid* followed by its descendants (children, grandchildren, …).

    Discovery reads only the command's own subtree through the kernel's
    per-thread child lists (``process_group.descendant_pids``), so a probe
    tick costs in proportion to the command's processes, not the host's.

    **Linux-only**: requires /proc filesystem. On macOS/Windows, returns
    only the parent PID (no descendant walking).
    """
    from lib.compat import HAS_PROCFS
    if not HAS_PROCFS:
        return [parent_pid]
    from lib.project_mod.process_group import descendant_pids
    return [parent_pid, *descendant_pids(parent_pid)]


def _run_command_interactive(command, full_command, timeout, base, stdin_callback,
                              on_chunk=None, task=None, on_spawn=None,
                              runtime_context=None, child_env=None,
                              credential_env=None,
                              strip_credential_vars=None):
    """Popen-based execution with stdin detection and interactive input.

    When *task* is provided, the subprocess PID/PGID is stored on the task
    dict (so the abort handler can SIGTERM it directly) and the loop checks
    ``task['aborted']`` every tick — mirroring ``_run_command_simple``. Without
    this the interactive path was NOT cooperatively abort-aware: a Stop while a
    long command ran left an unkillable subprocess and a tool round stuck in
    "Running…".


    Uses non-blocking I/O on stdout/stderr.  On Linux, periodically checks
    ``/proc/<pid>/syscall`` to definitively detect when a child process
    is blocked reading from our stdin pipe.  On macOS/Windows, stdin
    detection is disabled (commands run non-interactively).
    """
    from lib.compat import get_command_shell_args, set_pipe_nonblocking
    from lib.tools.process_environment import validate_environment
    from .workspace_lease import workspace_lease_fds
    task = command_task_view(task)
    # Tool calls hold no workspace lease. An internal lease holder's child
    # inherits the descriptors, so its exclusion lasts until the group exits.
    inherited_lease_fds = workspace_lease_fds()
    has_workspace_leases = bool(inherited_lease_fds)
    try:
        command_environment = without_automatic_git_maintenance(validate_environment(
            child_env if child_env is not None else _get_cmd_env(
                base, credential_env, strip_credential_vars, task=task,
                owner_user_id=(task or {}).get('_userId'))))
        proc = subprocess.Popen(
            work_process_argv(get_command_shell_args(full_command)),
            **({'pass_fds': inherited_lease_fds} if os.name == 'posix' else {}),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            cwd=base,
            env=command_environment,
            text=False,  # binary mode for non-blocking I/O
            start_new_session=True,  # own process group for clean kill
        )
    except (FileNotFoundError, NotADirectoryError) as e:
        # Bad cwd / missing shell binary — user-error, not a bug. Keep log
        # concise (no traceback) so error.log isn't flooded when callers
        # pass a non-existent project path.
        logger.warning('run_command: cannot start (cwd=%s): %s', base, e)
        return (f'$ {command}\n\n'
                f'Error starting command: {e}\n'
                f'[exit code: -1]')
    except Exception as e:
        logger.error('run_command Popen error (cwd=%s): %s', base, e, exc_info=True)
        return (f'$ {command}\n\n'
                f'Error starting command: {e}\n'
                f'[exit code: -1]')

    if os.name == 'posix':
        proc._tofu_owned_pgid = proc.pid  # This Popen also owns a new session.

        proc._tofu_inherited_workspace_lease = has_workspace_leases
        proc._tofu_foreground_record = record_foreground_command(
            proc, task=task, runtime_context=runtime_context, command=command)
    # Register before callbacks/setup so Stop can signal the process throughout
    # every post-Popen operation, including live-state persistence.
    if task is not None:
        task['_subprocess_pid'] = proc.pid
        task['_subprocess_pgid'] = getattr(proc, '_tofu_owned_pgid', None)

    # Set stdout/stderr to non-blocking (no-op on Windows, uses threading there).
    # If this fails on an unusual platform, interactive I/O will still work via
    # polling with small timeouts — it just won't be as responsive.
    nonblocking_ok = all(
        set_pipe_nonblocking(fd) for fd in (proc.stdout, proc.stderr)
    )
    if not nonblocking_ok:
        logger.warning('run_command: non-blocking pipe setup failed — falling back to polling I/O')

    # Same contract as _run_command_simple; PID/PGID is already visible.
    _safe_on_spawn(on_spawn, timeout)

    # Get the inode of our stdin pipe so we can match it in /proc

    unregister_cancel = None
    if runtime_context is not None:
        unregister_cancel = runtime_context.register_cancel_callback(
            lambda: _signal_process_tree_termination(proc))

    try:
        stdin_pipe_ino = os.fstat(proc.stdin.fileno()).st_ino
    except OSError as _e_audit:
        logger.debug('[tools] _run_command_interactive caught %s: %s', type(_e_audit).__name__, _e_audit)
        stdin_pipe_ino = None

    stdout_chunks = _BoundedCommandStream()
    stderr_chunks = _BoundedCommandStream()
    start_time = time.monotonic()
    stdin_closed = False
    timed_out = False
    aborted = False
    interrupted_by = ''
    stdin_probe = None
    group_notices = []

    try:
        from lib.compat import HAS_PROCFS
        from lib.project_mod.stdin_probe import StdinProbe
        if HAS_PROCFS and stdin_pipe_ino is not None:
            try:
                stdin_probe = StdinProbe(_is_any_child_reading_stdin, proc.pid, stdin_pipe_ino)
            except Exception as exc:
                logger.debug('stdin sensor unavailable: %s', type(exc).__name__)
        open_pipes = [proc.stdout, proc.stderr]
        while True:
            # ── abort: user clicked Stop (cooperative, ~0.2s granularity) ──
            if task and task.get('aborted'):
                logger.info('[run_command] Task aborted — killing interactive subprocess '
                            'PID %d %s', proc.pid,
                            command_log_fields(command, cwd=base, task=task,
                                               runtime_context=runtime_context))
                group_notices += _retire_command_group(proc)
                aborted = True
                break

            # ── per-command interrupt (user button / stall watchdog) ──
            _intr_by = _pop_cmd_interrupt(task, proc.pid)
            if _intr_by:
                logger.info('[run_command] Interactive command interrupted (%s) — '
                            'killing subprocess PID %d %s',
                            _intr_by[:60], proc.pid,
                            command_log_fields(command, cwd=base, task=task,
                                               runtime_context=runtime_context))
                group_notices += _retire_command_group(proc)
                interrupted_by = _intr_by
                break

            # Check timeout
            elapsed = time.monotonic() - start_time
            if timeout and elapsed > timeout:
                # Expected outcome of user-declared timeout budget —
                # caller already surfaces [TIMEOUT] in stdout.
                logger.info('run_command timed out after %ss (interactive)', timeout)
                timed_out = True
                group_notices += _retire_command_group(proc)
                break

            # Check if process has finished
            retcode = proc.poll()

            # Read available stdout/stderr (non-blocking)
            got_output = False
            from lib.compat import safe_select_pipes
            if retcode is None and not open_pipes:
                # Both pipes reached end-of-file: only the exit remains to
                # observe. Waiting on it returns at exit instead of sleeping
                # out the whole tick that bounds abort/interrupt checks.
                try:
                    retcode = proc.wait(timeout=0.2)
                except subprocess.TimeoutExpired:
                    pass
            try:
                readable = safe_select_pipes(open_pipes, timeout=0.2) if open_pipes else []
            except (ValueError, OSError) as _e_audit:
                # fd already closed
                logger.debug('[tools] _run_command_interactive caught %s: %s', type(_e_audit).__name__, _e_audit)
                readable = []

            for fd in readable:
                try:
                    chunk = fd.read(65536)
                    if chunk == b'':
                        open_pipes.remove(fd)  # End-of-file: no writer remains to wait for.
                    if chunk:
                        got_output = True
                        if task is not None:
                            task.note_output()
                        if fd is proc.stdout:
                            stdout_chunks.append(chunk)
                            _safe_on_chunk(on_chunk, 'stdout',
                                           chunk.decode('utf-8', errors='replace'))
                        else:
                            stderr_chunks.append(chunk)
                            _safe_on_chunk(on_chunk, 'stderr',
                                           chunk.decode('utf-8', errors='replace'))
                except (BlockingIOError, OSError) as _e_audit:
                    logger.debug('[tools] _run_command_interactive caught %s: %s', type(_e_audit).__name__, _e_audit)
                    pass

            if retcode is not None and not got_output and getattr(proc, '_tofu_inherited_workspace_lease', False):
                from lib.project_mod.process_group import group_has_live_members
                if group_has_live_members(proc._tofu_owned_pgid):
                    time.sleep(0.02)
                    continue  # The same inherited lease lifetime applies to interactive I/O.
            if retcode is not None and not got_output:
                # Process exited and no more data — retire leftovers, then
                # drain remaining (including what they wrote on SIGTERM).
                group_notices += _retire_lingering_group(proc)
                try:
                    rest_out = proc.stdout.read()
                    if rest_out:
                        stdout_chunks.append(rest_out)
                        _safe_on_chunk(on_chunk, 'stdout',
                                       rest_out.decode('utf-8', errors='replace'))
                except (BlockingIOError, OSError) as _e_audit:
                    logger.debug('[tools] _run_command_interactive caught %s: %s', type(_e_audit).__name__, _e_audit)
                    pass
                try:
                    rest_err = proc.stderr.read()
                    if rest_err:
                        stderr_chunks.append(rest_err)
                        _safe_on_chunk(on_chunk, 'stderr',
                                       rest_err.decode('utf-8', errors='replace'))
                except (BlockingIOError, OSError) as _e_audit:
                    logger.debug('[tools] _run_command_interactive caught %s: %s', type(_e_audit).__name__, _e_audit)
                    pass
                break

            # A user steer may hand this process to a background owner. The
            # original tool round can no longer surface or resolve an
            # interactive prompt, so close stdin exactly once while retaining
            # stdout/stderr draining, timeout, and completion handling.
            if (task and task.get('_background_detached')
                    and not stdin_closed):
                try:
                    proc.stdin.close()
                except OSError as _e_audit:
                    logger.debug(
                        '[run_command] detached stdin close failed: %s',
                        _e_audit)
                stdin_closed = True
                if stdin_probe is not None:
                    stdin_probe.close()

            # Stdin detection: check /proc/pid/syscall for read(0, ...) on our pipe
            if (retcode is None and not stdin_closed
                    and stdin_pipe_ino is not None):
                reader = None
                if stdin_probe is not None:
                    try:
                        reader = stdin_probe.poll()
                    except Exception as exc:
                        logger.debug('stdin sensor unavailable: %s', type(exc).__name__)
                        stdin_probe.close()
                        stdin_probe = None

                # Non-interactive commands (rg, grep, sort, …) are reading
                # our stdin pipe as a data source.  Close stdin immediately
                # so they receive EOF and proceed (or fall back to directory
                # search).  Without this, they block forever waiting on
                # data that will never come.
                if reader is _STDIN_NON_INTERACTIVE:
                    logger.info('run_command: non-interactive command(s) '
                                'reading stdin — closing pipe to send EOF')
                    try:
                        proc.stdin.close()
                    except OSError as _e_audit:
                        logger.debug('[tools] _run_command_interactive caught %s: %s', type(_e_audit).__name__, _e_audit)
                        pass
                    stdin_closed = True
                    if stdin_probe is not None:
                        stdin_probe.close()
                    continue

                if reader:
                    reader_pid, reader_comm = reader
                    # Gather what we have so far as the "prompt" context
                    partial_out = (stdout_chunks.render() + stderr_chunks.render()).decode(
                        'utf-8', errors='replace')
                    # Extract last few lines as the prompt hint
                    lines = partial_out.rstrip().split('\n')
                    prompt_hint = '\n'.join(lines[-5:]) if lines else ''

                    logger.info('run_command: child PID %d (%s) is reading stdin, '
                                'prompt_hint=%.200s', reader_pid, reader_comm, prompt_hint)

                    user_input = stdin_callback(prompt_hint)

                    if user_input is None:
                        # User declined / task aborted — close stdin
                        logger.info('run_command: stdin_callback returned None, closing stdin')
                        try:
                            proc.stdin.close()
                        except OSError as _e_audit:
                            logger.debug('[tools] _run_command_interactive caught %s: %s', type(_e_audit).__name__, _e_audit)
                            pass
                        stdin_closed = True
                        if stdin_probe is not None:
                            stdin_probe.close()
                    else:
                        # Write user input to stdin
                        input_bytes = user_input.encode('utf-8')
                        if not input_bytes.endswith(b'\n'):
                            input_bytes += b'\n'
                        try:
                            proc.stdin.write(input_bytes)
                            proc.stdin.flush()
                            if stdin_probe is not None:
                                stdin_probe.invalidate()
                        except (BrokenPipeError, OSError) as e:
                            logger.warning('run_command: stdin write failed: %s', e)
                            stdin_closed = True
                            if stdin_probe is not None:
                                stdin_probe.close()

                        logger.info('run_command: wrote %d bytes to stdin', len(input_bytes))

    except Exception as e:
        logger.error('run_command interactive loop error: %s', e, exc_info=True)
        try:
            group_notices += _retire_command_group(proc)
        except OSError as _e_audit:
            logger.debug('[tools] _run_command_interactive caught %s: %s', type(_e_audit).__name__, _e_audit)
        else:
            release_foreground_command(getattr(proc, '_tofu_foreground_record', None))
        return (f'$ {command}\n\n'
                f'Error during interactive execution: {e}\n'
                + ''.join(f'[{notice}]\n' for notice in group_notices)
                + '[exit code: -1]')
    finally:
        if stdin_probe is not None:
            stdin_probe.close()
        # Clean up
        for fd in (proc.stdin, proc.stdout, proc.stderr):
            try:
                fd.close()
            except (OSError, AttributeError) as _e_audit:
                logger.debug('[tools] _run_command_interactive caught %s: %s', type(_e_audit).__name__, _e_audit)
                pass
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            group_notices += _retire_command_group(proc)
        if unregister_cancel is not None:
            unregister_cancel()
        if task is not None:
            task.pop('_subprocess_pid', None)
            task.pop('_subprocess_pgid', None)

    release_foreground_command(getattr(proc, '_tofu_foreground_record', None))
    stdout = stdout_chunks.render().decode('utf-8', errors='replace')
    stderr = stderr_chunks.render().decode('utf-8', errors='replace')

    if interrupted_by:
        return _format_run_output(command, stdout, stderr, -1,
                                  interrupted_by=interrupted_by, notices=group_notices)
    if aborted:
        return _format_aborted_output(command, stdout, stderr, task, group_notices)
    exit_code = proc.returncode if not timed_out else -1
    logger.info('run_command done (interactive): exit=%d, stdout=%dch, stderr=%dch',
                exit_code, len(stdout), len(stderr))
    from lib.project_mod.toolchains import missing_toolchain_notices
    return _format_run_output(command, stdout, stderr, exit_code, timed_out=timed_out,
                              notices=group_notices + missing_toolchain_notices(
                                  command_environment, exit_code))
