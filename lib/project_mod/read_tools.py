"""Project read-only tools — list_dir, read_file(s), grep, find_files.

Extracted from tools.py for modularity. Re-exported via tools.py for backward compat.
"""

import base64
import os
import re
import shutil
import stat
import subprocess
import threading
import time
from concurrent.futures import Future, wait
from collections import deque
from lib.observability import InstrumentedThreadPoolExecutor

from lib.log import get_logger
from lib.project_mod.config import (
    BINARY_EXTENSIONS,
    IGNORE_DIRS,
    IGNORE_FILES,
    MAX_GREP_RESULTS,
)
from lib.project_mod.config import (
    _state as _project_state,
)
from lib.project_mod.scanner import (
    _fmt_size,
    _safe_path,
)
from lib.project_mod.grep_engine import SearchRequest, run_search
from lib.project_mod import _rust_bridge, glob_match, grep_timeout_circuit, tree_index
from lib.tools.execution_timing import timing_phase

logger = get_logger(__name__)

# Detect ripgrep at module load time (5x faster than GNU grep on our codebase)
_HAS_RG = shutil.which('rg') is not None
if _HAS_RG:
    logger.info('[Tools] ripgrep detected — using rg as primary grep engine')
else:
    logger.info('[Tools] ripgrep not found — using GNU grep')

# Detect fd-find at module load time (3-4x faster than GNU find / Python os.walk)
_FD_BIN = shutil.which('fd') or shutil.which('fdfind')  # Debian names it fdfind
if _FD_BIN:
    logger.info('[Tools] fd-find detected at %s — using fd as primary find engine', _FD_BIN)
else:
    logger.info('[Tools] fd-find not found — using Python os.walk for find_files')


# ── SVG inline-render signal ──────────────────────────────────────────
# An SVG file is read as TEXT (its XML source enters the model stream
# unchanged — the model should see the markup). But the frontend can ALSO
# render that markup visually, like an image. read_files returns a plain
# str for text, so there is no room to attach a render descriptor to the
# result itself. We bridge it out-of-band via a per-thread collector — the
# same race-free seam write_tools uses for workspace-root signals: the
# synchronous handler→execute_tool→tool_read_files call chain runs in one
# thread, so a thread-local list is safe. The project tool handler drains
# it after the read and attaches the data URIs to the tool-round meta.

_svg_signal = threading.local()

# Cap on how large an SVG we inline-render (the base64 data URI rides the
# tool-round meta to the browser; a giant SVG would bloat the payload).
_MAX_SVG_RENDER_BYTES = 512 * 1024


def _signal_svg_render(filename, svg_source):
    """Record an SVG whose source should also be rendered inline on the frontend.

    Appends ``{filename, uri}`` to the current thread's pending list (created
    lazily), where ``uri`` is a ``data:image/svg+xml;base64,...`` URL the
    browser can drop into an ``<img src>``. Drained by the project tool
    handler via :func:`drain_svg_render_signals` after the read runs.
    """
    if not svg_source or len(svg_source.encode('utf-8', 'ignore')) > _MAX_SVG_RENDER_BYTES:
        return
    try:
        b64 = base64.b64encode(svg_source.encode('utf-8')).decode('ascii')
    except Exception as e:
        logger.debug('[Tools] svg render encode failed for %s: %s', filename, e)
        return
    pending = getattr(_svg_signal, 'pending', None)
    if pending is None:
        pending = []
        _svg_signal.pending = pending
    pending.append({
        'filename': filename,
        'format': 'svg',
        'uri': f'data:image/svg+xml;base64,{b64}',
    })


def drain_svg_render_signals():
    """Return and clear the current thread's pending SVG-render signals.

    Returns a list of ``{filename, format, uri}`` dicts (empty when none).
    Called by the project tool handler immediately after read_files runs, so
    the SVG source can be surfaced as an inline ``<img>`` in the tool round.
    """
    pending = getattr(_svg_signal, 'pending', None)
    if not pending:
        return []
    _svg_signal.pending = []
    return list(pending)


def _is_svg_path(path):
    """True when *path* names an SVG file (by extension)."""
    return isinstance(path, str) and path.lower().endswith('.svg')


def _maybe_signal_svg(target, rel_path):
    """If *target* is a readable SVG under the render cap, signal its source.

    Best-effort: reads the raw XML from disk and hands it to
    :func:`_signal_svg_render` so the frontend can render it inline. Any
    failure is logged at debug and skipped — the text read is unaffected.
    """
    if not _is_svg_path(rel_path):
        return
    try:
        if not os.path.isfile(target):
            return
        if os.path.getsize(target) > _MAX_SVG_RENDER_BYTES:
            return
        with open(target, encoding='utf-8', errors='replace') as f:
            source = f.read()
    except OSError as e:
        logger.debug('[Tools] svg render read failed for %s: %s', rel_path, e)
        return
    _signal_svg_render(os.path.basename(rel_path), source)


# ═══════════════════════════════════════════════════════
#  list_dir
# ═══════════════════════════════════════════════════════

_LIST_DIR_SCAN_LIMIT = 10_000
_LIST_DIR_ENTRY_LIMIT = 1_000
_LIST_DIR_OUTPUT_CHAR_LIMIT = 64_000


def _scan_directory_entries(target, *, show_hidden=False,
                            include_directory_stat=False,
                            respect_project_ignores=True,
                            include_non_regular=False):
    """Return a bounded, sorted directory snapshot (Rust engine)."""
    try:
        rows, truncated, scanned = _rust_bridge.call('read_scan_dir_entries', {
            'target': target, 'show_hidden': bool(show_hidden),
            'include_directory_stat': bool(include_directory_stat),
            'respect_project_ignores': bool(respect_project_ignores),
            'include_non_regular': bool(include_non_regular), 'ignore_dirs': list(IGNORE_DIRS),
            'scan_limit': _LIST_DIR_SCAN_LIMIT, 'entry_limit': _LIST_DIR_ENTRY_LIMIT,
        })
    except RuntimeError as exc:
        raise OSError(str(exc)) from exc
    return rows, bool(truncated), int(scanned)


def tool_list_dir(base, rel_path='.', *, show_hidden=False,
                  shell_compatible=False):
    try:
        target = _safe_path(base, rel_path)
    except ValueError as e:
        logger.debug('[Tools] list_dir safe_path rejected %s: %s', rel_path, e, exc_info=True)
        return str(e)
    if not os.path.isdir(target):
        return f'Not a directory: {rel_path}'
    try:
        entries, truncated, scanned = _scan_directory_entries(
            target,
            show_hidden=show_hidden,
            respect_project_ignores=not shell_compatible,
            include_non_regular=shell_compatible,
        )
    except (PermissionError, OSError):
        logger.debug('[Tools] list_dir unable to scan %s', rel_path,
                     exc_info=True)
        return f'Unable to list directory: {rel_path}'
    summary = None
    is_root = rel_path in ('.', '', None) and target == base
    if not shell_compatible and is_root:
        try:
            summary = {
                'fileCount': _project_state.get('fileCount', 0),
                'dirCount': _project_state.get('dirCount', 0),
                'totalSize': _project_state.get('totalSize', 0),
                'languages': dict(_project_state.get('languages') or {}),
            }
        except Exception as e:
            logger.debug('[ProjectTools] Non-critical: project summary unavailable for list_dir: %s', e, exc_info=True)
    return _rust_bridge.call('rt_render_list_dir', {
        'rel_path': rel_path or '.', 'entries': entries, 'truncated': bool(truncated),
        'scanned': int(scanned), 'char_limit': _LIST_DIR_OUTPUT_CHAR_LIMIT,
        'shell_compatible': bool(shell_compatible), 'is_root': bool(is_root),
        'project_summary': summary, 'binary_exts': list(BINARY_EXTENSIONS),
    })


# ═══════════════════════════════════════════════════════
#  Symbol extraction for code files
# ═══════════════════════════════════════════════════════

def _extract_symbols(text, ext, max_symbols=20):
    """Extract top-level symbol names (def/class/CONSTANT) from source code (Rust engine)."""
    return _rust_bridge.call('read_extract_symbols', {
        'text': text, 'ext': ext, 'max_symbols': int(max_symbols),
    })


# ═══════════════════════════════════════════════════════
#  read_file / read_files
# ═══════════════════════════════════════════════════════

def _is_absolute_path(path: str) -> bool:
    """Check if a path is absolute (starts with / or ~) rather than project-relative."""
    if not path:
        return False
    return path.startswith('/') or path.startswith('~')


def _has_explicit_line_range(start_line, end_line) -> bool:
    """True when the caller supplied either bound, including zero.

    Truthiness is unsafe at this contract boundary: ``0`` is invalid for a
    1-based range, but it must never be reinterpreted as "no range" and turn
    a bounded recovery attempt into a whole-file read.
    """
    return start_line is not None or end_line is not None


def _line_range_validation_error(path, start_line, end_line) -> str:
    """Reject invalid 1-based bounds before any file body is materialized (Rust)."""
    if start_line is None and end_line is None:
        return ''
    return _rust_bridge.call('rt_validate_line_range', {
        'path': str(path), 'start_line': start_line, 'end_line': end_line,
    }, sanitize=True)


