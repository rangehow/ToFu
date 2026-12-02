"""Shared, streaming search execution for ``search_files`` and run-command grep.

The public project search tool supplies an rg and a GNU-grep argv and lets this
module pick the fastest available backend.  The run-command redirect supplies
the user's GNU argv verbatim and deliberately selects GNU grep: arbitrary GNU
options must keep their native stdout, stderr, and exit-code behaviour.

The runner relays complete lines while the backend is alive.  It can enforce a
global match limit (unlike ``rg -m``, which is per file), and on timeout it
kills the backend tree without discarding already-forwarded complete lines.
"""

from __future__ import annotations

# This module is also executed by absolute path from a rewritten shell command.
# Make the repository importable before importing ``lib`` in that mode.
_SCRIPT_MODE = __package__ in (None, '')
if _SCRIPT_MODE:  # pragma: no cover - exercised via helper subprocess
    import sys as _sys
    from pathlib import Path as _Path
    _sys.path.insert(0, str(_Path(__file__).resolve().parents[2]))

import argparse
import os
import selectors
import shutil
import signal
import subprocess
import sys
import time
from dataclasses import dataclass, field
from typing import Callable, Optional, Sequence

if _SCRIPT_MODE:  # keep helper startup independent from the application boot
    from process_group import descendant_pids as _descendant_pids

    class _QuietLogger:
        def debug(self, *_args, **_kwargs):
            pass

    logger = _QuietLogger()
    IGNORE_DIRS = frozenset()
else:
    from lib.log import get_logger
    from lib.project_mod.config import IGNORE_DIRS
    from lib.project_mod.process_group import descendant_pids as _descendant_pids
    logger = get_logger(__name__)


@dataclass(frozen=True)
class SearchRequest:
    """Structured request understood by the common search process runner.

    ``rg_argv`` and ``gnu_argv`` are complete argv values (binary included).
    The remaining fields describe the search contract and are intentionally
    backend-neutral; callers and tests can inspect them without reverse-parsing
    an argv.  Raw run-command grep uses ``gnu_argv`` plus ``raw_gnu=True``.
    """

    cwd: str
    patterns: tuple[str, ...] = ()
    pattern_mode: str = 'bre'       # bre | ere | fixed | pcre
    file_operands: tuple[str, ...] = ()
    recursive: bool = False
    includes: tuple[str, ...] = ()
    excludes: tuple[str, ...] = ()
    exclude_dirs: tuple[str, ...] = ()
    before_context: int = 0
    after_context: int = 0
    count_only: bool = False
    list_mode: str = ''             # '' | with | without
    quiet: bool = False
    binary_mode: str = 'binary'
    max_results: Optional[int] = None
    # 1-based per-file line floor: matches/context below it are excluded
    # before counting toward ``max_results``.  This is the grep analogue of
    # the read_files line range — a stable, self-describing paging cursor.
    from_line: Optional[int] = None
    timeout: Optional[float] = None
    rg_argv: tuple[str, ...] = ()
    gnu_argv: tuple[str, ...] = ()
    preferred_backend: str = 'auto'  # auto | rg | gnu
    raw_gnu: bool = False
    cancel_event: object = field(default=None, compare=False, repr=False)
    match_line: Optional[Callable[[bytes], bool]] = field(
        default=None, compare=False, repr=False)


@dataclass
class SearchResult:
    stdout: bytes = b''
    stderr: bytes = b''
    returncode: int = 2
    backend: str = ''
    timed_out: bool = False
    limit_reached: bool = False
    consumer_closed: bool = False
    unavailable: bool = False
    cancelled: bool = False
    # Withheld-evidence map, counted after ``limit_reached`` stopped
    # forwarding: matches beyond the cap are drained (not forwarded) and
    # counted per file so the caller can show exactly what it withheld.
    # ``remainder_files`` rows are ``(path, count, min_line, max_line)``
    # sorted by count desc; an empty path means the backend printed the
    # single-file-operand shape (no filename prefix).  ``remainder_capped``
    # marks the counting ceilings, i.e. the true remainder is larger.
    remainder_total: int = 0
    remainder_files: tuple[tuple[str, int, int, int], ...] = ()
    remainder_capped: bool = False
    # True when the post-cap drain observed the backend's natural stdout
    # EOF: the remainder is then provably complete (zero means the capped
    # page was in fact the whole result, so callers must not mark it
    # truncated).  False when counting ended on a kill/deadline/ceiling.
    remainder_complete: bool = False


