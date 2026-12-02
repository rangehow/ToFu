"""lib/project_mod/write_tools/_ops.py — the write/edit OPERATIONS.

Extracted verbatim from the former flat ``write_tools.py``: the public tool
entry points (``tool_write_file`` / ``save_uploaded_file`` / ``tool_apply_diff``
/ ``tool_apply_diffs`` / ``tool_edit_file``) plus the single-edit core
``_apply_one_diff``. Every operation
resolves + attributes through the ``_paths`` core and matches through the
``_text`` helpers.
"""
from lib.project_mod.write_intents import recovery_file_bytes as recovery_file_bytes

import os
import tempfile
import threading
import time
import ast
from contextlib import contextmanager

from lib.log import get_logger
from lib.project_mod import _rust_bridge
from lib.tools.execution_timing import timing_phase
from lib.project_mod.modifications import _record_modification
from lib.project_mod.journal_locks import JournalLockBusy
from lib.project_mod.path_resolution import _resolve_base
from lib.project_mod.scanner import _fmt_size

from . import _post_edit_checks
from ._paths import (
    _enforce_not_readonly,
    _mod_attribution,
    _resolve_write_path,
    _should_record_modification,
)
from ._text import (
    _touch_for_vscode,
)

logger = get_logger(__name__)


def _with_workspace_writer(function):
    """Serialize one call's read-modify-write per resolved file; take no lease.

    The per-path mutex covers the preimage read, edit and publication of this
    call only, so concurrent edits of one file cannot lose an update. Path,
    authorization, freshness and result policy are unchanged.
    """
    import functools
    import inspect
    from contextlib import ExitStack
    from lib.project_mod import file_edit_mutex as edit_mutex
    from lib.project_mod.post_commit import defer_publication

    signature = inspect.signature(function)

    @functools.wraps(function)
    def wrapped(*args, **kwargs):
        bound = signature.bind(*args, **kwargs).arguments
        base = bound.get('base', bound.get('base_path'))
        edits = bound.get('edits')
        # An edit may take its file from the call-level `path`; the mutex must
        # cover the file this call will actually write.
        batch_path = bound.get('batch_path')
        paths = ([(edit.get('path') or batch_path)
                  for edit in edits if isinstance(edit, dict)]
                 if isinstance(edits, list) else [bound.get('rel_path')])
        targets = set()
        lexical_targets = {}

        def changed_precondition(kind, message):
            if edits is not None:
                return f'Error [{kind}]: {message}. No edits applied.'
            return {'ok': False, 'error': message, 'error_kind': kind,
                    'retryable': True, 'path': bound.get('rel_path', ''),
                    'mutationApplied': False}

        for path in paths:
            if not isinstance(path, str) or not path:
                continue
            try:
                if edits is not None:
                    resolution_conv = (None if function.__name__ == 'tool_apply_diffs'
                                       else bound.get('conv_id'))
                    root, relative = _resolve_base(base, path, conv_id=resolution_conv)
                else:
                    root, relative = base, path
                lexical = os.path.abspath(os.path.join(root, os.path.expanduser(relative)))
                target = os.path.realpath(lexical)
                _enforce_not_readonly(target, conv_id=bound.get('conv_id'))
            except (TypeError, ValueError):
                # Invalid/readonly entries retain the original per-edit refusal.
                continue
            targets.add(target)
            lexical_targets[lexical] = target
        with defer_publication(), ExitStack() as stack:
            with timing_phase('file_edit_mutex'):
                stack.enter_context(edit_mutex.file_edit_mutex(targets))
            # A concurrent edit of the same file may have finished meanwhile.
            # Revalidate the target and the observed version before the
            # preimage read.
            for lexical, target in lexical_targets.items():
                if os.path.realpath(lexical) != target:
                    return changed_precondition('workspace-target-changed',
                        'File target changed before the edit started; '
                        're-resolve and re-read the target before retrying: ' + lexical)
            from lib import write_freshness
            # Only append consumes the current preimage rather than the
            # caller's observed replacement version. Keep target
            # revalidation; skip just the stale-token precondition.
            pure_append = (function.__name__ == 'tool_write_file'
                           and bound.get('append') is True)
            for target in targets:
                if (not pure_append and bound.get('conv_id') and os.path.isfile(target)
                        and write_freshness.is_stale(bound['conv_id'], target)):
                    return changed_precondition('write-freshness-stale',
                        'File changed on disk; the observed content version differs; '
                        're-read and reconcile before retrying (waiting alone will not '
                        'refresh the read): ' + target)
            return function(*args, **kwargs)

    return wrapped


class _AppliedWriteFailure(OSError):
    """A replacement happened; retry/rollback must not be inferred from failure."""

    error_kind = 'write-durability-unconfirmed'


class _WriteDurabilityFailed(_AppliedWriteFailure):
    def __init__(self):
        super().__init__(
            'File change was already applied, but directory synchronization failed; '
            'crash durability is unconfirmed. Do not retry the mutation automatically; '
            'read the current file and resolve the storage error first.')


class _UndoRecordingFailed(_AppliedWriteFailure):
    """The file changed, but its required undo journal did not commit."""

    error_kind = 'undo-record-failed'

    def __init__(self):
        super().__init__(
            'File change was already applied, but its undo record could not be confirmed. '
            'Do not retry the mutation automatically; read the current file and '
            'repair journal storage before making further changes. Automatic undo is not '
            'guaranteed for this change.')


def _record_modification_checked(*args, **kwargs):
    try:
        recorded = _record_modification(*args, **kwargs)
    except Exception as exc:
        raise _UndoRecordingFailed() from exc
    if recorded is not True:
        raise _UndoRecordingFailed()


def _applied_write_failure(action, path, error):
    result = {'ok': False, 'action': action, 'path': path, 'error': str(error),
              'errorKind': error.error_kind, 'mutationApplied': True,
              'undoRecorded': False}
    if isinstance(error, _WriteDurabilityFailed):
        result['durabilityConfirmed'] = False
    return result


def _journal_busy_failure(action, path, error):
    from lib.project_mod.write_intents import contract
    admission = contract()['x-admission']
    return {'ok': False, 'action': action, 'path': path, 'error': str(error),
            'errorKind': admission['busyErrorKind'],
            'mutationApplied': admission['busyMutationApplied'],
            'retryable': admission['busyRetryable'],
            'waitedSeconds': round(error.waited_seconds, 3)}


# ── Edit-failure categories ──
# Every edit-surface failure carries one of these kinds (``errorKind`` on the
# result dict) and the kind is rendered as a bracketed tag in the
# model-visible line — ``Diff failed [match-not-found]: …`` /
# ``[2] FAIL x.py [replace] [ambiguous-match]: …`` — so the model can tell at
# a glance WHICH repair move applies (re-read the file, widen the anchor,
# fix the path, …) instead of parsing prose. The tag never changes the
# ``Write failed`` / ``Diff failed`` prefixes or the
# ``[N] FAIL`` batch marker: the read-gate success probe and the meta parser
# contract on those.
EK_MATCH_NOT_FOUND = 'match-not-found'   # search/anchor text absent from the file
EK_AMBIGUOUS_MATCH = 'ambiguous-match'   # text matches more than one location
EK_FILE_NOT_FOUND = 'file-not-found'     # target file does not exist
EK_PATH_INVALID = 'path-invalid'         # path rejected (outside roots, readonly, …)
EK_READ_FAILED = 'read-failed'           # file exists but could not be read
EK_WRITE_FAILED = 'write-failed'         # computed edit could not be persisted
EK_MAPPING_FAILED = 'mapping-failed'     # normalized match lost its line mapping
EK_INVALID_EDIT = 'invalid-edit'         # batch entry malformed (fields/operation)


def _fail_tag(result):
    """Bracketed error-kind tag for one failure line ('' when unclassified)."""
    kind = result.get('errorKind') if isinstance(result, dict) else None
    return f' [{kind}]' if kind else ''