def _unrooted_text_snapshot(path: str):
    """Descriptor-pinned bytes of an absolute UTF-8 text file, or ``None``.

    The filesystem root is the semantic root, so the snapshot names the same
    canonical absolute path an edit resolves to whether or not a containing
    tree is registered now or later. Evidence conditions match project reads:
    media/document formats, non-UTF-8 or NUL-bearing bytes, symlinked path
    components and files changing mid-read return ``None``. Like
    ``read_local_file``, a non-regular node is never opened.
    """
    from lib.file_reader import IMAGE_EXTENSIONS, OFFICE_EXTENSIONS, PDF_EXTENSIONS
    target = os.path.abspath(os.path.expanduser(path))
    if os.path.splitext(target)[1].lower() in (
            IMAGE_EXTENSIONS | PDF_EXTENSIONS | OFFICE_EXTENSIONS):
        return None
    from lib.artifacts.file_snapshot import read_project_snapshot
    try:
        if not stat.S_ISREG(os.lstat(target).st_mode):
            return None
        return read_project_snapshot(target, [os.sep], include_bytes=True,
                                     utf8_text=True, allow_empty=True)
    except (OSError, ValueError) as error:
        logger.debug('[ReadTools] absolute read snapshot unavailable for %s: %s', path, error)
        return None


def _read_absolute_file(path: str, start_line=None, end_line=None, *, read_observations=None):
    """Read a file by absolute path, supporting images, PDFs, Office docs, and text.

    Delegates to ``lib.file_reader`` for binary format detection and encoding
    handling.  Adds line-range support on top for text results.

    UTF-8 text renders from one descriptor-pinned snapshot, and a successful
    read appends its host-owned observation to ``read_observations`` exactly
    like a registered-root read. Without a snapshot the file is displayed
    but issues no read-before-edit or freshness evidence.

    Args:
        path: Absolute file path (may start with ~ for home expansion).
        start_line: Optional start line (1-based).
        end_line: Optional end line (inclusive).

    Returns:
        For images: dict with ``__screenshot__`` protocol.
        For all other files: str with extracted text content.
    """
    range_error = _line_range_validation_error(path, start_line, end_line)
    if range_error:
        return range_error

    from lib.project_mod.abs_path_guard import AbsPathDenied, enforce_abs_read
    try:
        enforce_abs_read(path)
    except AbsPathDenied as e:
        logger.debug('[ReadTools] absolute read denied for %s: %s', path, e)
        return f'Error: {e}'

    with timing_phase('file_read') as measurement:
        snapshot = _unrooted_text_snapshot(path)
        if snapshot is None:
            from lib.file_reader import read_local_file as _read_local
            result = _read_local(path)
        elif measurement is not None:
            measurement['bytes_read'] += snapshot.size
    if snapshot is not None:
        from lib.file_reader import render_text_bytes
        with timing_phase('read_render'):
            result = render_text_bytes(snapshot.content, os.path.basename(snapshot.path),
                                       snapshot.size)

    # Images return a dict — line ranges don't apply
    if isinstance(result, dict) and result.get('__screenshot__'):
        return result

    if (isinstance(result, str)
            and _has_explicit_line_range(start_line, end_line)
            and not result.startswith('Error:')):
        filename = os.path.basename(os.path.abspath(os.path.expanduser(path)))
        sliced = _rust_bridge.call('rt_slice_text_lines', {
            'mode': 'absolute', 'text': result, 'display_name': filename,
            'start_line': start_line, 'end_line': end_line,
        })
        result = sliced['rendered']
        if not sliced['ok']:
            return result

    if (snapshot is not None and isinstance(read_observations, list)
            and not result.startswith('Error:')):
        from lib.write_freshness import observation_from_snapshot
        read_observations.append(observation_from_snapshot(snapshot))
    return result


def _read_project_file(base, rel_path, start_line=None, end_line=None, _pre_stat=None,
                       *, source_capture=None, source_roots=(), read_observations=None):
    """Read a single project-relative file.  Internal helper for tool_read_files.

    Handles safe-path validation, data-file detection, symbol TOC extraction,
    and truncation.  Absolute paths are NOT handled here — the caller
    (tool_read_files) routes those to _read_absolute_file.
    """
    range_error = _line_range_validation_error(
        rel_path, start_line, end_line)
    if range_error:
        return range_error

    try:
        target = _safe_path(base, rel_path)
    except ValueError as e:
        logger.debug('[Tools] read_file safe_path rejected %s: %s', rel_path, e, exc_info=True)
        # Scoped absolute-read denials say "Access denied" rather than the
        # standard read-error prefix. Keep their explanation and make the
        # per-item projection classify the refusal as an error, not success.
        detail = str(e)
        return f'Error: {detail}' if detail.startswith('Access denied:') else detail
    # ONE stat for existence/type + size, reused across this read instead of
    # os.path.isfile + os.path.getsize (which each re-stat the file on FUSE).
    try:
        st = _pre_stat if _pre_stat is not None else os.stat(target)
    except OSError as e:
        logger.debug('[Tools] read_file stat failed for %s: %s', rel_path, e)
        return f'File not found: {rel_path}'
    if not stat.S_ISREG(st.st_mode):
        return f'File not found: {rel_path}'
    sz = st.st_size

    # ── Binary / image classification (mirror _read_absolute_file) ──
    # Done AFTER path resolution so it applies to project-RELATIVE paths
    # too — file type is keyed on the file, never on absolute-vs-relative.
    # Images → read_local_file returns a __screenshot__ dict so the base64
    # rides the native image_url protocol and NEVER enters the text stream.
    # PDFs / Office → text extraction.  Without this a relative-path image
    # (e.g. static/icons/x.png) was opened with errors='replace', decoded to
    # ~1 char/byte of U+FFFD garbage, and tokenised as text — conv
    # mqgfkmxy (2026-06-16): four sub-512KB PNGs → 1.7M chars → 1.36M
    # tokens → fatal HTTP 400.  Text-with-binary-extension (.svg XML,
    # .min.js) is deliberately NOT diverted here; it falls through to the
    # text reader, which applies a content-based binary sniff below.
    ext = os.path.splitext(target)[1].lower()
    from lib.file_reader import (
        IMAGE_EXTENSIONS as _IMG_EXT,
        OFFICE_EXTENSIONS as _OFF_EXT,
        PDF_EXTENSIONS as _PDF_EXT,
    )
    if ext in _IMG_EXT or ext in _PDF_EXT or ext in _OFF_EXT:
        from lib.file_reader import read_local_file
        with timing_phase('file_read', bytes_read=sz):
            return read_local_file(target)

    snapshot = None
    from lib.artifacts.file_snapshot import read_project_snapshot
    try:
        if source_capture is not None and os.path.abspath(base) not in source_roots:
            raise PermissionError('File source requires a verified project root')
        with timing_phase('file_read') as measurement:
            snapshot = read_project_snapshot(rel_path, [os.path.abspath(base)], include_bytes=True,
                check=source_capture.check if source_capture is not None else None,
                utf8_text=True, allow_empty=True)
            if measurement is not None:
                measurement['bytes_read'] += snapshot.size
        sz = snapshot.size
    except (OSError, ValueError) as error:
        if source_capture is not None:
            return f'Error binding file source for {rel_path}: {error}'
        # Preserve legacy display for unsupported encodings/paths, but it is
        # not descriptor/root-bound evidence and must not issue a token.
        logger.debug('[Tools] read snapshot unavailable for %s: %s', rel_path, error)

    try:
        if snapshot is not None:
            _head = snapshot.content[:8192]
        else:
            with open(target, 'rb') as _bf:
                _head = _bf.read(8192)
        if _head and _rust_bridge.call('rt_binary_sniff', {
            'head_b64': base64.b64encode(_head).decode('ascii'),
        }):
            from lib.file_reader import video_reader_hint
            return _rust_bridge.call('rt_format_binary_notice', {
                'rel_path': rel_path, 'size_str': _fmt_size(sz),
                'video_hint': video_reader_hint(_head, rel_path),
            })
    except OSError as e:
        logger.debug('[Tools] read_file binary sniff failed for %s: %s', rel_path, e)

    try:
        import io
        reader = (io.TextIOWrapper(io.BytesIO(snapshot.content), encoding='utf-8')
                  if snapshot is not None else open(target, errors='replace'))
        with timing_phase('read_render'), reader as f:
            raw_text = f.read()
            if not _has_explicit_line_range(start_line, end_line) and sz >= 8 << 20:
                try:
                    os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
                except (OSError, AttributeError) as e:
                    logger.debug('[Tools] fadvise skipped for %s: %s', rel_path, e)
            sliced = _rust_bridge.call('rt_slice_text_lines', {
                'mode': 'project', 'text': raw_text, 'display_name': rel_path,
                'start_line': start_line, 'end_line': end_line,
                'size_bytes': int(sz), 'ext': os.path.splitext(rel_path)[1].lower(),
            })
            if not sliced['ok']:
                return sliced['rendered']
            header, text = sliced['header'], sliced['body']
        if snapshot is None:
            header = '[Unverified file read: descriptor/root-bound snapshot unavailable]\n' + header
        if snapshot is not None and source_capture is not None:
            source = source_capture.bind(snapshot, roots=source_roots)
            import json
            text += '\n[File source: ' + json.dumps(source, ensure_ascii=False) + ']'
        if snapshot is not None and isinstance(read_observations, list):
            from lib.write_freshness import observation_from_snapshot
            read_observations.append(observation_from_snapshot(snapshot))
        return header + text
    except Exception as e:
        logger.warning('[Tools] read_file failed for %s: %s', rel_path, e, exc_info=True)
        return f'Error reading {rel_path}: {e}'