# Remainder counting bounds.  Once the match cap stops forwarding, the
# backend is kept alive for a short drain window so the withheld map covers
# the common "rg would have finished in another 200ms" case; the ceilings
# terminate match-dense scans early and the window bounds sparse ones.
_REMAINDER_MATCH_CEILING = max(1, int(os.environ.get(
    'TOFU_GREP_REMAINDER_CEILING', '1000') or 1000))
_REMAINDER_FILE_CEILING = 512
_REMAINDER_DRAIN_S = max(0.05, float(os.environ.get(
    'TOFU_GREP_REMAINDER_DRAIN_S', '1.5') or 1.5))

# Output record shapes (see read_tools._RG_MATCH_LINE). Path-printing
# searches run with ``--null``, so a path always ends at a NUL byte:
# "path\0lineno:content" (match) / "path\0lineno-content" (context). A
# single-file operand prints the bare "lineno:content" / "lineno-content"
# shape, and group separators are literal "--". The line number therefore
# starts at a known offset: a ':' or '-' run inside a path or the content
# (log timestamps such as 15:09:55, dated names such as app.log.2026-10-24)
# can never be mistaken for it.
def _parse_record_line(line: bytes) -> tuple[Optional[str], Optional[int]]:
    """Split one match or context record into ``(path, lineno)`` (Rust engine)."""
    from lib.project_mod import _rust_bridge
    res = _rust_bridge.call('grep_engine_parse_record_line', {
        'line': line.decode('utf-8', errors='replace'),
    })
    return res[0], res[1]


def _which_argv(argv: Sequence[str]) -> Optional[list[str]]:
    if not argv:
        return None
    command = list(argv)
    override = os.environ.get('TOFU_GREP_EXECUTABLE', '').strip()
    if override and os.path.basename(command[0]) in ('grep', 'egrep', 'fgrep'):
        command[0] = override
    binary = command[0]
    if os.path.sep not in binary:
        resolved = shutil.which(binary)
        if not resolved:
            return None
        # Keep argv[0] exactly as invoked. GNU grep includes it in diagnostic
        # prefixes (``grep:`` versus ``/usr/bin/grep:``), so replacing it with
        # the resolved PATH would be a visible compatibility regression.
    elif not os.path.isfile(binary):
        return None
    return command


def select_backend(request: SearchRequest) -> tuple[str, Optional[list[str]]]:
    """Return ``(backend, argv)`` using rg only when the caller supplied it.

    A raw GNU invocation never gets heuristically translated: falling back to
    native grep is what provides complete GNU option compatibility.
    """
    preference = request.preferred_backend
    if not request.raw_gnu and preference in ('auto', 'rg'):
        rg = _which_argv(request.rg_argv)
        if rg is not None:
            return 'rg', rg
        if preference == 'rg' and not request.gnu_argv:
            return 'rg', None
    if preference in ('auto', 'gnu') or request.raw_gnu:
        grep = _which_argv(request.gnu_argv)
        if grep is not None:
            return 'gnu', grep
    return '', None


def _terminate_tree(proc: subprocess.Popen) -> None:
    if proc.poll() is not None:
        return
    descendants = _descendant_pids(proc.pid)
    for pid in reversed(descendants):
        try:
            os.kill(pid, signal.SIGTERM)
        except OSError as exc:
            logger.debug('grep descendant SIGTERM failed pid=%s: %s', pid, exc)
            pass
    try:
        proc.terminate()
    except OSError as exc:
        logger.debug('grep process terminate failed pid=%s: %s', proc.pid, exc)
        pass
    try:
        proc.wait(timeout=0.35)
    except subprocess.TimeoutExpired:
        pass
    for pid in reversed(descendants):
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError as exc:
            logger.debug('grep descendant SIGKILL failed pid=%s: %s', pid, exc)
            pass
    try:
        proc.kill()
    except OSError as exc:
        logger.debug('grep process kill failed pid=%s: %s', proc.pid, exc)
        pass