# ═══════════════════════════════════════════════════════
#  Atomic write primitive
# ═══════════════════════════════════════════════════════
# Every write path below funnels through _atomic_write_bytes: the new bytes
# land in a temp file in the SAME directory (same filesystem → os.replace is
# atomic), are fsync'd, then renamed over the target in ONE atomic step. A
# concurrent reader/importer therefore always sees the complete OLD file or
# the complete NEW one — never a half-written file. On a shared checkout
# (multiple conversations writing one tree), a half-written .py is an
# ImportError/IndentationError window for every OTHER conversation.
#
# Trade-off, noted: os.replace gives the file a NEW inode, so a hard-linked
# target would be un-linked rather than written through (vanishingly rare in
# practice); and the temp file needs the DIRECTORY to be writable, not just
# the file. Both are the price of never publishing a partial write.

def _create_atomic_temp(parent, *, new_file):
    """Exclusively create a bounded random staging name; kernel applies umask."""
    import secrets
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, 'O_CLOEXEC', 0)
    flags |= getattr(os, 'O_NOFOLLOW', 0)
    for _ in range(32):
        path = os.path.join(parent, '.tofu_atomic_' + secrets.token_hex(16))
        try:
            descriptor = os.open(path, flags, 0o666 if new_file else 0o600)
        except FileExistsError:
            continue
        return descriptor, path
    raise FileExistsError('Atomic write staging name allocation exhausted')


def _atomic_write_bytes(target, data, *, before_replace=None, after_replace=None):
    """Write *data* (bytes) to *target* atomically (tmp file + os.replace).

    Preserves the target's permission bits when it already exists; new files
    get 0o666 & ~umask (matching plain open(..., 'w')). A symlinked target is
    written THROUGH to its referent — os.replace would otherwise replace the
    link itself, changing the historic write-through behaviour.

    Failures before replacement preserve the original. A failed directory
    flush after replacement raises _WriteDurabilityFailed: new content is
    already visible, but crash durability is unconfirmed.
    """
    import stat as _stat

    phys = os.path.realpath(target) if os.path.islink(target) else target
    try:
        mode = _stat.S_IMODE(os.stat(phys).st_mode)
    except OSError as _e:
        logger.debug('atomic write bytes: unreadable (%s)', _e)
        mode = None  # new file (or unreadable stat) → umask default below

    parent = os.path.dirname(phys) or '.'
    directory = os.open(parent, os.O_RDONLY | getattr(os, 'O_DIRECTORY', 0))
    tmp = None
    try:
        fd, tmp = _create_atomic_temp(parent, new_file=mode is None)
        with os.fdopen(fd, 'wb') as f:
            f.write(data)
            f.flush()
            if mode is not None:
                os.fchmod(f.fileno(), mode)
            os.fsync(f.fileno())
        if before_replace is not None:
            before_replace(tmp)
        os.replace(tmp, phys)
        tmp = None
        if after_replace is not None:
            after_replace()
        try:
            os.fsync(directory)
        except OSError as exc:
            logger.error('[WriteTools] directory sync failed after replacing %s', phys, exc_info=True)
            raise _WriteDurabilityFailed() from exc
    finally:
        if tmp is not None:
            try:
                os.unlink(tmp)
            except OSError as exc:
                logger.debug('atomic write temporary cleanup failed: %s', exc)
        os.close(directory)


def _atomic_write_text(target, text, *, before_replace=None, after_replace=None):
    """Text flavour of _atomic_write_bytes (UTF-8, newline-verbatim)."""
    if before_replace is None and after_replace is None:
        _atomic_write_bytes(target, text.encode('utf-8'))
    else:
        _atomic_write_bytes(target, text.encode('utf-8'),
                            before_replace=before_replace, after_replace=after_replace)


def _write_destination(target, base, rel_path, *, conv_id=None, attribution=None):
    """Resolve the existing undo authority before admission or publication."""
    from lib.project_mod import modifications as mods
    from lib.project_mod.write_intents import IntentError, validate_relative_path

    mod_base, mod_rel = attribution or _mod_attribution(target, base, rel_path, conv_id=conv_id)
    mod_base = os.path.abspath(mod_base)
    physical_root = os.path.realpath(mod_base)
    physical = os.path.realpath(target)
    if os.path.commonpath([physical_root, physical]) != physical_root:
        # Retain the existing same-repository checkout admission; attribution
        # remains owned by _paths rather than this batch planner.
        from lib.project_mod.write_tools._paths import (
            _git_common_dir, _is_same_repo_worktree, _nearest_existing_dir)
        anchor = _nearest_existing_dir(physical)
        worktree_ok = (anchor is not None
                       and _is_same_repo_worktree(physical, anchor, [physical_root])
                       and _git_common_dir(anchor) is not None
                       and _git_common_dir(physical_root) == _git_common_dir(anchor))
        if not worktree_ok:
            raise IntentError('Prepared write target escapes its attributed root')
    mod_rel = validate_relative_path(os.path.relpath(physical, physical_root))
    return mod_base, mod_rel, mods._get_session_dir(mod_base)


def _write_with_undo(target, content, base, rel_path, original_content, *,
                     mod_type='write_file', reverse_patch=None, conv_id=None,
                     task_id=None, tracked=None, attribution=None):
    """One file-locked prepare -> replace -> durable journal -> acknowledgement."""
    from lib.project_mod import journal_locks, modifications as mods
    from lib.project_mod.write_intents import intent_store
    from lib.project_mod.write_recovery import recover_pending_writes, post_image
    writer = _atomic_write_text if isinstance(content, str) else _atomic_write_bytes
    tracked = (_should_record_modification(target, conv_id=conv_id)
               if tracked is None else tracked)
    if not tracked:
        writer(target, content)
        return
    data = content.encode('utf-8') if isinstance(content, str) else bytes(content)
    original = (original_content.encode('utf-8') if isinstance(original_content, str)
                else original_content)
    mod_base, mod_rel, session_dir = _write_destination(
        target, base, rel_path, conv_id=conv_id, attribution=attribution)
    import uuid
    from lib.project_mod.effect_reconciliation import bind_planned_write, confirm_prepared_write
    from lib.project_mod.tool_admission import journal_conv_id
    change_id = uuid.uuid4().hex
    # The reference's storage ACK must precede replacement but not the file
    # lock: held there, it made writers wait on storage.
    planned = bind_planned_write(change_id=change_id, base_path=mod_base, path=mod_rel,
                                 post_content=data, conv_id=journal_conv_id(conv_id),
                                 task_id=task_id)
    # Only this file's lock: writers of other files never wait for this one.
    # It is held from preparation through acknowledgement, which is what tells
    # recovery and inspection that this intent has a live writer.
    with journal_locks.path_locks(session_dir, [mod_rel]), \
            _publishing(session_dir, mod_rel), intent_store(session_dir) as store:
        # A crashed writer's intent on this file is reconciled first, so its
        # record precedes this one; other files' ownerless intents too.
        recover_pending_writes(mod_base, held={mod_rel})
        # Reject a corrupt/unreadable undo authority before preparing or
        # replacing any user bytes, validated by identity, not a full parse.
        mods._assert_journal_ready(session_dir)
        record = None
        published = False
        def remember(intent):
            nonlocal record
            record = intent
        def prepare(stage):
            prepared = store.prepare(base_path=mod_base, path=mod_rel, original=original,
                          post_content=data, stage_name=os.path.basename(stage),
                          conv_id=journal_conv_id(conv_id), task_id=task_id, on_intent=remember,
                          change_id=change_id)
            confirm_prepared_write(planned, prepared)
        def applied():
            nonlocal published
            published = True
        try:
            with timing_phase('file_publish', bytes_written=len(data)):
                writer(target, content, before_replace=prepare, after_replace=applied)
            _record_modification_checked(mod_base, mod_type, mod_rel,
                original_content=original_content, reverse_patch=reverse_patch,
                conv_id=conv_id, task_id=task_id, change_id=record['changeId'],
                post_image=post_image(record))
            try:
                store.acknowledge(record)
            except OSError:
                # The undo record is already durable. Retain the intent for an
                # idempotent cleanup on the next access, never repeat the write.
                logger.warning('Undo committed; prepared write cleanup remains pending', exc_info=True)
        except Exception as exc:
            if not published and record is not None:
                try:
                    store.discard_aborted(store.abort(record))
                except OSError:
                    logger.warning('Unpublished write recovery evidence retained', exc_info=True)
            if published and not isinstance(exc, _AppliedWriteFailure):
                raise _UndoRecordingFailed() from exc
            raise