def _normalize_line_range(start_line, end_line):
    """Return ``(start, end, swapped)`` with a reversed range corrected (Rust engine)."""
    res = _rust_bridge.call('read_normalize_line_range', {
        'start_line': start_line, 'end_line': end_line,
    })
    return res[0], res[1], bool(res[2])



# Chars served by ONE no-range attachment read. Deliberately below the
# tool-result persistence threshold (compaction TOOL_RESULT_MAX_CHARS,
# default 60k) so the model pages a long document by line range instead of
# bouncing the whole body into a spill file.
_ATTACHMENT_READ_CHARS = 60_000


def _read_attachment_text_ref(ref, start_line, end_line, *, task):
    """Read an uploaded-attachment ref as a virtual, line-paged text file.

    The extracted text lives in the durable attachment store (no filesystem
    path the model could name); it is materialized once per call and sliced
    by ``start_line``/``end_line`` exactly like a real file, so a long
    document is a sliding window away instead of being truncated forever.
    """
    range_error = _line_range_validation_error(ref, start_line, end_line)
    if range_error:
        return range_error

    from lib.attachments import read_text_attachment_ref
    messages = task.get('messages') if isinstance(task, dict) else None
    user_id = task.get('_userId') if isinstance(task, dict) else None
    resolved = read_text_attachment_ref(
        ref, user_id=user_id, messages=messages)
    if resolved is None:
        return (f'Error: could not resolve attachment reference {ref!r}. '
                'The uploaded file may have been deleted, or the reference '
                'does not belong to this conversation.')
    name = str(resolved.get('name') or ref)
    text = str(resolved.get('text') or '')
    pages = int(resolved.get('pages') or 0)
    page_part = f', {pages} pages' if pages else ''
    if resolved.get('truncated'):
        text += ('\n[attachment text beyond the read-back limit is not '
                 'addressable]')
    return _rust_bridge.call('rt_slice_text_lines', {
        'mode': 'attachment', 'text': text, 'display_name': name,
        'start_line': start_line, 'end_line': end_line,
        'page_part': page_part, 'max_chars': _ATTACHMENT_READ_CHARS, 'ref_id': str(ref),
    })['rendered']


def tool_read_files(base, reads, *, result_items=None, task=None, source_capture=None,
                    source_roots=(), read_observations=None):
    """Batch-read multiple files (or file ranges) in one call.

    Each spec in *reads* is ``{path, start_line?, end_line?}``.
    Multi-root callers may attach ``_base`` per-spec to override the
    default *base* for that particular file.

    ``result_items`` is an optional request-owned sink for bounded structured
    per-file previews.  It does not change the legacy text return; the task
    result-envelope boundary consumes and discards the sidecar items.

    ``task`` (optional) carries the owner id and conversation messages so an
    ``att_media_<id>`` / ``att_txt_<hash>`` uploaded-attachment reference can
    be resolved to its extracted text (a virtual, line-paged file).

    Absolute paths (starting with ``/`` or ``~``) are routed to
    ``_read_absolute_file`` and bypass the project sandbox.
    """
    if not reads or not isinstance(reads, list):
        return (
            'Error: "reads" must be a non-empty array of {path, start_line?, end_line?} objects. '
            'Example: {"reads": [{"path": "src/main.py"}]}'
        )

    norm = _rust_bridge.call('rt_normalize_read_specs', {
        'reads': [
            {k: spec[k] for k in ('path', 'start_line', 'end_line') if k in spec}
            if isinstance(spec, dict) else None
            for spec in reads
        ],
    }, sanitize=True)
    for orig, cleaned in zip(reads, norm['reads']):
        if isinstance(orig, dict) and isinstance(cleaned, dict):
            for k in ('start_line', 'end_line'):
                if k in cleaned:
                    orig[k] = cleaned[k]
    swapped_paths = norm['swapped_paths']
    for item in norm['swapped_log']:
        logger.info('[Tools] read_files: reversed line range %s=%s-%s corrected to %s-%s',
                    item['path'], item['orig_start'], item['orig_end'],
                    item['orig_end'], item['orig_start'])

    parts = []
    image_results = {}  # index → dict for __screenshot__ results

    def _record_result(index, spec, result, *, status=None):
        if not isinstance(result_items, list):
            return
        from lib.tools.result_projection import file_read_result_projection_item
        with timing_phase('read_render'):
            result_items.append(file_read_result_projection_item(
                index=index + 1,
                path=spec.get('_display_path', spec.get('path', '?'))
                if isinstance(spec, dict) else '?',
                result=result,
                start_line=spec.get('start_line') if isinstance(spec, dict) else None,
                end_line=spec.get('end_line') if isinstance(spec, dict) else None,
                status=status,
            ))


    for i, spec in enumerate(reads):
        if not isinstance(spec, dict) or 'path' not in spec:
            error = f'[{i+1}] Error: each entry must have a "path" field'
            parts.append(error)
            _record_result(i, spec, error, status='error')
            continue
        if '_path_error' in spec:
            error = f'[{i+1}] Error: {spec["_path_error"]}'
            parts.append(error)
            _record_result(i, spec, error, status='error')
            continue
        rel_path = spec['path']
        sl = spec.get('start_line')
        el = spec.get('end_line')
        spec_base = spec.get('_base', base)  # per-spec base override (multi-root)

        if _is_absolute_path(rel_path):
            from lib.project_mod.abs_path_guard import AbsPathDenied, enforce_abs_read
            try:
                enforce_abs_read(rel_path)
            except AbsPathDenied as error:
                result = f'Error: {error}'
                parts.append(result)
                _record_result(i, spec, result, status='error')
                continue
            absolute = os.path.abspath(os.path.expanduser(rel_path))
            roots = list(source_roots) if source_roots else ([base] if base else [])
            matched_root = _rust_bridge.call('rt_resolve_abs_within_roots', {
                'absolute': absolute, 'roots': roots,
            })
            if matched_root:
                spec_base, rel_path = matched_root['base'], matched_root['rel_path']

        # Route: uploaded-attachment reference (att_media_ / att_txt_) → the
        # durable attachment store, read as a virtual line-paged text file.
        if isinstance(rel_path, str) and rel_path.startswith(
                ('att_media_', 'att_txt_')):
            with timing_phase('file_read'):
                result = _read_attachment_text_ref(rel_path, sl, el, task=task)
            if (not result.startswith('Error:')
                    and isinstance(spec, dict)):
                from lib.attachments import attachment_display_name
                _exact = attachment_display_name(rel_path)
                if _exact:
                    spec['_display_path'] = _exact
            parts.append(result)
            _record_result(i, spec, result)
            continue

        # Route: absolute paths → _read_absolute_file (images, PDFs, Office, text)
        if _is_absolute_path(rel_path):
            result = _read_absolute_file(rel_path, sl, el,
                                         read_observations=read_observations)
            # SVG reads as text (model sees the markup); ALSO signal its
            # source so the frontend can render it inline like an image.
            if isinstance(result, str) and not result.startswith('Error:'):
                _maybe_signal_svg(os.path.abspath(os.path.expanduser(rel_path)), rel_path)
            # Image results are dicts — track separately
            if isinstance(result, dict) and result.get('__screenshot__'):
                text_fallback = result.get('_text_fallback', 'Image loaded.')
                image_results[i] = result
                parts.append(text_fallback)
                _record_result(i, spec, result)
                continue
            # Text/PDF/Office result — retain the complete observation
            if isinstance(result, str):
                parts.append(result)
                _record_result(i, spec, result)
                continue
            rendered = str(result)
            parts.append(rendered)
            _record_result(i, spec, rendered)
            continue

        # Explicit ranges are an end-to-end contract: callers use them to
        # recover from a compacted whole-file result, and the loop breaker
        # reasons about the lines that were actually returned.  Never widen a
        # project-relative range based on file size.  Omitting both bounds is
        # the one and only whole-file request shape, matching absolute paths
        # and uploaded-attachment virtual files above.
        result = _read_project_file(spec_base, rel_path, sl, el,
            source_capture=source_capture, source_roots=source_roots,
            read_observations=read_observations)
        # Relative-path images/PDFs/Office now return a __screenshot__ dict
        # (parity with the absolute branch) — track separately so base64
        # never reaches the text accumulator below.
        if isinstance(result, dict) and result.get('__screenshot__'):
            result['filename'] = os.path.basename(rel_path)
            text_fallback = result.get('_text_fallback', 'Image loaded.')
            image_results[i] = result
            parts.append(text_fallback)
            _record_result(i, spec, result)
            continue
        # SVG reads as text (model sees the markup); ALSO signal its source
        # so the frontend can render it inline like an image.
        if isinstance(result, str) and not result.startswith(('Error', 'File not found')):
            try:
                _svg_target = _safe_path(spec_base, rel_path)
                _maybe_signal_svg(_svg_target, rel_path)
            except ValueError as e:
                logger.debug('[Tools] svg signal safe_path rejected %s: %s', rel_path, e)
        parts.append(result)
        _record_result(i, spec, result)

    text_result = _rust_bridge.call('rt_format_read_files_text', {
        'parts': parts, 'swapped_paths': swapped_paths,
    })

    # If any image results, return a mixed result with __batch_images__
    if image_results:
        return {
            '__batch_images__': image_results,
            '_text_content': text_result,
        }
    return text_result