def _write_all(sink: Callable[[bytes], object], data: bytes) -> bool:
    if not data:
        return True
    try:
        result = sink(data)
        return result is not False
    except (BrokenPipeError, ConnectionResetError) as exc:
        logger.debug('grep output consumer closed: %s', exc)
        return False


def run_search(
    request: SearchRequest,
    *,
    stdout_sink: Optional[Callable[[bytes], object]] = None,
    stderr_sink: Optional[Callable[[bytes], object]] = None,
) -> SearchResult:
    """Run and stream a search request, forwarding complete lines promptly."""
    backend, command = select_backend(request)
    if command is None:
        return SearchResult(backend=backend, unavailable=True, returncode=127)

    captured_out: list[bytes] = []
    captured_err: list[bytes] = []
    out_sink = stdout_sink or captured_out.append
    err_sink = stderr_sink or captured_err.append
    try:
        proc = subprocess.Popen(
            command,
            cwd=request.cwd,
            stdin=None,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            # Stay in the outer run_command process group. Whole-command Stop
            # must kill the shell, this helper, and grep together.
            start_new_session=False,
        )
    except (FileNotFoundError, PermissionError, OSError) as exc:
        logger.debug('[grep_engine] backend start failed: %s', exc)
        return SearchResult(backend=backend, unavailable=True, returncode=127)

    sel = None
    try:
        sel = selectors.DefaultSelector()
        streams = {
            proc.stdout.fileno(): ('stdout', proc.stdout, out_sink),
            proc.stderr.fileno(): ('stderr', proc.stderr, err_sink),
        }
        buffers = {'stdout': bytearray(), 'stderr': bytearray()}
        for _name, pipe, _sink in streams.values():
            os.set_blocking(pipe.fileno(), False)
            sel.register(pipe, selectors.EVENT_READ)

        started = time.monotonic()
        match_count = 0
        timed_out = False
        limit_reached = False
        consumer_closed = False
        cancelled = False
        # Post-cap drain-and-count state: once ``limit_reached`` stops forwarding,
        # match lines are only counted (per file, with line ranges) until the
        # ceilings or the drain deadline terminate the backend.
        counting = False
        count_stop = False
        count_deadline = 0.0
        count_finished = False
        remainder_total = 0
        remainder_capped = False
        remainder_files: dict[str, list[int]] = {}
        from_line = (request.from_line
                     if request.from_line is not None and request.from_line > 1
                     else None)

        def forward_lines(name: str, sink: Callable[[bytes], object], *, eof=False) -> bool:
            nonlocal match_count, limit_reached, counting, count_stop
            nonlocal count_deadline, remainder_total, remainder_capped
            buf = buffers[name]

            def process(line: bytes) -> bool:
                nonlocal match_count, limit_reached, counting, count_stop
                nonlocal count_deadline, remainder_total, remainder_capped
                if name != 'stdout':
                    return _write_all(sink, line)
                is_match = (request.match_line(line)
                            if request.match_line else True)
                if is_match and (counting or from_line is not None):
                    path, lineno = _parse_record_line(line)
                    if from_line is not None and lineno is not None \
                            and lineno < from_line:
                        return True  # excluded by the caller's line floor
                    if counting:
                        remainder_total += 1
                        if path is not None:
                            stats = remainder_files.get(path)
                            if stats is None:
                                if len(remainder_files) >= _REMAINDER_FILE_CEILING:
                                    remainder_capped = True
                                    count_stop = True
                                    return True
                                remainder_files[path] = [
                                    1, lineno or 0, lineno or 0]
                            else:
                                stats[0] += 1
                                if lineno:
                                    stats[1] = min(stats[1], lineno) \
                                        if stats[1] else lineno
                                    stats[2] = max(stats[2], lineno)
                        if remainder_total >= _REMAINDER_MATCH_CEILING:
                            remainder_capped = True
                            count_stop = True
                        return True
                elif not is_match and (counting or from_line is not None):
                    # Context/separator lines: never counted.  When paging,
                    # drop the ones below the floor and the group separators
                    # (they carry no information for a paged reader).
                    if line.rstrip(b'\r\n') == b'--':
                        return True
                    _ctx_path, ctx_lineno = _parse_record_line(line)
                    if from_line is not None and ctx_lineno is not None \
                            and ctx_lineno < from_line:
                        return True
                    if counting:
                        return True
                if not _write_all(sink, line):
                    return False
                if is_match and request.max_results is not None:
                    match_count += 1
                    if match_count >= request.max_results:
                        limit_reached = True
                        counting = True
                        count_deadline = time.monotonic() + _REMAINDER_DRAIN_S
                return True

            while True:
                pos = buf.find(b'\n')
                if pos < 0:
                    break
                line = bytes(buf[:pos + 1])
                del buf[:pos + 1]
                if not process(line):
                    return False
            if eof and buf:
                # A naturally-completed command may legitimately omit its final
                # newline. Timeout/forced-limit callers pass eof=False and thereby
                # discard only the possibly torn trailing record.
                data = bytes(buf)
                buf.clear()
                if not process(data):
                    return False
            return True

        while sel.get_map():
            if request.cancel_event is not None and request.cancel_event.is_set() and not cancelled:
                cancelled = True
                _terminate_tree(proc)
            if request.timeout is not None and not timed_out \
                    and time.monotonic() - started >= request.timeout:
                timed_out = True
                _terminate_tree(proc)
            if counting and not count_stop and count_deadline \
                    and time.monotonic() >= count_deadline:
                count_stop = True
                _terminate_tree(proc)
            events = sel.select(0.1)
            if not events and proc.poll() is not None:
                # Pipes can become readable only to report EOF; loop once more.
                events = sel.select(0)
            for key, _mask in events:
                name, pipe, sink = streams[key.fd]
                try:
                    chunk = os.read(key.fd, 65536)
                except BlockingIOError:
                    continue
                if chunk:
                    buffers[name].extend(chunk)
                    if not forward_lines(name, sink):
                        consumer_closed = True
                        _terminate_tree(proc)
                        break
                    if count_stop:
                        _terminate_tree(proc)
                        break
                else:
                    sel.unregister(pipe)
                    natural_eof = not (timed_out or consumer_closed or count_stop or cancelled)
                    if natural_eof and name == 'stdout' and counting:
                        count_finished = True
                    if not forward_lines(name, sink, eof=natural_eof):
                        consumer_closed = True
                        _terminate_tree(proc)
                        break
                    pipe.close()
            if count_stop or timed_out or consumer_closed or cancelled:
                # Drain ready complete records after termination, but never wait
                # for a misbehaving descendant that retained a pipe descriptor.
                # After the cap, the drain keeps feeding the remainder counter.
                drain_until = time.monotonic() + 0.5
                while sel.get_map() and time.monotonic() < drain_until:
                    if count_stop:
                        break
                    ready = sel.select(0.02)
                    if not ready:
                        if proc.poll() is not None:
                            break
                        continue
                    for key, _mask in ready:
                        name, pipe, sink = streams[key.fd]
                        try:
                            chunk = os.read(key.fd, 65536)
                        except BlockingIOError:
                            continue
                        if not chunk:
                            sel.unregister(pipe)
                            pipe.close()
                            continue
                        buffers[name].extend(chunk)
                        if not forward_lines(name, sink):
                            consumer_closed = True
                break

        # Flush complete lines still buffered when the counting drain stopped on
        # its deadline/ceilings; in counting mode they only feed the remainder.
        if counting and buffers['stdout']:
            forward_lines('stdout', out_sink)

        sel.close()
        if proc.poll() is None:
            _terminate_tree(proc)
        try:
            returncode = proc.wait(timeout=1)
        except subprocess.TimeoutExpired:
            returncode = -signal.SIGKILL
        if timed_out:
            returncode = 124
        elif cancelled:
            returncode = 130
        elif limit_reached:
            returncode = 0
        elif consumer_closed:
            returncode = 128 + signal.SIGPIPE
        return SearchResult(
            stdout=b''.join(captured_out),
            stderr=b''.join(captured_err),
            returncode=returncode,
            backend=backend,
            timed_out=timed_out,
            limit_reached=limit_reached,
            consumer_closed=consumer_closed,
            cancelled=cancelled,
            remainder_total=remainder_total,
            remainder_files=tuple(sorted(
                ((path, stats[0], stats[1], stats[2])
                 for path, stats in remainder_files.items()),
                key=lambda row: (-row[1], row[0]))),
            remainder_capped=remainder_capped,
            remainder_complete=bool(limit_reached and count_finished),
        )
    finally:
        if sel is not None:
            sel.close()
        try:
            if proc.poll() is None:
                _terminate_tree(proc)
        finally:
            for pipe in (proc.stdout, proc.stderr):
                pipe.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=1)