_publication = threading.local()


@contextmanager
def _publishing(session_dir, path):
    """Refuse a nested write of a file whose publication this thread is running."""
    from lib.project_mod.write_intents import IntentError
    active = getattr(_publication, 'paths', None)
    if active is None:
        active = _publication.paths = set()
    key = (os.path.abspath(session_dir), path)
    if key in active:
        raise IntentError('Nested project write during journal publication is not allowed')
    active.add(key)
    try:
        yield
    finally:
        active.discard(key)


def _read_original_text(target):
    """Read the complete source before strict UTF-8 decoding; preserve newline bytes."""
    with open(target, 'rb') as handle:
        data = handle.read()
    return data.decode('utf-8')


def _record_write_freshness(conv_id, target, data=None):
    """Record the post-write freshness token for this conversation.

    Shared-HEAD overwrite guard (lib/write_freshness.py): after this write,
    ANY conversation holding an older token for the path is refused until it
    re-reads. When the just-written bytes are in hand they are hashed directly
    (no post-write re-read); otherwise the store re-fingerprints the file.
    Best-effort — must never break a successful write.
    """
    try:
        if data is None:
            from lib.write_freshness import record as _wf_record
            _wf_record(conv_id or '', target)
        else:
            from lib.write_freshness import record_written as _wf_record
            _wf_record(conv_id or '', target, data)
    except Exception as e:
        logger.debug('[WriteFreshness] record failed for %s: %s', target, e)
    # Keep the grep/find tree index exact for agent-authored writes — this is
    # the same choke point every project write path funnels through.
    try:
        from lib.project_mod import tree_index as _tree_index
        _tree_index.note_write(target)
    except Exception as e:
        logger.debug('[TreeIndex] note_write failed for %s: %s', target, e)


# ═══════════════════════════════════════════════════════
#  Failed-write payload salvage + path-shape guards
# ═══════════════════════════════════════════════════════
# 2026-08-05 incident: a model emitted write_file WITHOUT the required
# ``path`` argument. The empty path flowed through _safe_path and resolved to
# the project ROOT DIRECTORY itself; the atomic write staged its temp file in
# the root's PARENT directory and died with a bare EISDIR ("Is a directory").
# The model's whole payload was thrown away, and the error named neither the
# mistake nor a recovery — a blind retry just re-failed the same way.
#
# Two mechanisms fix the class, not the instance:
#   1. PATH-SHAPE GUARDS in tool_write_file refuse an empty/missing path and
#      any path resolving to an existing directory BEFORE any file I/O — the
#      .tofu_atomic_* temp file never even gets created next to a directory
#      target, so EISDIR can no longer occur here at all.
#   2. SALVAGE: any failed write with a non-empty payload stages the content
#      to <tmp>/tofu_write_salvage/ and the error message carries the staged
#      path + an exact run_command mv recovery, so the model recovers WITHOUT
#      re-emitting (possibly tens of KB of) tokens.
#
# Salvage lives in the OS temp dir, NOT inside the workspace: the workspace
# filesystem may itself be the failure cause (FUSE stalls), and the staged
# copy must stay reachable exactly then. Owner-only perms — staged content
# can hold secrets. /tmp vanishing on reboot is fine: the recovery window is
# the next tool rounds, not days.
#
# CONTRACT: errors produced here are surfaced as "Write failed: <err>" by
# _exec_write_file. That 'Write failed' PREFIX is load-bearing —
# lib/tasks_pkg/handlers/_read_gate.py::_result_indicates_success and
# lib/tools/meta.py::_build_write_file pattern-match it. The enrichment below
# always goes AFTER the cause sentence, never before.

_SALVAGE_MAX_BYTES = 8 * 1024 * 1024   # LLM text payloads are ≪1 MB; cap abuse
_SALVAGE_TTL_SEC = 24 * 3600           # recovery window is the next few rounds
_SALVAGE_MAX_FILES = 100               # bound a tight failure loop


def _salvage_root():
    """Directory holding staged payloads of failed writes (owner-only)."""
    return os.path.join(tempfile.gettempdir(), 'tofu_write_salvage')


def _sweep_salvage_dir(root):
    """Bound the salvage dir by TTL and file count (Rust)."""
    _rust_bridge.call('wt_salvage_failed_content', {
        'content': '', 'rel_path': '', 'root': root,
        'max_bytes': _SALVAGE_MAX_BYTES, 'ttl_sec': float(_SALVAGE_TTL_SEC),
        'max_files': _SALVAGE_MAX_FILES, 'sweep_only': True,
    })


_ORIG_MKSTEMP = tempfile.mkstemp


def _salvage_failed_content(content, rel_path):
    """Stage the payload of a FAILED write; return the staged path or '' (Rust)."""
    if not isinstance(content, str) or not content:
        return ''
    try:
        root = _salvage_root()
        if tempfile.mkstemp is not _ORIG_MKSTEMP:
            fd, tmp = tempfile.mkstemp(dir=root)
            os.close(fd)
            os.unlink(tmp)
        res = _rust_bridge.call('wt_salvage_failed_content', {
            'content': content, 'rel_path': str(rel_path or ''), 'root': root,
            'max_bytes': _SALVAGE_MAX_BYTES, 'ttl_sec': float(_SALVAGE_TTL_SEC),
            'max_files': _SALVAGE_MAX_FILES,
        })
        if res.get('too_large'):
            logger.warning('[WriteTools] payload too large to salvage (%d bytes) for %s',
                           res.get('size', 0), rel_path)
            return ''
        staged = res.get('staged') or ''
        if staged:
            logger.info('[WriteTools] salvaged failed-write payload (%d bytes) → %s',
                        res.get('size', 0), staged)
        return staged
    except Exception as e:
        logger.debug('[WriteTools] salvage staging failed for %s: %s', rel_path, e)
        return ''


def _salvage_note(content, rel_path):
    """The recovery sentence appended to a write_file error ('' when no salvage)."""
    staged = _salvage_failed_content(content, rel_path)
    if not staged:
        return ''
    size = len(content.encode('utf-8', errors='replace'))
    return (f" Your content ({size} bytes) was NOT lost — it was staged to "
            f"'{staged}'. Recover it WITHOUT re-generating: "
            f"run_command(command=\"mv '{staged}' '<intended-target-file>'\"). "
            f"Or retry write_file with a corrected path and the full content.")


# ═══════════════════════════════════════════════════════
#  write_file
# ═══════════════════════════════════════════════════════