# ═══════════════════════════════════════════════════════
#  inspect_image
# ═══════════════════════════════════════════════════════

def tool_inspect_image(base, path, *, crop=None, rotate=0, zoom=None, grid=False,
                       messages=None, user_id=None):
    """Re-render a region of an image at full resolution (zoom/rotate/crop).

    Resolution order:
      1. **Uploaded-attachment reference** (``/api/images/<f>``, ``data:`` URI,
         ``http(s)://`` URL) — resolved via the centralized
         :func:`lib.attachments.resolve_attachment` to the ORIGINAL bytes,
         then transformed in memory. This is how a chat-uploaded image (which
         has NO filesystem path the model can name) is inspected — the fix for
         the model inventing a bogus ``/dev/null`` path.
      2. **Filesystem path** — absolute / ~ paths pass the remote-caller guard like read_files,
         project-relative paths resolve under ``base``; delegates to
         :func:`lib.file_reader.inspect_image_file`.

    Returns a ``__screenshot__`` dict on success or an ``Error: …`` string.
    """
    from lib.attachments import is_attachment_ref, resolve_attachment
    if is_attachment_ref(path):
        resolved = resolve_attachment(path, messages=messages, user_id=user_id)
        chk = _rust_bridge.call('rt_check_attachment_error', {
            'tool': 'image', 'path': str(path), 'resolved_present': bool(resolved),
            'resolved_kind': str((resolved or {}).get('kind') or ''), 'has_path': True,
        })
        if not chk['ok']:
            return chk['text']
        from lib.file_reader import inspect_image_bytes
        return inspect_image_bytes(resolved['raw'], source_name=os.path.basename(path) or 'image',
                                   crop=crop, rotate=rotate, zoom=zoom, grid=grid)

    if _is_absolute_path(path):
        from lib.project_mod.abs_path_guard import AbsPathDenied, enforce_abs_read
        try:
            enforce_abs_read(path)
        except AbsPathDenied as e:
            logger.debug('[Tools] inspect_image absolute read denied for %s: %s', path, e)
            return f'Error: {e}'
        target = path
    else:
        try:
            target = _safe_path(base, path)
        except ValueError as e:
            logger.debug('[Tools] inspect_image safe_path rejected %s: %s', path, e)
            return str(e)
    from lib.file_reader import inspect_image_file
    return inspect_image_file(target, crop=crop, rotate=rotate, zoom=zoom, grid=grid)


# ═══════════════════════════════════════════════════════
#  inspect_video
# ═══════════════════════════════════════════════════════

def tool_inspect_video(base, path, *, start=None, end=None, messages=None,
                       user_id=None, model=''):
    """Key frames (as images), probe facts and transcript of one local video.

    Resolution mirrors :func:`tool_inspect_image`:
      1. **Chat video attachment** (``att_media_<id>``) — the owner-scoped
         durable original via :func:`lib.attachments.resolve_attachment`.
      2. **Filesystem path** — absolute / ``~`` paths (e.g. server-staged
         downloads) pass the remote-caller guard like read_files;
         project-relative paths resolve under ``base``.

    Delegates to :func:`lib.video_analysis.inspect_video_file` and returns its
    multi-image batch dict (text for a text-only model), or a typed tool error.
    """
    from lib import video_analysis
    from lib.tools.result_envelope import typed_tool_error

    def _error(code, message, next_action, retryable=False):
        return typed_tool_error(code, retryable=retryable, next_action=next_action,
                                message=message).to_model_text()

    vargs = _rust_bridge.call('rt_normalize_video_args', {'path': path, 'user_id': user_id}, sanitize=True)
    if not vargs['ok']:
        return _error(vargs['code'], vargs['message'], vargs['next_action'])
    path, owner_user_id = vargs['path'], vargs['owner_user_id']

    source_name = ''
    from lib.attachments import is_attachment_ref, resolve_attachment
    if is_attachment_ref(path):
        resolved = resolve_attachment(path, messages=messages, user_id=owner_user_id)
        chk = _rust_bridge.call('rt_check_attachment_error', {
            'tool': 'video', 'path': str(path), 'resolved_present': bool(resolved),
            'resolved_kind': str((resolved or {}).get('kind') or ''),
            'has_path': bool((resolved or {}).get('path')),
        })
        if not chk['ok']:
            return _error(chk['code'], chk['message'], chk['next_action'])
        target = str(resolved['path'])
        source_name = str(resolved.get('name') or '')
    elif _is_absolute_path(path):
        from lib.project_mod.abs_path_guard import AbsPathDenied, enforce_abs_read
        try:
            enforce_abs_read(path)
        except AbsPathDenied as error:
            return _error('video_path_denied', str(error),
                          'Inspect a video inside a registered workspace root.')
        target = os.path.abspath(os.path.expanduser(path))
    else:
        try:
            target = _safe_path(base, path)
        except ValueError as error:
            return _error('video_path_invalid', f'{error}: {path}',
                          'Pass an absolute path, or a project-relative path while a '
                          'project is attached.')
    try:
        return video_analysis.inspect_video_file(
            target, start=start, end=end, owner_user_id=owner_user_id,
            model=model or '', source_name=source_name)
    except video_analysis.VideoInspectError as error:
        return _error(error.code, error.message, error.next_action, error.retryable)


# ═══════════════════════════════════════════════════════
#  grep / find_files
# ═══════════════════════════════════════════════════════

def tool_grep(base, pattern, rel_path=None, include=None, context_lines=None,
              max_results=None, count_only=False, *, owner_user_id=None,
              from_line=None):
    """Search for a pattern across project files using ripgrep (preferred) or grep.

    Falls back through: rg → grep → pure-Python grep.

    Args:
        max_results: Cap on matching lines returned (like head -n). Default MAX_GREP_RESULTS.
        count_only: If True, return only the match count (like grep -c), not the lines.
        from_line: 1-based per-file line floor; only matches on lines ≥ N are
            reported or counted.  This is the paging cursor for truncated
            single-file results (pass the line after the last shown match).
    """
    try:
        target = _safe_path(base, rel_path or '.')
    except ValueError as e:
        logger.debug('[Tools] grep safe_path rejected %s: %s', rel_path, e, exc_info=True)
        return str(e)
    if not os.path.exists(target):
        # Every backend reports a missing operand as an empty result (rg/GNU
        # errors are silenced by --no-messages), which reads as "absent".
        return f'Path not found: {rel_path or "."}. Nothing was searched.'
    if include:
        try:
            glob_match.compile_glob(include)
        except glob_match.GlobPatternError as error:
            return _format_glob_rejection('include', include, error)
    gp = _rust_bridge.call('rt_normalize_grep_params', {
        'context_lines': context_lines, 'max_results': max_results,
        'default_cap': MAX_GREP_RESULTS, 'from_line': from_line,
    }, sanitize=True)
    ctx_n, cap, floor = gp['ctx_n'], gp['cap'], gp['floor']

    # ── Fast path: persistent tree index (zero directory traversal) ──
    io_timeout = _get_io_timeout(base)
    indexed = _grep_via_index(base, target, pattern, include, ctx_n, cap,
                              count_only, io_timeout, from_line=floor)
    if indexed is not None:
        return indexed

    circuit = grep_timeout_circuit.check(owner_user_id, target, include)
    if circuit is not None:
        if circuit.should_log:
            logger.info(
                '[Tools] grep slow-root circuit rejected scan: target=%s '
                'include=%s remaining_s=%.1f rejection=%d',
                target, include or '', circuit.remaining_seconds,
                circuit.rejection_count,
            )
        return _format_grep_circuit_open(
            base, target, include, circuit.remaining_seconds)
    tree_index.warm(base)  # no index yet — build it behind the live walk

    if _HAS_RG:
        result = _run_rg(
            base, target, pattern, include, ctx_n, cap, count_only,
            owner_user_id=owner_user_id, from_line=floor)
        if result is not None:
            return result
        # rg binary vanished or failed — fall through to grep
        logger.warning('[Tools] ripgrep failed, falling back to grep')

    result = _run_gnu_grep(
        base, target, pattern, include, ctx_n, cap, count_only,
        owner_user_id=owner_user_id, from_line=floor)
    if result is not None:
        return result

    logger.info('[Tools] GNU grep is missing or cannot express include %r; '
                'falling back to Python grep', include)
    return _python_grep(base, target, pattern, include, cap, count_only,
                        from_line=floor)


def _build_rg_cmd(base, target, pattern, include, ctx_n, cap=MAX_GREP_RESULTS, count_only=False):
    """Build ripgrep command with equivalent behavior to our grep usage (Rust engine)."""
    return _rust_bridge.call('read_build_rg_cmd', {
        'base': base or '', 'target': target, 'pattern': pattern, 'include': include,
        'ctx_n': int(ctx_n), 'count_only': bool(count_only), 'ignore_dirs': list(IGNORE_DIRS),
    })