def _fd_sink(fd: int) -> Callable[[bytes], bool]:
    def write(data: bytes) -> bool:
        view = memoryview(data)
        while view:
            try:
                n = os.write(fd, view)
            except InterruptedError as exc:
                logger.debug('grep output write interrupted, retrying: %s', exc)
                continue
            except (BrokenPipeError, OSError) as exc:
                if isinstance(exc, BrokenPipeError) or getattr(exc, 'errno', None) == 32:
                    return False
                raise
            view = view[n:]
        return True
    return write


def _inject_safe_excludes(program: str, argv: Sequence[str],
                          exclude_dirs: Sequence[str] = ()) -> list[str]:
    from lib.project_mod import _rust_bridge
    return _rust_bridge.call('grep_engine_inject_excludes', {
        'program': program,
        'argv': list(argv),
        'exclude_dirs': list(exclude_dirs or IGNORE_DIRS),
    })


def _raw_grep_rg_argv(program: str, argv: Sequence[str], cwd: str,
                      safe_excludes: Sequence[str]) -> tuple[str, ...]:
    """Translate a deliberately narrow, byte-compatible GNU subset to rg (Rust engine)."""
    if os.environ.get('TOFU_GREP_EXECUTABLE') or \
            os.environ.get('TOFU_GREP_FORCE_GNU') == '1':
        return ()
    from lib.project_mod import _rust_bridge
    return tuple(_rust_bridge.call('grep_engine_raw_rg_argv', {
        'program': program,
        'argv': list(argv),
        'cwd': cwd,
        'safe_excludes': list(safe_excludes),
    }))