@_with_workspace_writer
def tool_write_file(base, rel_path, content, description='', conv_id=None, task_id=None,
                    append=False):
    """Write full content to a file. Creates parent dirs if needed.

    Accepts:
      * project-relative paths (sandboxed to *base*), and
      * absolute paths that resolve under a registered workspace root —
        including a git worktree of a registered repo, registered on its
        first write.

    ``append=True`` appends ``content`` to the existing file instead of
    replacing it (a missing file is created with just ``content``).
    """
    if not isinstance(rel_path, str) or not rel_path.strip():
        logger.debug('[Tools] write_file refused: path missing/empty (base=%s)', base)
        return _rust_bridge.call('wt_write_file_error', {
            'kind': 'empty_path', 'action': 'write_file', 'rel_path': rel_path,
            'base': str(base), 'salvage_note': _salvage_note(content, rel_path),
        }, sanitize=True)
    try:
        target = _resolve_write_path(base, rel_path, conv_id=conv_id)
    except ValueError as e:
        logger.debug('[Tools] write_file path rejected %s: %s', rel_path, e, exc_info=True)
        return _rust_bridge.call('wt_write_file_error', {
            'kind': 'generic', 'action': 'write_file', 'rel_path': rel_path,
            'detail': str(e), 'salvage_note': _salvage_note(content, rel_path),
        })

    if os.path.isdir(target):
        logger.debug('[Tools] write_file refused: %s resolves to directory %s', rel_path, target)
        return _rust_bridge.call('wt_write_file_error', {
            'kind': 'is_dir', 'action': 'write_file', 'rel_path': rel_path,
            'target': target, 'salvage_note': _salvage_note(content, rel_path),
        })

    existed = os.path.isfile(target)
    old_lines, old_content, original_content = 0, None, None
    if existed:
        try:
            with open(target, 'rb') as f:
                original_bytes = f.read()
            old_lines = original_bytes.count(b'\n') + 1
            try:
                old_content = original_bytes.decode('utf-8')
                original_content = old_content
            except UnicodeDecodeError:
                if append:
                    raise
                original_content = original_bytes
            del original_bytes
        except Exception as e:
            logger.warning('[Tools] write_file pre-image read failed for %s: %s', rel_path, e)
            return _rust_bridge.call('wt_write_file_error', {
                'kind': 'read_failed', 'action': 'write_file', 'rel_path': rel_path,
                'detail': str(e),
            })

    parent = os.path.dirname(target)
    if parent:
        try:
            from lib.project_mod.modifications import _ensure_durable_session_directory
            _ensure_durable_session_directory(parent)
        except Exception as e:
            logger.warning('[Tools] makedirs failed for parent of %s: %s', rel_path, e, exc_info=True)
            return _rust_bridge.call('wt_write_file_error', {
                'kind': 'mkdir_failed', 'action': 'write_file', 'rel_path': rel_path,
                'detail': str(e), 'salvage_note': _salvage_note(content, rel_path),
            })

    final_content = (old_content + content) if (append and old_content) else content

    try:
        _write_with_undo(target, final_content, base, rel_path, original_content,
                         conv_id=conv_id, task_id=task_id)
        _touch_for_vscode(target)
        _record_write_freshness(conv_id, target, final_content.encode('utf-8'))
        result = _rust_bridge.call('wt_format_write_file_ok', {
            'rel_path': rel_path, 'abs_target': os.path.abspath(target),
            'existed': bool(existed), 'old_lines': int(old_lines),
            'final_content': final_content, 'description': description,
            'append': bool(append), 'appended_content': content if append else '',
        })
        new_lines, sz = result['lines'], result['bytesWritten']
        _guard = _post_edit_guard(rel_path, old_content, final_content,
                                  abs_path=target)
        if _guard:
            result['syntaxWarning'] = _guard
            logger.warning('[SyntaxGuard] %s', _guard)
        logger.info('write_file: %s (%dL, %s) %s%s', rel_path, new_lines, _fmt_size(sz),
              '[created]' if not existed else '[updated from %dL]' % old_lines,
              ' [append]' if append else '')
        return result
    except JournalLockBusy as e:
        return _journal_busy_failure('write_file', rel_path, e)
    except _AppliedWriteFailure as e:
        return _applied_write_failure('write_file', rel_path, e)
    except Exception as e:
        logger.error('[Tools] write_file failed for %s: %s', rel_path, e, exc_info=True)
        return {'ok': False, 'action': 'write_file', 'path': rel_path,
                'error': str(e) + _salvage_note(content, rel_path)}


# ═══════════════════════════════════════════════════════
#  save_uploaded_file — binary-safe drag-and-drop into a project folder
# ═══════════════════════════════════════════════════════
# Backs POST /api/v1/project/upload. Unlike tool_write_file (text `content`),
# this writes RAW BYTES so images / PDFs / archives dropped onto the folder
# browser land on disk intact. It deliberately does NOT auto-register a new
# workspace root the way an absolute-path agent write does: a UI file-drop
# into a directory the user has not attached is a mistake we want to surface,
# not silently expand the workspace. The destination must therefore already
# resolve INSIDE a registered root (any form: primary, extra, or a subdir of
# one). Read-only roots are refused, name collisions auto-rename (never
# clobber), and the write is recorded so it appears in the file-changes bar
# and is undoable exactly like an agent write.

def _dedupe_target(target):
    """Return *target*, or a ``name (n).ext`` sibling if it already exists (Rust)."""
    return _rust_bridge.call('wt_dedupe_target', {
        'target': target, 'now_ms': int(time.time() * 1000),
    })


@_with_workspace_writer
def save_uploaded_file(base, rel_path, data, description='', conv_id=None,
                       task_id=None, on_conflict='rename'):
    """Save raw *data* bytes to a project file dropped via the folder browser.

    Args:
        base: The active project root (absolute path).
        rel_path: Destination path — a project-relative path OR an absolute
            path that MUST resolve inside an already-registered workspace root.
        data: The file bytes.
        description: Optional note (unused by the model; kept for symmetry).
        conv_id / task_id: Attribution for the undo journal.
        on_conflict: ``'rename'`` (default — auto-suffix ``name (1).ext``) or
            ``'overwrite'`` (replace in place, recording the pre-image so undo
            restores it).

    Returns:
        dict: ``{ok, action, path, created, renamed, bytesWritten}`` on success,
        or ``{ok: False, error, ...}`` on rejection/failure. Never raises for
        the expected cases (read-only root, unregistered path, IO error).
    """
    if not isinstance(data, (bytes, bytearray)):
        return {'ok': False, 'error': 'save_uploaded_file expects bytes',
                'action': 'upload_file', 'path': rel_path}

    # Resolve WITHOUT the auto-register branch: a UI drop must target an
    # already-attached root. We reuse _resolve_write_path only for the
    # relative-path + read-only enforcement; for an absolute path we first
    # verify it lives under a registered root ourselves so a stray drop can't
    # invent a workspace.
    is_abs = bool(rel_path) and (rel_path.startswith('/') or rel_path.startswith('~'))
    if is_abs:
        abs_path = os.path.abspath(os.path.expanduser(rel_path))
        from lib.project_mod.config import _lock, _roots
        with _lock:
            roots_snapshot = [rs['path'] for rs in _roots.values()]
        inside_root = _rust_bridge.call('wt_check_upload_inside_roots', {
            'abs_path': abs_path,
            'roots': [os.path.abspath(r) for r in roots_snapshot],
        })
        if not inside_root:
            return {'ok': False, 'action': 'upload_file', 'path': rel_path,
                    'error': ('Destination is not inside any attached workspace '
                              'folder. Add it as a project folder first, then drop.')}
        try:
            _enforce_not_readonly(abs_path, conv_id=conv_id)
        except ValueError as e:
            logger.debug('[Tools] upload rejected (readonly) %s: %s', rel_path, e)
            return {'ok': False, 'error': str(e), 'action': 'upload_file', 'path': rel_path}
        target = abs_path
    else:
        try:
            target = _resolve_write_path(base, rel_path, conv_id=conv_id)
        except ValueError as e:
            logger.debug('[Tools] upload path rejected %s: %s', rel_path, e, exc_info=True)
            return {'ok': False, 'error': str(e), 'action': 'upload_file', 'path': rel_path}

    parent = os.path.dirname(target)
    if parent:
        try:
            from lib.project_mod.modifications import _ensure_durable_session_directory
            _ensure_durable_session_directory(parent)
        except Exception as e:
            logger.warning('[Tools] upload makedirs failed for parent of %s: %s', rel_path, e, exc_info=True)
            return {'ok': False, 'error': f'Cannot create directory: {e}',
                    'action': 'upload_file', 'path': rel_path}

    renamed = False
    if os.path.isfile(target) and on_conflict == 'rename':
        new_target = _dedupe_target(target)
        renamed = new_target != target
        target = new_target
    return _publish_uploaded_target(base, target, data, original_path=rel_path,
        description=description, conv_id=conv_id, task_id=task_id,
        is_abs=is_abs, renamed=renamed, on_conflict=on_conflict)