def _build_grep_cmd(base, target, pattern, include, ctx_n, cap=MAX_GREP_RESULTS, count_only=False):
    """Build GNU grep command, or None when GNU ``--include`` cannot match *include* (Rust engine)."""
    return _rust_bridge.call('read_build_grep_cmd', {
        'base': base or '', 'target': target, 'pattern': pattern, 'include': include,
        'ctx_n': int(ctx_n), 'count_only': bool(count_only), 'ignore_dirs': list(IGNORE_DIRS),
        'argv_budget': _GREP_INDEX_ARGV_BUDGET, 'ignore_rule_files': list(tree_index.IGNORE_RULE_FILES),
    })


def _backend_rejected_request(result):
    return (result is not None and result.returncode == 2
            and bool(result.stderr.strip()) and not result.stdout.strip())


def _format_glob_rejection(field, glob, error):
    return _rust_bridge.call('read_format_glob_rejection', {
        'field': field, 'glob': glob, 'error': str(error),
    })


def _format_backend_rejection(result, backend):
    return _rust_bridge.call('read_format_backend_rejection', {
        'stderr': result.stderr.decode('utf-8', errors='replace'), 'backend': backend,
    })


def _parse_display_match(stripped):
    res = _rust_bridge.call('read_parse_display_match', {'stripped': stripped})
    return res[0], res[1]


def _group_grep_lines(rel_lines):
    return _rust_bridge.call('read_group_grep_lines', {'rel_lines': list(rel_lines)})


def _format_grep_output(base, raw_output, pattern, include, ctx_n,
                        cap=MAX_GREP_RESULTS, count_only=False, withheld=None,
                        from_line=None):
    """Format grep/rg output into user-facing result string (Rust engine)."""
    w_payload = None
    if withheld:
        w_payload = {
            'limit_hit': bool(withheld.get('limit_hit')),
            'total': int(withheld.get('total') or 0),
            'files': [list(r) for r in (withheld.get('files') or ())],
            'capped': bool(withheld.get('capped')),
        }
    return _rust_bridge.call('read_format_grep_output', {
        'base': base or '', 'raw_output': raw_output or '', 'pattern': pattern or '',
        'include': include, 'ctx_n': int(ctx_n), 'cap': int(cap), 'count_only': bool(count_only),
        'withheld': w_payload, 'from_line': from_line,
    })


def grep_result_was_truncated(result):
    """Whether grep omitted producer-side evidence before result budgeting (Rust engine)."""
    if not isinstance(result, str):
        return False
    return bool(_rust_bridge.call('read_grep_was_truncated', {'result': result}))


_RG_MATCH_LINE = re.compile(r'^(?:[^\0]*\0)?\d+:')


def _get_io_timeout(base, default=60):
    try:
        from lib.cross_dc import get_timeout_multiplier
        return int(default * get_timeout_multiplier(base))
    except Exception as e:
        logger.debug('[Tools] cross_dc timeout multiplier unavailable: %s', e)
        return default


def _load_gitignore_dirs(gitignore_path):
    return _rust_bridge.call('read_load_gitignore_dirs', {
        'gitignore_path': gitignore_path, 'ignore_dirs': list(IGNORE_DIRS),
    })


def _load_gitignore_patterns(base):
    rows = _rust_bridge.call('read_load_gitignore_patterns', {
        'base': base, 'ignore_rule_files': list(tree_index.IGNORE_RULE_FILES),
    })
    return [(p, bool(neg)) for p, neg in rows]


def _gitignore_match(rel_path, is_dir, patterns):
    if not patterns:
        return False
    return bool(_rust_bridge.call('read_gitignore_match', {
        'rel_path': rel_path, 'is_dir': bool(is_dir),
        'patterns': [[p, bool(neg)] for p, neg in patterns],
    }))


def _withheld_from_result(result):
    if result is None:
        return None
    w = _rust_bridge.call('rt_withheld_from_result', {
        'limit_reached': bool(result.limit_reached),
        'remainder_complete': bool(result.remainder_complete),
        'remainder_total': int(result.remainder_total),
        'remainder_files': [list(r) for r in result.remainder_files],
        'remainder_capped': bool(result.remainder_capped),
    })
    if w is not None:
        w['files'] = tuple(tuple(r) for r in w['files'])
    return w


def _merge_withheld(base_w, extra):
    if base_w is None:
        return extra
    if extra is None:
        return base_w
    def _ser(w):
        return {
            'limit_hit': bool(w.get('limit_hit', True)),
            'total': int(w.get('total') or 0),
            'files': [list(r) for r in (w.get('files') or ())],
            'capped': bool(w.get('capped')),
        }
    merged = _rust_bridge.call('read_merge_withheld', {'base_w': _ser(base_w), 'extra': _ser(extra)})
    if merged is None:
        return None
    merged['files'] = tuple(tuple(r) for r in merged['files'])
    return merged


def _run_grep_subprocess(cmd, base, io_timeout, max_matches=None, from_line=None):
    """Run a grep-family subprocess: ``(stdout, timed_out, SearchResult)``.

    On timeout, kills the process and returns whatever stdout has been
    buffered so far instead of discarding it. The trailing line is
    dropped because it may be a partial match cut by the kill.

    Returns ``(None, False, None)`` if the binary is missing.
    """
    binary = os.path.basename(cmd[0]) if cmd else ''
    is_rg = binary == 'rg'

    def _is_match_line(line):
        try:
            return bool(_RG_MATCH_LINE.match(line.decode('utf-8', errors='replace')))
        except Exception as exc:
            logger.debug('grep match-line classification failed: %s', exc)
            return False

    request = SearchRequest(
        cwd=base,
        rg_argv=tuple(cmd) if is_rg else (),
        gnu_argv=tuple(cmd) if not is_rg else (),
        preferred_backend='rg' if is_rg else 'gnu',
        max_results=max_matches,
        from_line=from_line,
        timeout=io_timeout,
        match_line=_is_match_line,
    )
    result = run_search(request)
    if result.unavailable:
        return None, False, None
    return result.stdout.decode('utf-8', errors='replace'), result.timed_out, result


def _format_grep_timeout(base, target, pattern, include, ctx_n, cap, count_only,
                         io_timeout, partial_stdout, reason):
    """Build the user-facing message for a timed-out grep run (Rust)."""
    rel_target = os.path.relpath(target, base) if target != base else '.'
    footer = ''
    try:
        from lib.project_mod.gitignore_suggest import format_footer, record_timeout_and_probe
        footer = format_footer(record_timeout_and_probe(base, reason=reason))
    except Exception as e:
        logger.debug('[Tools] gitignore-suggest probe failed: %s', e, exc_info=True)
    formatted = (_format_grep_output(base, partial_stdout, pattern, include, ctx_n, cap, count_only)
                 if partial_stdout and partial_stdout.strip() else None)
    return _rust_bridge.call('rt_format_grep_timeout', {
        'rel_target': rel_target, 'io_timeout': int(io_timeout),
        'formatted_partial': formatted, 'footer': footer,
    })


def _format_grep_circuit_open(base, target, include, remaining_seconds):
    """Explain a proven-slow scan rejection without implying search results (Rust engine)."""
    return _rust_bridge.call('read_format_circuit_open', {
        'base_abs': os.path.abspath(base), 'target_abs': os.path.abspath(target), 'include': include,
        'remaining_seconds': float(remaining_seconds),
    })


def _tree_index_freshness_notice(entry):
    """Compact visible evidence for an adaptively retained index snapshot (Rust)."""
    evidence = tree_index.freshness_evidence(entry)
    return _rust_bridge.call('rt_tree_index_freshness_notice', {'evidence': evidence}) if evidence else ''


def _with_tree_index_freshness(result, entry):
    notice = _tree_index_freshness_notice(entry)
    return f'{notice}\n\n{result}' if notice else result


# ── Index-backed grep (zero directory traversal) ─────────────────────
_GREP_INDEX_PROBE_FILES = 600
_GREP_INDEX_PROBE_FAST_S = float(os.environ.get('TOFU_GREP_INDEX_PROBE_FAST_S', '0.25') or 0.25)
_GREP_INDEX_CONTENT_BYTES = int(os.environ.get('TOFU_GREP_INDEX_CONTENT_BYTES',
                                               str(20 * 1024 * 1024)) or 20 * 1024 * 1024)
_GREP_INDEX_ARGV_BUDGET = max(64 * 1024, min(1024 * 1024,
                              int(os.environ.get('TOFU_GREP_INDEX_ARGV_BUDGET',
                                                 str(512 * 1024)) or 512 * 1024)))


def _index_chunk_env_override():
    """Explicit operator profile ``(jobs, chunk_cap)`` or None (auto-probe, Rust)."""
    res = _rust_bridge.call('rt_index_chunk_env_override', {
        'has_jobs': 'TOFU_GREP_INDEX_JOBS' in os.environ,
        'has_chunk': 'TOFU_GREP_INDEX_CHUNK' in os.environ,
        'jobs_raw': os.environ.get('TOFU_GREP_INDEX_JOBS', ''),
        'chunk_raw': os.environ.get('TOFU_GREP_INDEX_CHUNK', ''),
    })
    return (int(res[0]), int(res[1])) if res is not None else None


def _chunk_paths(paths, byte_budget, count_budget):
    """Split *paths* into argv-safe chunks (byte AND count bounded, Rust)."""
    return _rust_bridge.call('rt_chunk_paths', {
        'paths': list(paths), 'byte_budget': int(byte_budget), 'count_budget': int(count_budget),
    })


