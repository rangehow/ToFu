"""Prepare hardened Git reads before execution; never replay a shell command.

Entry points: prepare_git_inspections for shell tools; prepare_git_index_read
for internal structured Git arguments. Shell targets come from git_command_scope;
read eligibility comes from command_analysis. The caller owns the supervised
process lifetime. Index-refreshing reads get per-checkout temporary copies when
optional-lock suppression is insufficient or its capability probe times out;
writes keep their original index.
The snapshot child runs from the source loaded with this module (see
lib.runtime.pinned_helper_source), so checkout updates never reach a running
caller. One exact executable capability observation is reused; no subprocess
pool or background worker exists.
"""
from contextlib import ExitStack, contextmanager
from pathlib import Path
import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile

from . import _rust_bridge
from .command_analysis import (
    _lease_free_git_segment, command_requires_workspace_runtime, command_rewrite_text,
)
from .git_command_scope import UNRESOLVED_CWD, git_command_scopes
from .git_index_snapshot_exec import copy_index_snapshot
from .workspace_lease import _checkout_identity
from lib.runtime.pinned_helper_source import PinnedHelperSource


# The argv built below and the child that parses it come from one import.
_SNAPSHOT_CHILD = PinnedHelperSource(Path(__file__).with_name('git_index_snapshot_exec.py'))


class GitInspectionPreparationError(RuntimeError):
    pass


_INDEX_INSPECTIONS = frozenset({'status', 'diff', 'ls-files', 'blame'})


def _in_command_text(command, scope, text):
    if text is None:
        return False
    return bool(_rust_bridge.call('gie_in_command_text', {
        'command': command, 'start': int(scope.start), 'end': int(scope.end),
        'ranges': [[int(a), int(b)] for a, b in text.ranges],
    }))


def _observes_index(subcommand, words):
    return bool(_rust_bridge.call('gie_observes_index', {
        'subcommand': str(subcommand or ''), 'words': list(words),
    }))


def _refreshes_despite_optional_locks(subcommand, words):
    return bool(_rust_bridge.call('gie_refreshes_despite_optional_locks', {
        'subcommand': str(subcommand or ''), 'words': list(words),
    }))


_OPTIONAL_LOCKS_CAPABILITY = None


def _optional_locks_supported(executable, environment):
    """Whether Git honors --no-optional-locks; False selects private indexes.

    Both strategies observe the same state, so the probe only picks the cheaper
    one. Reuse the latest answer only while the resolved executable keeps the
    same identity; replacing or editing Git invalidates it on the next read.
    A probe still running at its bound is unknown capability, takes the
    private index every Git supports, and is not cached; it never fails the read it guards.
    """
    global _OPTIONAL_LOCKS_CAPABILITY
    resolved = shutil.which(executable, path=environment.get('PATH'))
    identity = None
    if resolved is not None:
        try:
            stat = os.stat(resolved)
        except OSError:
            pass  # Preserve the executable's ordinary probe error below.
        else:
            identity = (resolved, stat.st_dev, stat.st_ino, stat.st_size,
                        stat.st_mtime_ns, stat.st_ctime_ns)
    if identity is not None and _OPTIONAL_LOCKS_CAPABILITY is not None:
        cached_identity, supported = _OPTIONAL_LOCKS_CAPABILITY
        if cached_identity == identity:
            return supported
    try:
        result = subprocess.run(
            [executable, '--no-optional-locks', '--version'],
            env=environment, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE, timeout=2, check=False)
    except subprocess.TimeoutExpired:
        return False  # Unknown under load, not evidence about the executable.
    except OSError as error:
        raise GitInspectionPreparationError('Git read capability probe failed') from error
    else:
        if result.returncode == 0:
            supported = True
        else:
            detail = result.stderr.decode('utf-8', 'replace').lower()
            if result.returncode == 129 and 'no-optional-locks' in detail:
                supported = False
            else:
                raise GitInspectionPreparationError(
                    'Git read capability probe returned an unknown failure')
    if identity is not None:
        _OPTIONAL_LOCKS_CAPABILITY = (identity, supported)
    return supported


def _index_path(cwd, environment):
    git_index_file = environment.get('GIT_INDEX_FILE') or None
    git_dir = environment.get('GIT_DIR') or None
    checkout_root = None
    if not git_index_file and not git_dir:
        identity = _checkout_identity(cwd)
        if identity is None:
            return None
        checkout_root = str(identity[0])
    try:
        resolved = _rust_bridge.call('gie_resolve_index_path', {
            'cwd': str(cwd), 'git_index_file': git_index_file,
            'git_dir': git_dir, 'checkout_root': checkout_root,
        })
    except ValueError as error:
        raise GitInspectionPreparationError(str(error)) from error
    return Path(resolved) if resolved is not None else None