@_with_workspace_writer
def _publish_uploaded_target(base, rel_path, data, *, original_path,
                             description, conv_id, task_id, is_abs,
                             renamed, on_conflict):
    """Revalidate the actual upload name under its own file edit mutex."""
    target = rel_path
    if renamed and on_conflict == 'rename' and os.path.lexists(target):
        return {'ok': False, 'action': 'upload_file', 'path': target,
                'error_kind': 'workspace-busy', 'retryable': True,
                'mutationApplied': False,
                'error': 'Upload rename destination became occupied; no upload was applied. '
                         'Retry to choose a new available filename: ' + target}
    original_content = None
    existed = os.path.isfile(target)
    if existed:  # overwrite path — capture pre-image so undo restores bytes
        try:
            with open(target, 'rb') as f:
                original_content = f.read()
        except Exception as e:
            logger.debug('[Tools] upload pre-image read failed for %s: %s', target, e)
            return {'ok': False, 'action': 'upload_file', 'path': rel_path,
                    'errorKind': EK_READ_FAILED, 'mutationApplied': False,
                    'error': f'Cannot read original file safely; no write was performed: {e}'}

    try:
        _write_with_undo(target, bytes(data), base, target if is_abs else original_path,
                         original_content, conv_id=conv_id, task_id=task_id)
        _touch_for_vscode(target)
        _record_write_freshness(conv_id, target, bytes(data))
        sz = len(data)

        logger.info('upload_file: %s (%s) %s', target, _fmt_size(sz),
                    '[created]' if not (existed and original_content is not None) else '[overwrote]')
        return {
            'ok': True, 'action': 'upload_file', 'path': target,
            'name': os.path.basename(target),
            'created': original_content is None,
            'renamed': renamed, 'bytesWritten': sz,
            'description': description,
        }
    except JournalLockBusy as e:
        return _journal_busy_failure('upload_file', rel_path, e)
    except _AppliedWriteFailure as e:
        return _applied_write_failure('upload_file', rel_path, e)
    except Exception as e:
        logger.error('[Tools] upload_file failed for %s: %s', target, e, exc_info=True)
        return {'ok': False, 'error': str(e), 'action': 'upload_file', 'path': rel_path}


# ═══════════════════════════════════════════════════════
#  apply_diff / apply_diffs
# ═══════════════════════════════════════════════════════

def _indent_tolerant_splice(norm_content, norm_search, replace, replace_all,
                            *, decode, rel_path):
    """Uniform-indent-tolerant matching rung for ``_compute_diff`` (Rust engine)."""
    return _rust_bridge.call('ops_indent_tolerant_splice', {
        'norm_content': norm_content,
        'norm_search': norm_search,
        'replace': replace,
        'replace_all': bool(replace_all),
        'decode': bool(decode),
        'rel_path': rel_path,
    })


def _compute_diff(content, rel_path, search, replace, replace_all=False):
    """Pure match/compute half of ``_apply_one_diff`` (Rust 6-tier match ladder)."""
    try:
        return _rust_bridge.call('ops_compute_diff', {
            'content': content,
            'rel_path': rel_path,
            'search': search,
            'replace': replace,
            'replace_all': bool(replace_all),
        }, strict=True)
    except UnicodeEncodeError as error:
        return {
            'ok': False,
            'action': 'apply_diff',
            'path': rel_path,
            'errorKind': EK_INVALID_EDIT,
            'error': f'Cannot encode planned UTF-8 content: {error}',
        }


_ORIG_COMPUTE_DIFF = _compute_diff


def _run_diff_group(current, ops, *, search_key, replace_key):
    """Run sequential diffs for one file: batched in Rust unless `_compute_diff` is patched."""
    if _compute_diff is _ORIG_COMPUTE_DIFF:
        try:
            batch = _rust_bridge.call('ops_compute_diff_batch', {
                'content': current,
                'ops': [{'rel_path': p['resolved_rp'], 'search': p[search_key],
                         'replace': p[replace_key], 'replace_all': p['replace_all']} for p in ops],
            }, strict=True)
            results = batch['results']
            current = batch['final_content']
        except UnicodeEncodeError:
            results = []
            for p in ops:
                comp = _compute_diff(current, p['resolved_rp'], p[search_key],
                                     p[replace_key], replace_all=p['replace_all'])
                if comp['ok']:
                    current = comp['new_content']
                results.append(comp)
    else:
        results = []
        for p in ops:
            comp = _compute_diff(current, p['resolved_rp'], p[search_key],
                                 p[replace_key], replace_all=p['replace_all'])
            if comp['ok']:
                current = comp['new_content']
            results.append(comp)
    comps, recs, failures = [], [], 0
    for p, comp in zip(ops, results):
        if comp['ok']:
            recs.append({
                'new_content': comp['new_content'], 'original_content': comp['original_content'],
                'reverse_patch': comp['reverse_patch'],
                'attribution_base': p['bp'], 'attribution_rel': p['resolved_rp'],
            })
            comps.append((p, comp, None))
        else:
            comps.append((p, None, comp))
            failures += 1
    return current, comps, recs, failures


def _diff_result_from_comp(rel_path, comp, description, *, syntax_guard=True,
                           abs_path=None):
    """Build the success result dict + logging for one computed diff (Rust)."""
    guard = (_post_edit_guard(rel_path, comp['pre_edit_text'], comp['new_content'],
                              abs_path=abs_path)
             if syntax_guard else '')
    result = _rust_bridge.call('wt_diff_result_dict', {
        'rel_path': rel_path, 'comp': comp, 'description': description, 'guard': guard,
    })
    if guard:
        logger.warning('[SyntaxGuard] %s', guard)
    logger.info('apply_diff: %s (%d lines changed, %dL → %dL%s)',
          rel_path, result['linesChanged'], comp['old_lines'], result['newLines'],
          f', {comp["count"]} replacements' if (comp['replace_all'] and comp['count'] > 1) else '')
    return result


def _commit_diff(target, base, rel_path, comp, description='', conv_id=None, task_id=None):
    """Atomic write + freshness/advisory + undo for one computed diff."""
    try:
        _write_with_undo(target, comp['new_content'], base, rel_path,
                         comp['original_content'], mod_type='apply_diff',
                         reverse_patch=comp['reverse_patch'], conv_id=conv_id, task_id=task_id)
        _touch_for_vscode(target)
        _record_write_freshness(conv_id, target, comp['new_content'].encode('utf-8'))
        return _diff_result_from_comp(rel_path, comp, description,
                                      abs_path=target)
    except JournalLockBusy as e:
        return _journal_busy_failure('apply_diff', rel_path, e)
    except _AppliedWriteFailure as e:
        return _applied_write_failure('apply_diff', rel_path, e)
    except Exception as e:
        logger.error('[Tools] apply_diff write failed for %s: %s', rel_path, e, exc_info=True)
        return {'ok': False, 'error': str(e), 'action': 'apply_diff', 'path': rel_path,
                'errorKind': EK_WRITE_FAILED}


def _apply_one_diff(base, rel_path, search, replace, description='', conv_id=None, replace_all=False, task_id=None):
    """Apply a single search-and-replace to a file.

    Accepts project-relative paths and absolute paths under registered roots.
    """
    try:
        target = _resolve_write_path(base, rel_path, conv_id=conv_id)
    except ValueError as e:
        logger.debug('[Tools] apply_diff path rejected %s: %s', rel_path, e, exc_info=True)
        return {'ok': False, 'error': str(e), 'action': 'apply_diff', 'path': rel_path,
                'errorKind': EK_PATH_INVALID}

    if not os.path.isfile(target):
        return {'ok': False, 'error': f'File not found: {rel_path}',
                'action': 'apply_diff', 'path': rel_path,
                'errorKind': EK_FILE_NOT_FOUND}

    try:
        content = _read_original_text(target)
    except Exception as e:
        logger.warning('[Tools] apply_diff read failed for %s: %s', rel_path, e, exc_info=True)
        return {'ok': False, 'error': f'Cannot read file: {e}',
                'action': 'apply_diff', 'path': rel_path,
                'errorKind': EK_READ_FAILED}

    comp = _compute_diff(content, rel_path, search, replace, replace_all=replace_all)
    if not comp['ok']:
        return comp
    return _commit_diff(target, base, rel_path, comp, description=description,
                        conv_id=conv_id, task_id=task_id)