def _run_index_chunks(base, pattern, ctx_n, cap, count_only, cands, deadline,
                      total_bytes=0, from_line=None):
    """Run rg over the candidate list, preserving candidate order.

    Self-calibrating on TWO axes (explicit-arg rg parallelizes weakly inside
    one process, so process count is the real lever):
      * probe wall time (first 600 candidates) → metadata latency;
      * total candidate bytes from the index snapshot → content volume.
    Fast+small trees get few big argv-bound chunks (process overhead
    dominates); content-heavy searches get 8 processes × 1500-file chunks
    (parallel content reads); latency-bound mounts get 8 × 600 (maximum
    open-latency overlap).  ``TOFU_GREP_INDEX_JOBS`` / ``TOFU_GREP_INDEX_CHUNK``
    pin the profile explicitly and skip the probe.

    Returns ``(stdout_bytes, timed_out, unavailable, withheld)``.
    ``unavailable`` means the chunk search could not run — the rg binary
    vanished or rg rejected the request — so the caller retries through the
    live backend, which reports the cause.  *withheld* carries remainder evidence when the cap
    stopped the scan: per-chunk drain counts plus an exact count pass over
    the skipped tail.
    """

    cancel_event = threading.Event()

    def _is_match_line(line):
        try:
            return bool(_RG_MATCH_LINE.match(line.decode('utf-8', errors='replace')))
        except Exception as exc:
            logger.debug('[Tools] index grep match-line classification failed: %s', exc)
            return False

    def _mk_cmd(chunk):
        flags = ['-ci'] if count_only else ['-ni', '--null']
        # --no-messages: a candidate deleted between index snapshot and search
        # must not leak "No such file" errors into results (NB: GNU grep's
        # -s means no-messages, but rg's -s means --case-sensitive — do NOT
        # shorten this flag).
        # -H: candidates always come from a DIRECTORY target here (explicit
        # single-file operands short-circuit to the live path earlier), and a
        # directory walk always prefixes paths — even when the candidate set
        # ends up holding exactly one file.
        cmd = ['rg'] + flags + ['--color=never', '--no-heading', '--no-messages', '-H']
        if ctx_n > 0 and not count_only:
            cmd.extend(['-C', str(ctx_n)])
        cmd.extend(['--', pattern])
        cmd.extend(chunk)
        return cmd

    def _run_one(i, chunk):
        remaining = deadline - time.monotonic()
        if remaining <= 0.05 or cancel_event.is_set():
            return i, b'', True, False, 0.0, None
        t0 = time.perf_counter()
        req = SearchRequest(cwd=base, rg_argv=tuple(_mk_cmd(chunk)), preferred_backend='rg',
                            max_results=None if count_only else cap,
                            from_line=from_line,
                            timeout=remaining, match_line=_is_match_line,
                            cancel_event=cancel_event)
        res = run_search(req)
        dt = time.perf_counter() - t0
        if res.unavailable or _backend_rejected_request(res):
            return i, b'', False, True, dt, res
        return i, res.stdout, res.timed_out, False, dt, res

    def _finish_withheld(cap_stop, timed_out, withheld, chunks, last):
        """Attach exact counts for the skipped tail when the cap stopped the scan.

        A scan that provably covered every candidate (per-chunk drains all
        reached natural EOF with zero remainder, and no chunk was skipped)
        must not claim truncation: the capped page was the whole result.
        """
        if count_only or timed_out or not cap_stop:
            return withheld
        skipped = chunks[last + 1:]
        if not skipped:
            if withheld and withheld.get('complete') \
                    and not withheld.get('total'):
                return None
            return withheld
        merged = _merge_withheld(
            withheld, _count_skipped_chunks(base, pattern, skipped, deadline))
        if merged and not merged.get('total') and not merged.get('capped'):
            return None
        return merged

    # ── Probe: first chunk always runs alone, timed for the profile pick ──
    probe_size = _GREP_INDEX_PROBE_FILES
    override = _index_chunk_env_override()
    if override is not None or len(cands) <= probe_size:
        jobs, chunk_cap = override or (4, 1500)
        chunks = _chunk_paths(cands, _GREP_INDEX_ARGV_BUDGET, chunk_cap)
    else:
        i0, probe_out, probe_to, probe_un, probe_dt, probe_res = _run_one(
            0, cands[:probe_size])
        jobs, chunk_cap = _rust_bridge.call('rt_pick_index_profile', {
            'probe_dt': float(probe_dt), 'probe_fast_s': float(_GREP_INDEX_PROBE_FAST_S),
            'total_bytes': int(total_bytes), 'content_bytes': int(_GREP_INDEX_CONTENT_BYTES),
        })
        logger.debug('[Tools] index grep probe: %.0fms for %d files, %.1fMB candidates '
                     '→ profile jobs=%d chunk=%d',
                     probe_dt * 1000, probe_size, total_bytes / 1048576, jobs, chunk_cap)
        chunks = [cands[:probe_size]] + _chunk_paths(
            cands[probe_size:], _GREP_INDEX_ARGV_BUDGET, chunk_cap)
        # Pre-seed the probe result so the pool only schedules the rest.
        results = [None] * len(chunks)
        results[0] = probe_out
        if probe_un:
            return b'', False, True, None
        if probe_to:
            return probe_out, True, False, None
        if not count_only and probe_out:
            got0 = sum(1 for ln in probe_out.split(b'\n')
                       if ln and _RG_MATCH_LINE.match(ln.decode('utf-8', errors='replace')))
            if got0 >= cap:
                withheld = _merge_withheld(
                    _withheld_from_result(probe_res),
                    _count_skipped_chunks(base, pattern, chunks[1:], deadline))
                return probe_out, False, False, withheld
        pool_chunks = chunks[1:]
        results, timed_out, unavailable, cap_stop, withheld, last = _run_pool(
            _run_one, pool_chunks, jobs, results, offset=1,
            count_only=count_only, cap=cap, match_re=_RG_MATCH_LINE,
            cancel_event=cancel_event)
        withheld = _finish_withheld(cap_stop, timed_out, withheld, chunks, last)
        raw = b''.join(b for b in results if b)
        return raw, timed_out, unavailable, withheld

    results, timed_out, unavailable, cap_stop, withheld, last = _run_pool(
        _run_one, chunks, jobs, [None] * len(chunks), offset=0,
        count_only=count_only, cap=cap, match_re=_RG_MATCH_LINE,
        cancel_event=cancel_event)
    withheld = _finish_withheld(cap_stop, timed_out, withheld, chunks, last)
    raw = b''.join(b for b in results if b)
    return raw, timed_out, unavailable, withheld


# Bound on the exact count pass over skipped chunks: beyond this many
# withheld matches the map stops growing and is honestly marked capped.
_COUNT_PASS_TOTAL_CEILING = 5000


def _submit_index_chunk(pool, function, *args):
    """Keep unstarted thread failure in the ordinary incomplete-chunk lane."""
    try:
        return pool.submit(function, *args)
    except Exception as error:
        future = Future()
        future.set_exception(error)
        return future


def _index_chunk_window(pool, function, chunks, jobs):
    """Bound internal prefetch before demand submission, retaining input order."""
    source = iter(enumerate(chunks))
    pending = deque()
    for _ in range(min(max(1, jobs), len(chunks))):
        index, chunk = next(source)
        pending.append(_submit_index_chunk(pool, function, index, chunk))
    while pending:
        yield pending.popleft()
        item = next(source, None)
        if item is not None:
            pending.append(_submit_index_chunk(pool, function, *item))


def _count_skipped_chunks(base, pattern, chunks, deadline):
    """Exact per-file match counts for candidate chunks the capped scan skipped.

    Runs ``rg -c`` over explicit candidate lists (zero traversal, tiny
    output), bounded by the search's own deadline; on exhaustion the map is
    marked capped rather than silently partial.  Counts are for the full
    pattern: a ``from_line`` floor applies to the scan, not to this map.
    """
    if not chunks:
        return None
    total = 0
    capped = False
    withheld = None
    cancel_event = threading.Event()

    def _run_count(_index, chunk):
        remaining = deadline - time.monotonic()
        if remaining <= 0.05 or cancel_event.is_set():
            return b'', True
        cmd = ['rg', '-ci', '--color=never', '--no-heading', '--no-messages',
               '-H', '--', pattern, *chunk]
        req = SearchRequest(cwd=base, rg_argv=tuple(cmd),
                            preferred_backend='rg', timeout=remaining,
                            cancel_event=cancel_event)
        res = run_search(req)
        if res.unavailable:
            return b'', False
        return res.stdout, res.timed_out

    pool = InstrumentedThreadPoolExecutor(max_workers=2,
        metric_pool='project-count', thread_name_prefix='project-count')
    try:
        futs = _index_chunk_window(pool, _run_count, chunks, 2)
        for fut in futs:
            try:
                out, to = fut.result()
            except Exception as e:
                logger.debug('[Tools] grep count pass chunk failed: %s', e)
                capped = True
                continue
            parsed = _rust_bridge.call('rt_parse_count_lines', {
                'stdout': out.decode('utf-8', errors='replace'),
            })
            chunk_files, chunk_total = parsed['files'], int(parsed['total'])
            if chunk_files:
                total += chunk_total
                withheld = _merge_withheld(withheld, {
                    'limit_hit': True, 'total': chunk_total,
                    'files': chunk_files, 'capped': False,
                })
            if to or total >= _COUNT_PASS_TOTAL_CEILING:
                capped = True
                break
    finally:
        cancel_event.set()
        pool.shutdown(wait=True, cancel_futures=True)
    if withheld is None and not capped:
        return None
    if withheld is None:
        return {'limit_hit': True, 'total': 0, 'files': (), 'capped': True}
    withheld['capped'] = bool(withheld.get('capped') or capped)
    withheld['files'] = tuple(tuple(r) for r in withheld.get('files', ()))
    return withheld