def _private_index_directory(stack):
    try:
        return stack.enter_context(tempfile.TemporaryDirectory(prefix='tofu_git_inspection_'))
    except OSError as error:
        raise GitInspectionPreparationError('Cannot allocate private Git indexes') from error


def _copy_read_index(source_index, private_index):
    try:
        copy_index_snapshot(source_index, private_index)
    except OSError as error:
        raise GitInspectionPreparationError('Cannot copy readonly Git index') from error


def _snapshot_child_path():
    try:
        return _SNAPSHOT_CHILD.path()
    except OSError as error:
        raise GitInspectionPreparationError('Cannot stage the Git index snapshot helper') from error


@contextmanager
def prepare_git_index_read(executable, arguments, cwd, *, environment):
    """Protect index-observing builtins without changing writes or ref queries.

    Arguments start with the builtin; this port performs no shell parsing or
    authorization. Its caller retains command policy and process supervision.
    A private legacy index lives until the child has completed, even on error.
    """
    if not arguments or not _observes_index(arguments[0], arguments[1:]):
        yield arguments, environment
        return
    # Porcelain diff and dirty describe refresh even with --no-optional-locks
    # on supported Git versions (including 2.34.1); isolate those refreshes.
    if (not _refreshes_despite_optional_locks(arguments[0], arguments[1:])
            and _optional_locks_supported(executable, environment)):
        yield ['--no-optional-locks', *arguments], environment
        return
    try:
        source_index = _index_path(cwd, environment)
    except OSError as error:
        raise GitInspectionPreparationError('Cannot resolve private Git index source') from error
    if source_index is None:
        yield arguments, environment  # Preserve Git's non-repository diagnostic.
        return
    with ExitStack() as stack:
        private_index = Path(_private_index_directory(stack)) / 'index'
        _copy_read_index(source_index, private_index)
        yield arguments, {**environment, 'GIT_INDEX_FILE': str(private_index)}


@contextmanager
def prepare_git_inspections(command, base, *, environment):
    """Yield execution source with read indexes scoped per Git segment.

    Capability probes run once per executable per call, before any command
    body. Temporary files disappear after the supervised process finishes,
    including cancellation/errors. No retry can duplicate a neighbouring write.
    Only scopes inside command text are prepared (``command_rewrite_text``): a
    hardened-looking Git line in a heredoc body or a comment is data.
    """
    text = command_rewrite_text(command)
    scopes = [scope for scope in git_command_scopes(
        command, base, environment=environment, strict=False)
        if _lease_free_git_segment(command[scope.start:scope.end].strip())
        == command[scope.start:scope.end].strip()
        and _in_command_text(command, scope, text)]
    supported = {}
    protected = []
    for scope in scopes:
        words = shlex.split(command[scope.start:scope.end])
        executable = words[0]
        if executable not in supported:
            supported[executable] = _optional_locks_supported(executable, environment)
        if not supported[executable] or _refreshes_despite_optional_locks(scope.subcommand, words):
            protected.append(scope)
    if not protected:
        yield command
        return
    # Lease-free interpreters can still write an index. Reuse the stronger
    # complete readonly proof that also owns dependency-preparation skipping.
    readonly_batch = not command_requires_workspace_runtime(command)
    plans = []
    staging = None
    with ExitStack() as stack:
        for scope in scopes:
            segment = command[scope.start:scope.end].strip()
            if _lease_free_git_segment(segment) != segment or scope not in protected:
                continue
            words = shlex.split(segment)
            executable = words[0]
            source_index = None
            private_index = None
            observes_index = _observes_index(scope.subcommand, words)
            known_cwd = (len(scope.execution_cwds) == 1
                         and scope.execution_cwds[0] != UNRESOLVED_CWD)
            snapshot_at_execution = not readonly_batch or not known_cwd
            if observes_index and known_cwd:
                try:
                    source_index = _index_path(scope.execution_cwds[0], environment)
                except OSError as error:
                    raise GitInspectionPreparationError('Cannot resolve private Git index source') from error
            if source_index is not None or (snapshot_at_execution and observes_index):
                if staging is None:
                    staging = _private_index_directory(stack)
                private_index = Path(staging) / ('index-' + str(len(plans)))
                if source_index is not None:
                    _copy_read_index(source_index, private_index)
            plans.append({
                'start': int(scope.start), 'end': int(scope.end), 'words': words,
                'remove_optional_locks': not supported[executable],
                'private_index': str(private_index) if private_index is not None else None,
                'snapshot_at_execution': bool(snapshot_at_execution),
                'python_executable': sys.executable if snapshot_at_execution else '',
                'snapshot_child_path': _snapshot_child_path() if (private_index is not None and snapshot_at_execution) else '',
                'directory_steps_json': json.dumps(scope.directory_steps) if (private_index is not None and snapshot_at_execution) else '[]',
            })
        yield _rust_bridge.call('gie_rewrite_segments', {'command': command, 'plans': plans})