@_with_workspace_writer
def tool_apply_diff(base, rel_path, search, replace, description='', conv_id=None, replace_all=False, task_id=None):
    """Apply a single search-and-replace edit (backward-compatible entry point)."""
    result = _apply_one_diff(base, rel_path, search, replace, description, conv_id, replace_all=replace_all, task_id=task_id)
    _log_legacy_edit_efficiency(search, replace, ok=result.get('ok'))
    return result


def _invalid_edit_entry_msg(i, edit, expected='{path, search, replace}'):
    """Build an actionable FAIL line for a batch edit that isn't an object."""
    return _rust_bridge.call('ops_invalid_edit_entry_msg', {
        'i': i,
        'is_str': isinstance(edit, str),
        'type_name': type(edit).__name__,
        'expected': expected,
    })


def _pure_addition_stats(search, replace):
    """Return content-only efficiency stats for an additive replacement."""
    if not isinstance(search, str) or not isinstance(replace, str):
        return None
    return _rust_bridge.call('ops_pure_addition_stats', {
        'search': search,
        'replace': replace,
    })


def _log_legacy_edit_efficiency(search, replace, *, ok):
    stats = _pure_addition_stats(search, replace)
    logger.info(
        '[EditEfficiency] surface=legacy_apply_diff ok=%s pure_additive=%s '
        'anchor_chars=%d content_chars=%d arg_chars=%d repeated_unchanged_chars=%d',
        bool(ok), bool(stats),
        stats['anchor_chars'] if stats else len(search or ''),
        stats['content_chars'] if stats else len(replace or ''),
        stats['legacy_arg_chars'] if stats else len(search or '') + len(replace or ''),
        stats['repeated_unchanged_chars'] if stats else 0,
    )


def _commit_edit_group(target, base, recs, conv_id, task_id, *, write_options=None):
    """One physical replacement and one verifiable journal transition per file.

    Per-edit results remain ordered at the caller. Intermediate computations
    never existed on disk and must not mint separate physical post-images.
    """
    first = recs[0]
    final = recs[-1]['new_content']
    try:
        tracked = (_should_record_modification(target, conv_id=conv_id)
                   if write_options is None else write_options['tracked'])
        if tracked:
            _mod_base, _mod_rel = (write_options['attribution'] if write_options is not None
                                  else _mod_attribution(target, first['attribution_base'],
                                                        first['attribution_rel'], conv_id=conv_id))
            reverse_patch = first['reverse_patch']
            if len(recs) > 1:
                original = first['original_content']
                reverse_patch = {'search': final, 'replace': original}
    except Exception as exc:
        logger.warning('[Tools] batch undo evidence preparation failed for %s: %s',
                       target, exc)
        return f'Cannot prepare batch undo evidence; no write was performed: {exc}'
    try:
        _write_with_undo(target, final, first['attribution_base'], first['attribution_rel'],
                         first['original_content'], mod_type='apply_diff',
                         reverse_patch=reverse_patch if tracked else None,
                         conv_id=conv_id, task_id=task_id, tracked=tracked,
                         attribution=(_mod_base, _mod_rel) if tracked else None)
    except (JournalLockBusy, _AppliedWriteFailure) as error:
        return error
    except Exception as e:
        logger.error('[Tools] batch write failed for %s: %s', target, e, exc_info=True)
        return str(e)
    _touch_for_vscode(target)
    _record_write_freshness(conv_id, target, final.encode('utf-8'))
    return None


@_with_workspace_writer
def tool_apply_diffs(base_path, edits, conv_id=None, task_id=None, atomic=False):
    """Apply multiple search-and-replace edits in one batch.

    Edits are grouped by resolved target: each file is read once, its diffs
    are applied in memory sequentially (edit N still sees the result of
    1..N-1), and the final bytes are written once — one atomic write, one
    freshness record and one advisory note per file instead of N.

    Default failure semantics isolate per edit: a failed edit never halts the
    batch and applied edits stay applied (each file's batch is one undo
    transition). With ``atomic=True`` the whole call is all-or-nothing: every
    edit is pre-flight computed first, and when ANY edit fails, no file is
    written at all — the report says what would have applied so the model can
    fix the failures and re-send the batch (aider's git-per-edit discipline,
    without the git dependency).
    """
    if not edits:
        return 'No edits provided.'

    from collections import OrderedDict

    edits_list = list(edits)
    pre = _rust_bridge.call('wt_prepare_apply_diffs', {'edits': edits_list}, sanitize=True)
    strings = {int(k): v for k, v in pre['strings'].items()}
    fail_count = int(pre['fail_count'])
    prepared = []
    for item in pre['prepared']:
        orig = edits_list[item['i'] - 1]
        try:
            bp, resolved_rp = _resolve_base(base_path, item['rp'])
        except ValueError as _rve:
            logger.debug('[write_tools] tool_apply_diffs caught %s: %s', type(_rve).__name__, _rve)
            fail_count += 1
            strings[item['i']] = f'[{item["i"]}] FAIL {item["rp"]} [{EK_PATH_INVALID}]: {_rve}'
            continue
        prepared.append({
            **item, 'search': orig.get('search', ''), 'replace': orig.get('replace', ''),
            'resolved_rp': resolved_rp, 'bp': bp,
        })

    # Resolve the canonical target for each edit and group by it.
    groups = OrderedDict()
    for p in prepared:
        try:
            target = _resolve_write_path(p['bp'], p['resolved_rp'], conv_id=conv_id)
        except ValueError as e:
            p['resolve_err'] = str(e)
            continue
        p['target'] = target
        groups.setdefault(target, []).append(p)

    # One read per file; compute every group's edits fully before any commit
    # so an atomic batch can be rejected without touching the filesystem.
    plans = []      # {'target', 'comps': [(op, comp|None, err_dict|None)], 'recs'}
    comp_failures = 0
    for target, ops in groups.items():
        if not os.path.isfile(target):
            for p in ops:
                _log_legacy_edit_efficiency(p['search'], p['replace'], ok=False)
            errs = _rust_bridge.call('wt_batch_file_error_lines', {
                'ops': [{'i': p['i'], 'rp': p['rp'], 'resolved_rp': p['resolved_rp']} for p in ops],
                'mode': 'apply_diffs', 'error_kind': EK_FILE_NOT_FOUND,
            })
            strings.update({int(k): v for k, v in errs.items()})
            fail_count += len(ops)
            continue
        try:
            current = _read_original_text(target)
        except Exception as e:
            logger.warning('[Tools] apply_diffs read failed for %s: %s', target, e, exc_info=True)
            for p in ops:
                _log_legacy_edit_efficiency(p['search'], p['replace'], ok=False)
            errs = _rust_bridge.call('wt_batch_file_error_lines', {
                'ops': [{'i': p['i'], 'rp': p['rp'], 'resolved_rp': p['resolved_rp']} for p in ops],
                'mode': 'apply_diffs', 'error_kind': EK_READ_FAILED, 'detail': str(e),
            })
            strings.update({int(k): v for k, v in errs.items()})
            fail_count += len(ops)
            continue

        current, comps, recs, failures = _run_diff_group(
            current, ops, search_key='search', replace_key='replace')
        comp_failures += failures
        plans.append({'target': target, 'comps': comps, 'recs': recs})

    resolve_failures = sum(1 for p in prepared if 'resolve_err' in p)
    blocked = atomic and (fail_count > 0 or comp_failures > 0
                          or resolve_failures > 0)

    outcomes = []
    for plan in plans:
        write_err = None
        if plan['recs'] and not blocked:
            write_err = _commit_edit_group(
                plan['target'], plan['recs'][0]['attribution_base'],
                plan['recs'], conv_id, task_id)

        for p, comp, err_dict in plan['comps']:
            if comp is not None:
                if blocked or write_err is None:
                    result = _diff_result_from_comp(p['resolved_rp'], comp, p['desc'],
                                                    abs_path=plan['target'])
                elif isinstance(write_err, JournalLockBusy):
                    result = _journal_busy_failure('apply_diff', p['resolved_rp'], write_err)
                elif isinstance(write_err, _AppliedWriteFailure):
                    result = _applied_write_failure('apply_diff', p['resolved_rp'], write_err)
                else:
                    result = {'ok': False, 'error': write_err,
                              'action': 'apply_diff', 'path': p['resolved_rp'],
                              'errorKind': EK_WRITE_FAILED}
            else:
                result = err_dict
            _log_legacy_edit_efficiency(p['search'], p['replace'],
                                        ok=bool(result['ok']) and not blocked)
            outcomes.append({'i': p['i'], 'rp': p['rp'], 'desc': p['desc'], 'result': result})

    for p in prepared:
        if 'resolve_err' in p:
            _log_legacy_edit_efficiency(p['search'], p['replace'], ok=False)
            strings[p['i']] = (
                f'[{p["i"]}] FAIL {p["rp"]}'
                f' [{EK_PATH_INVALID}]: {p["resolve_err"]}')

    return _rust_bridge.call('wt_format_apply_diffs_report', {
        'total': len(edits), 'blocked': bool(blocked),
        'pre_strings': {str(k): v for k, v in strings.items()},
        'outcomes': outcomes,
    }, sanitize=True)