def _run_pool(_run_one, chunks, jobs, results, offset, count_only, cap, match_re,
              cancel_event=None):
    """Schedule ``_run_one(i+offset, chunk)`` over *chunks* with early exits.

    Writes into *results* (probe pre-seed honoured via *offset*); returns
    ``(results, timed_out, unavailable, cap_stop, withheld, last)``.  Stops
    consuming when a chunk times out (partial honesty) or the global match
    cap is already satisfied (``cap_stop``).  *last* is the absolute index
    of the last consumed chunk so the caller can count the skipped tail;
    *withheld* aggregates per-chunk engine remainder evidence.
    """
    timed_out = False
    unavailable = False
    cap_stop = False
    last = offset - 1
    complete = True
    withheld = None
    pool = InstrumentedThreadPoolExecutor(max_workers=max(1, jobs),
        metric_pool='project-read', thread_name_prefix='project-read')
    try:
        futs = _index_chunk_window(pool,
            lambda i, chunk: _run_one(offset + i, chunk), chunks, jobs)
        got = 0
        for i, fut in enumerate(futs):
            try:
                _i, data, to, un, _dt, res = fut.result()
            except Exception as e:
                logger.debug('[Tools] index grep chunk %d failed: %s', offset + i, e)
                data, to, un, res = b'', False, True, None
            if un:
                unavailable = True
            results[offset + i] = data
            last = offset + i
            if res is None:
                complete = False  # failed chunk: coverage unknown
            elif res.limit_reached:
                complete = complete and res.remainder_complete \
                    and not res.remainder_total
                withheld = _merge_withheld(withheld, {
                    'limit_hit': True,
                    'total': res.remainder_total,
                    'files': [list(r) for r in res.remainder_files],
                    'capped': res.remainder_capped,
                })
            if to:
                timed_out = True
                break  # later chunks unreliable — report partial
            if not count_only and data:
                got += sum(1 for ln in data.split(b'\n')
                           if ln and match_re.match(ln.decode('utf-8', errors='replace')))
                if got >= cap:
                    cap_stop = True
                    break  # already have a full page of matches — skip the tail
    finally:
        # Cancel only this internal search's prefetched tail, then join owned
        # carriers so process cleanup cannot outlive the returned result.
        if cancel_event is not None:
            cancel_event.set()
        pool.shutdown(wait=True, cancel_futures=True)
    if withheld is not None:
        withheld['files'] = tuple(tuple(r) for r in withheld.get('files', ()))
        withheld['complete'] = complete
    return results, timed_out, unavailable, cap_stop, withheld, last


def _grep_via_index(base, target, pattern, include, ctx_n, cap, count_only,
                    io_timeout, from_line=None):
    """Index-backed grep.  Returns a formatted result string, or None when the
    index cannot serve this query (caller falls back to the live rg walk).

    The persistent tree index yields the exact candidate file list (ignore
    rules + include glob applied in memory); rg then runs on EXPLICIT paths,
    performing zero directory traversal — the operation that blows the 60s
    timeout on FUSE/cross-DC trees.
    """
    try:
        if os.path.isfile(target):
            return None  # explicit single-file operand: rg searches even
                         # ignored/hidden files — keep the live semantics
        base_abs = os.path.abspath(base)
        target_abs = os.path.abspath(target)
        if target_abs != base_abs and not target_abs.startswith(base_abs + os.sep):
            return None  # absolute target outside this root — not indexed
        entry = tree_index.acquire(base_abs)
        if entry is None:
            return None
        rel_target = os.path.relpath(target_abs, base_abs)
        rel_prefix = '' if rel_target == '.' else rel_target
        if not tree_index.covers(entry, rel_prefix):
            return None  # pruned or newer subtree: the live walk searches it
        cands, total_bytes = tree_index.grep_candidates(
            entry, rel_prefix, include)
        if not cands:
            formatted = _format_grep_output(
                base, '', pattern, include, ctx_n, cap, count_only,
                from_line=from_line)
            return _with_tree_index_freshness(formatted, entry)
        from lib.project_mod.content_shadow import candidate_view
        deadline = time.monotonic() + io_timeout
        with candidate_view(base_abs, cands, entry=entry) as view:
            raw, timed_out, unavailable, withheld = _run_index_chunks(
                base, pattern, ctx_n, cap, count_only, view.paths,
                deadline, total_bytes, from_line=from_line)
            if view.replacements and not view.current():
                # Never report a cached match after a concurrent source edit.
                # The original deadline and normal partial-result rules apply.
                raw, timed_out, unavailable, withheld = _run_index_chunks(
                    base, pattern, ctx_n, cap, count_only, cands,
                    deadline, total_bytes, from_line=from_line)
            else:
                raw = view.rewrite(raw)
                withheld = view.rewrite_withheld(withheld)
        if unavailable:
            return None  # Incomplete index search: retry through the live backend.
        text = raw.decode('utf-8', errors='replace')
        if timed_out:
            formatted = _format_grep_timeout(
                base, target, pattern, include, ctx_n, cap,
                count_only, io_timeout, text, 'rg_index_timeout')
            return _with_tree_index_freshness(formatted, entry)
        formatted = _format_grep_output(
            base, text, pattern, include, ctx_n, cap, count_only,
            withheld=withheld, from_line=from_line)
        return _with_tree_index_freshness(formatted, entry)
    except Exception as e:
        logger.warning('[Tools] index grep failed for %s: %s — falling back to live walk',
                       pattern[:40], e, exc_info=True)
        return None


def _run_rg(base, target, pattern, include, ctx_n, cap=MAX_GREP_RESULTS,
            count_only=False, owner_user_id=None, from_line=None):
    """Run ripgrep. Returns formatted string on success, None on binary-not-found."""
    cmd = _build_rg_cmd(base, target, pattern, include, ctx_n, cap, count_only)
    io_timeout = _get_io_timeout(base)
    try:
        stdout, timed_out, result = _run_grep_subprocess(
            cmd, base, io_timeout, None if count_only else cap, from_line)
        if stdout is None:
            logger.warning('[Tools] rg binary not found despite detection at startup')
            return None
        if timed_out:
            grep_timeout_circuit.record_timeout(
                owner_user_id, target, include)
            logger.warning('[Tools] rg timed out after %ds: pattern=%s target=%s partial_bytes=%d',
                           io_timeout, pattern[:60], target, len(stdout))
            return _format_grep_timeout(base, target, pattern, include, ctx_n, cap,
                                        count_only, io_timeout, stdout, 'rg_timeout')
        if _backend_rejected_request(result):
            return _format_backend_rejection(result, 'rg')
        grep_timeout_circuit.record_success(owner_user_id, target, include)
        return _format_grep_output(
            base, stdout, pattern, include, ctx_n, cap, count_only,
            withheld=_withheld_from_result(result), from_line=from_line)
    except Exception as e:
        logger.warning('[Tools] rg failed: pattern=%s target=%s: %s', pattern[:40], target, e, exc_info=True)
        return None


def _run_gnu_grep(base, target, pattern, include, ctx_n, cap=MAX_GREP_RESULTS,
                  count_only=False, owner_user_id=None, from_line=None):
    """Run GNU grep. Returns formatted string on success, None when the binary
    is missing or its ``--include`` cannot express *include* exactly."""
    cmd = _build_grep_cmd(base, target, pattern, include, ctx_n, cap, count_only)
    if cmd is None:
        return None
    io_timeout = _get_io_timeout(base)
    try:
        stdout, timed_out, result = _run_grep_subprocess(
            cmd, base, io_timeout, None if count_only else cap, from_line)
        if stdout is None:
            logger.debug('[Tools] GNU grep binary not found, will try fallback')
            return None
        if timed_out:
            grep_timeout_circuit.record_timeout(
                owner_user_id, target, include)
            logger.warning('[Tools] grep timed out after %ds: pattern=%s target=%s partial_bytes=%d',
                           io_timeout, pattern[:60], target, len(stdout))
            return _format_grep_timeout(base, target, pattern, include, ctx_n, cap,
                                        count_only, io_timeout, stdout, 'grep_timeout')
        if _backend_rejected_request(result):
            return _format_backend_rejection(result, 'grep')
        grep_timeout_circuit.record_success(owner_user_id, target, include)
        return _format_grep_output(
            base, stdout, pattern, include, ctx_n, cap, count_only,
            withheld=_withheld_from_result(result), from_line=from_line)
    except Exception as e:
        logger.warning('[Tools] grep failed for pattern=%s target=%s: %s', pattern[:40], target, e, exc_info=True)
        return f'Grep error: {e}'


def _glob_path(path, base):
    """The '/'-separated project-relative path a slash-bearing glob matches."""
    return os.path.relpath(path, base).replace(os.sep, '/')