def helper_main(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument('--program', default='grep')
    parser.add_argument('--timeout', type=float, default=None)
    parser.add_argument('--exclude-dir', action='append', default=[])
    ns, rest = parser.parse_known_args(argv)
    if rest and rest[0] == '--':
        rest = rest[1:]
    timeout = ns.timeout
    if timeout is None:
        try:
            timeout = float(os.environ.get(
                'TOFU_GREP_REDIRECT_DEADLINE_S', '40'))
        except (TypeError, ValueError) as exc:
            logger.debug('invalid grep redirect deadline, using default: %s', exc)
            timeout = 40.0
    command = _inject_safe_excludes(ns.program, rest, ns.exclude_dir)
    rg_command = _raw_grep_rg_argv(ns.program, rest, os.getcwd(), ns.exclude_dir)
    request = SearchRequest(
        cwd=os.getcwd(),
        rg_argv=rg_command,
        gnu_argv=tuple(command),
        preferred_backend='auto',
        raw_gnu=not bool(rg_command),
        timeout=max(0.01, timeout) if timeout and timeout > 0 else None,
    )
    result = run_search(
        request,
        stdout_sink=_fd_sink(sys.stdout.fileno()),
        stderr_sink=_fd_sink(sys.stderr.fileno()),
    )
    if result.unavailable:
        os.write(sys.stderr.fileno(), (
            b'search_files helper: GNU grep is unavailable; full GNU option '
            b'compatibility cannot be provided on this host.\n'))
        return 2
    if result.timed_out:
        seconds = f'{timeout:g}'.encode('ascii', errors='replace')
        os.write(sys.stderr.fileno(),
                 b'search_files: timed out after ' + seconds
                 + b's; partial results above. Narrow the path or add an '
                   b'--include glob.\n')
        return 124
    return result.returncode


if __name__ == '__main__':  # pragma: no cover - covered through run_command
    raise SystemExit(helper_main())