# ═══════════════════════════════════════════════════════
#  post-write syntax guard (report-only)
# ═══════════════════════════════════════════════════════

_SYNTAX_GUARD_MAX_CHARS = 2_000_000


def _py_parses(text):
    """(ok, err) for text as Python source. Never raises; unverifiable
    inputs (NUL bytes, pathological nesting) count as ok."""
    try:
        ast.parse(text)
        return True, None
    except SyntaxError as e:
        return False, e
    except (ValueError, RecursionError, MemoryError):
        return True, None


def _py_syntax_guard(rel_path, before_text, new_text):
    """Report-only .py guard: warn when a write breaks a previously
    parseable file (or creates a broken new one). Never raises/blocks."""
    if os.environ.get('TOFU_EDIT_SYNTAX_GUARD', '1') == '0':
        return ''
    if not isinstance(rel_path, str) or not rel_path.endswith('.py'):
        return ''
    if not isinstance(new_text, str) or len(new_text) > _SYNTAX_GUARD_MAX_CHARS:
        return ''
    if before_text is not None:
        if len(before_text) > _SYNTAX_GUARD_MAX_CHARS:
            return ''
        pre_ok, _e = _py_parses(before_text)
        if not pre_ok:
            return ''
    post_ok, err = _py_parses(new_text)
    if post_ok:
        return ''
    where = f'line {err.lineno}: {err.msg}' if getattr(err, 'lineno', None) else str(err)
    return _rust_bridge.call('wt_format_py_syntax_guard', {
        'rel_path': rel_path, 'is_new': before_text is None, 'where': where,
    })


def _post_edit_guard(rel_path, before_text, new_text, abs_path=None):
    """Unified report-only post-write guard: in-process Python syntax, then
    JSON / C/C++ via ``_post_edit_checks``. *abs_path* enables the C/C++
    check (cwd + compile_commands discovery); without it that check abstains.
    Never raises, never blocks — warnings ride the ``syntaxWarning`` field."""
    guard = _py_syntax_guard(rel_path, before_text, new_text)
    if guard:
        return guard
    if not isinstance(rel_path, str):
        return ''
    return _post_edit_checks.post_edit_check(
        rel_path, before_text, new_text, abs_path=abs_path)


# ═══════════════════════════════════════════════════════
#  edit_file — unified model-facing edit entry point
# ═══════════════════════════════════════════════════════

def _log_edit_efficiency(anchor, content, *, ok):
    """Emit the per-edit efficiency line for the unified edit_file surface."""
    logger.info(
        '[EditEfficiency] surface=edit_file ok=%s '
        'anchor_chars=%d content_chars=%d arg_chars=%d',
        bool(ok), len(anchor), len(content), len(anchor) + len(content),
    )


def _admit_edit_groups(groups, conv_id, stack):
    """Hold every tracked destination's file journal lock before writes.

    The enclosing writer already holds the file edit mutex of the complete
    write set. File locks are taken in one global (journal, path key) order,
    and each journal gets the same recovery/validation as the individual
    writer. No new intents or user-file writes are prepared during this
    preflight. A busy file fails only the edits of that file.
    """
    from lib.project_mod import journal_locks, modifications as mods
    from lib.project_mod.write_intents import IntentError
    from lib.project_mod.write_recovery import recover_pending_writes

    options, errors, sessions = {}, {}, {}
    for target, ops in groups.items():
        try:
            # Canonical paths identify shared buffers, not workspace authority.
            # A project symlink's referent must not become untracked scratch.
            destinations = []
            seen = set()
            for op in ops:
                lexical = op['target']
                if lexical in seen:
                    continue
                seen.add(lexical)
                if _should_record_modification(lexical, conv_id=conv_id):
                    destinations.append(_write_destination(
                        lexical, op['bp'], op['resolved_rp'], conv_id=conv_id))
            options[target] = {'tracked': bool(destinations)}
            if not destinations:
                continue
            options[target]['attribution'] = destinations[0][:2]
            for mod_base, mod_rel, session_dir in destinations:
                session = sessions.setdefault(session_dir, {'base': mod_base, 'paths': {}})
                session['paths'].setdefault(mod_rel, [])
                if target not in session['paths'][mod_rel]:
                    session['paths'][mod_rel].append(target)
        except Exception as error:
            logger.debug('edit target admission failed for %s: %s', target, error)
            errors[target] = error
    active = getattr(_publication, 'paths', set())
    locks = _rust_bridge.call('wt_order_admission_locks', {'sessions': sessions})
    held = {}
    for directory, _key, rel in locks:
        targets = sessions[directory]['paths'][rel]
        try:
            if (os.path.abspath(directory), rel) in active:
                raise IntentError('Nested project write during journal publication is not allowed')
            stack.enter_context(journal_locks.path_locks(directory, [rel]))
            held.setdefault(directory, set()).add(rel)
        except Exception as error:
            for target in targets:
                errors[target] = error
    for directory, rels in sorted(held.items()):
        try:
            recover_pending_writes(sessions[directory]['base'], held=rels)
            # A later root's corrupt journal must not follow an earlier write.
            # Validation by identity, not a full materialization: an edit must not
            # pay for re-parsing the whole history before writing one file.
            mods._assert_journal_ready(directory)
        except Exception as error:
            for targets in sessions[directory]['paths'].values():
                for target in targets:
                    errors[target] = error
    return options, errors


def _edit_group_failure(path, error):
    action = 'apply_diff'
    if isinstance(error, JournalLockBusy):
        return _journal_busy_failure(action, path, error)
    if isinstance(error, _AppliedWriteFailure):
        return _applied_write_failure(action, path, error)
    return {'ok': False, 'error': str(error), 'action': action, 'path': path,
            'errorKind': EK_WRITE_FAILED}