def _python_grep(base, target, pattern, include=None, cap=MAX_GREP_RESULTS,
                 count_only=False, from_line=None):
    """Bounded regex fallback search when rg and GNU grep cannot serve the query (Rust engine)."""
    return _rust_bridge.call('read_fallback_grep', {
        'base': base, 'target': target, 'pattern': pattern, 'include': include, 'cap': int(cap),
        'count_only': bool(count_only), 'from_line': from_line,
        'timeout_s': float(_get_io_timeout(base, default=40)), 'ignore_dirs': list(IGNORE_DIRS),
        'ignore_files': list(IGNORE_FILES), 'binary_exts': list(BINARY_EXTENSIONS),
        'ignore_rule_files': list(tree_index.IGNORE_RULE_FILES),
    })


def _find_via_index(base, target, pattern, cap, *, case_sensitive=False):
    """Index-backed find_files. Returns ``(relative_path, size)`` rows, or None when
    the index cannot serve this query (caller falls back to fd / os.walk).

    Pure in-memory glob over the persistent tree index — no readdir, no stat,
    no subprocess.  Sizes come from the index snapshot (display-grade
    freshness; the alternative is one FUSE stat per returned file).
    """
    try:
        base_abs = os.path.abspath(base)
        target_abs = os.path.abspath(target)
        if target_abs != base_abs and not target_abs.startswith(base_abs + os.sep):
            return None  # absolute target outside this root — not indexed
        entry = tree_index.acquire(base_abs)
        if entry is None:
            return None
        rel_target = os.path.relpath(target_abs, base_abs)
        rel_prefix = '' if rel_target == '.' else rel_target
        if not tree_index.covers(entry, rel_prefix):
            return None  # pruned or newer subtree: the live walk searches it
        rows = tree_index.find_matching(
            entry, rel_prefix, pattern, cap,
            case_sensitive=case_sensitive)
        notice = _tree_index_freshness_notice(entry)
        if notice:
            rows.append((None, notice))
        return rows
    except Exception as e:
        logger.warning('[Tools] index find failed for %s: %s — falling back to live walk',
                       pattern[:40], e, exc_info=True)
        return None


def _fd_find(target, base, pattern, cap, *, case_sensitive=False,
             respect_project_ignores=True):
    """Find files using fd-find; argv building & result parsing in Rust."""
    io_timeout = _get_io_timeout(target, default=30)
    cmd = _rust_bridge.call('rt_build_fd_cmd', {
        'fd_bin': _FD_BIN, 'target': target, 'base': base or '', 'pattern': pattern, 'cap': int(cap),
        'case_sensitive': bool(case_sensitive),
        'respect_project_ignores': bool(respect_project_ignores), 'ignore_dirs': list(IGNORE_DIRS),
    })
    try:
        result = subprocess.run(
            cmd, capture_output=True, text=True, timeout=io_timeout,
        )
        if result.returncode not in (0, 1):  # 1 = no matches (normal)
            logger.debug('[Tools] fd returned code %d: %s', result.returncode, result.stderr[:200])
            return None
        rows = _rust_bridge.call('rt_parse_fd_output', {
            'stdout': result.stdout or '', 'target': target, 'base': base, 'cap': int(cap),
        })
        return [(r[0], int(r[1])) for r in rows]
    except subprocess.TimeoutExpired:
        logger.warning('[Tools] fd timed out after %ds for pattern=%s in %s',
                       io_timeout, pattern, os.path.relpath(target, base))
        return [(
            None,
            f'[search timed out after {io_timeout}s - '
            'try a more specific path]',
        )]
    except Exception as e:
        logger.warning('[Tools] fd failed: %s', e)
        return None


def _python_find(target, base, pattern, cap, *, case_sensitive=False,
                 respect_project_ignores=True, shell_glob=False):
    """Find files using a bounded DFS + glob fallback (Rust engine)."""
    rows = _rust_bridge.call('read_fallback_find', {
        'target': target, 'base': base, 'pattern': pattern, 'cap': int(cap),
        'case_sensitive': bool(case_sensitive),
        'respect_project_ignores': bool(respect_project_ignores), 'shell_glob': bool(shell_glob),
        'timeout_s': float(_get_io_timeout(base, default=30)), 'ignore_dirs': list(IGNORE_DIRS),
        'ignore_rule_files': list(tree_index.IGNORE_RULE_FILES),
    })
    return [(r[0], r[1]) for r in rows]



def tool_grep_batch(base, searches, *, owner_user_id=None):
    """Batch grep: run multiple searches in one call (Rust spec validation)."""
    plan = _rust_bridge.call('rt_validate_batch_searches', {'searches': searches}, sanitize=True)
    if not plan['ok']:
        return plan['error']
    parts = []
    for item in plan['items']:
        if not item['valid']:
            parts.append(item['error'])
            continue
        spec = searches[item['index']]
        parts.append(tool_grep(
            base, spec['pattern'], rel_path=spec.get('path'), include=spec.get('include'),
            context_lines=spec.get('context_lines'), max_results=spec.get('max_results'),
            count_only=bool(spec.get('count_only', False)),
            owner_user_id=owner_user_id, from_line=spec.get('from_line'),
        ))
    return '\n\n'.join(parts)


def tool_find_files_batch(base, searches):
    """Batch find: run multiple find operations in one call (Rust spec validation)."""
    plan = _rust_bridge.call('rt_validate_batch_searches', {'searches': searches}, sanitize=True)
    if not plan['ok']:
        return plan['error']
    parts = [None] * len(searches)
    pending = {}
    for item in plan['items']:
        i = item['index']
        if not item['valid']:
            parts[i] = item['error']
        else:
            pending[i] = searches[i]
    if len(pending) == 1:
        i, spec = next(iter(pending.items()))
        parts[i] = tool_find_files(
            base, spec['pattern'], rel_path=spec.get('path'),
            max_results=spec.get('max_results'))
    elif pending:
        with InstrumentedThreadPoolExecutor(
                max_workers=len(pending), metric_pool='project-find-batch',
                thread_name_prefix='project-find') as pool:
            futures = {
                i: pool.submit(
                    tool_find_files, base, spec['pattern'],
                    spec.get('path'), spec.get('max_results'))
                for i, spec in pending.items()
            }
            wait(futures.values())
        for i, future in futures.items():
            parts[i] = future.result()
    return '\n\n'.join(parts)


def tool_find_files(base, pattern, rel_path=None, max_results=None, *,
                    case_sensitive=False, shell_output=False,
                    respect_project_ignores=True):
    """Find files by name glob pattern.

    Serves the tree index first, then fd-find (3-4x faster than a walk on
    large dirs), then a Python walk; all select through one ``glob_match``
    glob. A ``shell_output`` request carries a GNU ``find -name`` pattern
    instead, so it bypasses both the project glob and the index.

    Args:
        base: Project root directory.
        pattern: Glob pattern (e.g. '*.py', 'test_*.js').
        rel_path: Subdirectory to search in (relative to base).
        max_results: Cap on number of files returned. Default 100.
    """
    try:
        target = _safe_path(base, rel_path or '.')
    except ValueError as e:
        logger.debug('[Tools] find_files safe_path rejected %s: %s', rel_path, e, exc_info=True)
        return str(e)
    if not os.path.isdir(target):
        if shell_output:
            return f"find: '{rel_path or '.'}': No such directory"
        return f'Not a directory: {rel_path or "."}'
    cap = max(1, min(int(max_results), 500)) if max_results else 100
    query_cap = cap + 1
    match_pattern = pattern
    name_glob = None  # shell_output keeps GNU find -name semantics instead
    if not shell_output:
        match_pattern = _rust_bridge.call('rt_canonicalize_find_pattern', {'pattern': pattern})
        try:
            name_glob = glob_match.compile_glob(
                match_pattern, case_sensitive=case_sensitive)
        except glob_match.GlobPatternError as error:
            return _format_glob_rejection('pattern', pattern, error)

    # ── Fast path: persistent tree index (pure in-memory glob, µs–ms) ──
    matches = None
    if respect_project_ignores and name_glob is not None:
        matches = _find_via_index(
            base, target, match_pattern, query_cap,
            case_sensitive=case_sensitive)

    if matches is None:
        if respect_project_ignores:
            tree_index.warm(base)
        if _FD_BIN and (name_glob is None or name_glob.name_only):
            t0 = time.perf_counter()
            matches = _fd_find(
                target, base, match_pattern, query_cap,
                case_sensitive=case_sensitive,
                respect_project_ignores=respect_project_ignores)
            if matches is not None:
                logger.debug('[Tools] fd found %d files in %.1fms', len(matches), (time.perf_counter() - t0) * 1000)

    if matches is None:
        t0 = time.perf_counter()
        matches = _python_find(
            target, base, match_pattern, query_cap,
            case_sensitive=case_sensitive,
            respect_project_ignores=respect_project_ignores,
            shell_glob=shell_output)
        logger.debug('[Tools] os.walk found %d files in %.1fms', len(matches), (time.perf_counter() - t0) * 1000)

    return _rust_bridge.call('rt_render_find_results', {
        'pattern': pattern, 'rel_path': rel_path, 'matches': [list(row) for row in (matches or ())],
        'cap': cap, 'shell_output': bool(shell_output),
    })