@_with_workspace_writer
def tool_edit_file(base_path, edits, conv_id=None, task_id=None,
                   atomic=True, batch_path=None):
    """Preflight a sequential replacement batch, then publish one transition per file.

    Atomic preflight is the default: an invalid edit, destination or match
    prevents every write. Only explicit ``atomic=False`` permits legacy partial
    application. This does not promise cross-file rollback after I/O failure.
    Later edits see earlier in-memory changes; receipts keep original indexes.

    ``batch_path`` is the call's declared file for every edit that omits its
    own ``path`` — one batch may still span files by naming a path per edit.
    """
    if not edits:
        return 'No edits provided.'
    if not isinstance(edits, list):
        return 'Error: edit_file edits must be an array of objects.'

    from collections import OrderedDict

    pre = _rust_bridge.call('wt_prepare_edit_file', {
        'edits': edits, 'batch_path': batch_path if isinstance(batch_path, str) else None,
    }, sanitize=True)
    strings = {int(k): v for k, v in pre['strings'].items()}
    prepared = []
    for item in pre['prepared']:
        orig = edits[item['i'] - 1]
        try:
            bp, resolved_rp = _resolve_base(base_path, item['rp'], conv_id=conv_id)
        except ValueError as exc:
            logger.debug('[write_tools] tool_edit_file path rejected: %s', exc)
            strings[item['i']] = f'[{item["i"]}] FAIL {item["rp"]} [{EK_PATH_INVALID}]: {exc}'
            continue
        prepared.append({
            **item, 'anchor': orig['anchor'], 'content': orig['content'],
            'resolved_rp': resolved_rp, 'bp': bp,
        })

    # Resolve canonical targets and group edits by file.
    groups = OrderedDict()
    for p in prepared:
        try:
            target = _resolve_write_path(p['bp'], p['resolved_rp'], conv_id=conv_id)
        except ValueError as e:
            p['resolve_err'] = str(e)
            continue
        p['target'] = target
        groups.setdefault(os.path.realpath(target), []).append(p)

    # Path failures join the same whole-batch preflight, before any publication.
    for p in prepared:
        if 'resolve_err' in p:
            _log_edit_efficiency(p['anchor'], p['content'], ok=False)
            strings[p['i']] = (
                f'[{p["i"]}] FAIL {p["rp"]} [replace] '
                f'[{EK_PATH_INVALID}]: {p["resolve_err"]}')

    return _execute_edit_file_plan(
        groups, strings, len(edits), conv_id, task_id, atomic=atomic is not False)


def _execute_edit_file_plan(groups, strings, total, conv_id, task_id, *, atomic):
    """Plan every file, publish under journal admission, then report.

    Reads, matching and encoding need no project journal admission: this call
    already holds the edit mutex of every target, and publication re-verifies
    each original before replacing it. Admission covers only recovery, journal
    validation and publication of a batch that will write, so an edit of
    another file in the project never waits for this call's matching or
    report-only checks, and a rejected batch never waits at all.
    """
    from contextlib import ExitStack

    plans, fail_count = _plan_edit_groups(groups, strings)
    write_errors = {}
    if (any(recs for *_plan, recs in plans)
            and not _edit_preflight_rejected(plans, fail_count, atomic)):
        with ExitStack() as stack:
            options, admission_errors = _admit_edit_groups(
                {target: ops for target, ops, *_rest, recs in plans if recs},
                conv_id, stack)
            plans = [_admitted_edit_plan(plan, admission_errors) for plan in plans]
            if not _edit_preflight_rejected(plans, fail_count, atomic):
                for target, _ops, _before, _after, _comps, recs in plans:
                    if recs:
                        write_errors[target] = _commit_edit_group(
                            target, recs[0]['attribution_base'], recs, conv_id, task_id,
                            write_options=options.get(target))
    return _report_edit_plans(
        plans, strings, total, fail_count, write_errors,
        rejected=_edit_preflight_rejected(plans, fail_count, atomic))


def _edit_preflight_rejected(plans, fail_count, atomic):
    return atomic and bool(fail_count or any(
        comp is None for _target, _ops, _before, _after, comps, _recs in plans
        for _p, comp, _err in comps))


def _admitted_edit_plan(plan, admission_errors):
    """An unavailable destination journal fails that file's edits before any write."""
    target, ops, before_batch, current, comps, _recs = plan
    if target not in admission_errors:
        return plan
    comps = [(p, None, err or _edit_group_failure(
        p['resolved_rp'], admission_errors[target]))
        for p, _comp, err in comps]
    return target, ops, before_batch, current, comps, []


def _plan_edit_groups(groups, strings):
    """Read and compute every file's final buffer; no publication or receipt."""
    plans = []
    fail_count = len(strings)
    for target, ops in groups.items():
        if not os.path.isfile(target):
            for p in ops:
                _log_edit_efficiency(p['anchor'], p['content'], ok=False)
            errs = _rust_bridge.call('wt_batch_file_error_lines', {
                'ops': [{'i': p['i'], 'rp': p['rp'], 'resolved_rp': p['resolved_rp']} for p in ops],
                'mode': 'edit_file', 'error_kind': EK_FILE_NOT_FOUND,
            })
            strings.update({int(k): v for k, v in errs.items()})
            fail_count += len(ops)
            continue
        try:
            current = _read_original_text(target)
        except Exception as e:
            logger.warning('[Tools] edit_file read failed for %s: %s', target, e, exc_info=True)
            for p in ops:
                _log_edit_efficiency(p['anchor'], p['content'], ok=False)
            errs = _rust_bridge.call('wt_batch_file_error_lines', {
                'ops': [{'i': p['i'], 'rp': p['rp'], 'resolved_rp': p['resolved_rp']} for p in ops],
                'mode': 'edit_file', 'error_kind': EK_READ_FAILED, 'detail': str(e),
            })
            strings.update({int(k): v for k, v in errs.items()})
            fail_count += len(ops)
            continue

        before_batch = current
        current, comps, recs, _failures = _run_diff_group(
            current, ops, search_key='anchor', replace_key='content')

        if recs:
            try:
                # UTF-8 encoding is deterministic validation, not later I/O.
                # Validate final buffers before any preceding file is published.
                current.encode('utf-8')
            except UnicodeEncodeError as error:
                comps = [(p, None, err or {
                    'ok': False, 'errorKind': EK_INVALID_EDIT,
                    'error': f'Cannot encode planned UTF-8 content: {error}',
                }) for p, _comp, err in comps]
                recs = []
        plans.append((target, ops, before_batch, current, comps, recs))
    return plans, fail_count


def _report_edit_plans(plans, strings, total, fail_count, write_errors, *, rejected):
    """Per-edit receipts in request order, after journal admission is released (Rust)."""
    outcomes = []
    warnings = {}
    for target, ops, before_batch, current, comps, recs in plans:
        write_err = write_errors.get(target)
        for p, comp, err_dict in comps:
            if comp is not None and rejected:
                _log_edit_efficiency(p['anchor'], p['content'], ok=False)
                outcomes.append({'i': p['i'], 'rp': p['rp'], 'desc': p['desc'], 'skipped': True})
                continue
            if comp is not None:
                result = (_diff_result_from_comp(p['resolved_rp'], comp, p['desc'], syntax_guard=False)
                          if write_err is None else _edit_group_failure(p['resolved_rp'], write_err))
            else:
                result = err_dict
            _log_edit_efficiency(p['anchor'], p['content'], ok=result['ok'])
            outcomes.append({'i': p['i'], 'rp': p['rp'], 'desc': p['desc'], 'result': result})

        if recs and write_err is None and not rejected:
            warning = _post_edit_guard(ops[0]['resolved_rp'], before_batch,
                                       current, abs_path=target)
            if warning:
                last_ok = next(p['i'] for p, comp, _err in reversed(comps)
                               if comp is not None)
                warnings[str(last_ok)] = warning
                logger.warning('[SyntaxGuard] %s', warning)

    return _rust_bridge.call('wt_format_edit_file_report', {
        'total': int(total), 'rejected': bool(rejected),
        'pre_strings': {str(k): v for k, v in strings.items()},
        'outcomes': outcomes, 'warnings': warnings,
    }, sanitize=True)
