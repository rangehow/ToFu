"""Parallel ``cp`` engine for run_command: one copier, two transparent entries.

Accepted surface and filesystem execution live in Rust (`packages/tofu-project`:
`copy_plan.rs` + `copy_exec.rs`). Python retains only the thread-pool dispatch
harness, cooperative stop/deadline checks, and standalone script bootstrap.
"""

from __future__ import annotations

import os
import sys
import threading
import time
from concurrent.futures import as_completed
from dataclasses import dataclass, field

_SCRIPT_MODE = __package__ in (None, '')
if _SCRIPT_MODE:  # pragma: no cover - exercised via helper subprocess
    import sys as _sys
    from pathlib import Path as _Path
    _sys.path.insert(0, str(_Path(__file__).resolve().parents[2]))


def _utf8_locale():
    probe = ' '.join(os.environ.get(k, '')
                     for k in ('LC_ALL', 'LC_CTYPE', 'LANG'))
    return 'utf-8' in probe.lower() or 'utf8' in probe.lower()


_UTF8_LOCALE = _utf8_locale()


def _cause(error):
    return str(error) or type(error).__name__


@dataclass
class CopySource:
    display: str            # as typed (for diagnostics / -v)
    follow_root: bool       # trailing slash on a symlink operand


@dataclass
class CopyPlan:
    sources: list
    dest: str
    recursive: bool = False
    preserve: bool = False
    preserve_links: bool = False
    no_dereference: bool = False
    force: bool = False
    verbose: bool = False
    update: bool = False
    no_clobber: bool = False
    one_file_system: bool = False


def parse_cp_argv(argv):
    """Parse cp operands (program word excluded). Returns CopyPlan or None (Rust engine)."""
    from lib.project_mod import _rust_bridge
    raw = _rust_bridge.call('copy_parse_argv', {'argv': list(argv)})
    if raw is None:
        return None
    return CopyPlan(
        sources=[CopySource(display=s['display'], follow_root=s['follow_root'])
                 for s in raw['sources']],
        dest=raw['dest'],
        recursive=raw['recursive'],
        preserve=raw['preserve'],
        preserve_links=raw['preserve_links'],
        no_dereference=raw['no_dereference'],
        force=raw['force'],
        verbose=raw['verbose'],
        update=raw['update'],
        no_clobber=raw['no_clobber'],
        one_file_system=raw['one_file_system'],
    )


@dataclass
class CopyResult:
    exit_code: int = 0
    errors: list = field(default_factory=list)
    verbose_lines: list = field(default_factory=list)
    entries_copied: int = 0
    bytes_copied: int = 0
    timed_out: bool = False
    stopped: bool = False


class _Engine:
    def __init__(self, plan, cwd, *, workers, on_verbose=None, on_error=None,
                 stop_check=None, deadline=None):
        self.plan = plan
        self.cwd = cwd
        self.workers = max(1, workers)
        self.on_verbose = on_verbose
        self.on_error = on_error
        self.stop_check = stop_check
        self.deadline = deadline
        self.result = CopyResult()
        self._lock = threading.Lock()
        self._hardlinks = {}             # (dev, ino) -> (first dst_abs, dst_disp)

    def _interrupted(self):
        if self.stop_check is not None and self.stop_check():
            self.result.stopped = True
            return True
        if self.deadline is not None and time.monotonic() >= self.deadline:
            self.result.timed_out = True
            return True
        return False

    def _emit_verbose(self, line):
        if self.on_verbose is not None:
            self.on_verbose(line)
        with self._lock:
            self.result.verbose_lines.append(line)

    def _error(self, message):
        if self.on_error is not None:
            self.on_error(message)
        with self._lock:
            self.result.errors.append(message)
            self.result.exit_code = 1

    def _pool(self):
        if _SCRIPT_MODE:
            from tofu_workers import DemandExecutor
            return DemandExecutor(max_workers=self.workers, queue_capacity=0,
                max_abandoned_workers=self.workers, thread_name_prefix='tofu-cp',
                daemon_workers=False)
        from lib.observability import InstrumentedThreadPoolExecutor
        return InstrumentedThreadPoolExecutor(max_workers=self.workers,
            metric_pool='project-copy', thread_name_prefix='tofu-cp')

    def _run_level(self, tasks, fn):
        """Run tasks for one dependency level; stop scheduling on interrupt."""
        futures = []
        with self._pool() as pool:
            for task in tasks:
                if self._interrupted():
                    break
                try:
                    futures.append(pool.submit(fn, task))
                except Exception as error:
                    self._error(f'cp: cannot start copy task: {_cause(error)}')
            for future in as_completed(futures):
                try:
                    future.result()
                except Exception as error:
                    self._error(f'cp: copy worker failed: {_cause(error)}')

    def _make_dir(self, task):
        if self._interrupted():
            return
        from lib.project_mod import _rust_bridge
        res = _rust_bridge.call('copy_exec_make_dir', {
            'src_disp': task['src_disp'], 'dst_abs': task['dst_abs'], 'dst_disp': task['dst_disp'],
            'verbose': self.plan.verbose, 'utf8_locale': _UTF8_LOCALE,
        })
        if res['error']:
            self._error(res['error'])
            return
        if res['verbose']:
            self._emit_verbose(res['verbose'])
        if res['copied']:
            with self._lock:
                self.result.entries_copied += 1

    def _copy_one_file(self, task):
        if self._interrupted():
            return
        from lib.project_mod import _rust_bridge
        plan = self.plan
        res = _rust_bridge.call('copy_exec_file', {
            'src_abs': task['src_abs'], 'src_disp': task['src_disp'], 'dst_abs': task['dst_abs'],
            'dst_disp': task['dst_disp'], 'mode': task['mode'], 'size': task['size'],
            'blocks': task['blocks'], 'atime_ns': task['atime_ns'], 'mtime_ns': task['mtime_ns'],
            'no_clobber': plan.no_clobber, 'update': plan.update, 'force': plan.force,
            'preserve': plan.preserve, 'verbose': plan.verbose, 'utf8_locale': _UTF8_LOCALE,
        })
        if res['error']:
            self._error(res['error'])
            return
        if not res['copied']:
            return
        if plan.preserve_links and task['nlink'] > 1:
            with self._lock:
                self._hardlinks.setdefault(
                    (task['dev'], task['ino']), (task['dst_abs'], task['dst_disp']))
        if res['verbose']:
            self._emit_verbose(res['verbose'])
        with self._lock:
            self.result.entries_copied += 1
            self.result.bytes_copied += res['bytes']

    def _copy_one_symlink(self, task):
        if self._interrupted():
            return
        from lib.project_mod import _rust_bridge
        plan = self.plan
        res = _rust_bridge.call('copy_exec_symlink', {
            'src_abs': task['src_abs'], 'src_disp': task['src_disp'], 'dst_abs': task['dst_abs'],
            'dst_disp': task['dst_disp'], 'mtime_ns': task['mtime_ns'], 'no_clobber': plan.no_clobber,
            'update': plan.update, 'verbose': plan.verbose, 'utf8_locale': _UTF8_LOCALE,
        })
        if res['error']:
            self._error(res['error'])
            return
        if not res['copied']:
            return
        if res['verbose']:
            self._emit_verbose(res['verbose'])
        with self._lock:
            self.result.entries_copied += 1

    def _make_link(self, task):
        if self._interrupted():
            return
        inode_key, dst_abs, dst_disp = task
        with self._lock:
            canonical = self._hardlinks.get(inode_key)
        if canonical is None or canonical[0] == dst_abs:
            return
        from lib.project_mod import _rust_bridge
        res = _rust_bridge.call('copy_exec_hardlink', {
            'canonical_abs': canonical[0], 'dst_abs': dst_abs, 'dst_disp': dst_disp,
            'utf8_locale': _UTF8_LOCALE,
        })
        if res['error']:
            self._error(res['error'])

    def _apply_dir_metadata(self, task):
        if self._interrupted():
            return
        from lib.project_mod import _rust_bridge
        _rust_bridge.call('copy_exec_dir_meta', {
            'dst_abs': task['dst_abs'], 'mode': task['mode'], 'atime_ns': task['atime_ns'],
            'mtime_ns': task['mtime_ns'],
        })

    def run(self):
        from lib.project_mod import _rust_bridge
        plan = self.plan
        if self._interrupted():
            return self.result
        walked = _rust_bridge.call('copy_exec_walk_sources', {
            'sources': [{'display': s.display, 'follow_root': s.follow_root}
                        for s in plan.sources],
            'dest': plan.dest, 'cwd': self.cwd, 'recursive': plan.recursive,
            'one_file_system': plan.one_file_system, 'utf8_locale': _UTF8_LOCALE,
        })
        for err in walked['errors']:
            self._error(err)
        dirs, files, symlinks = walked['dirs'], walked['files'], walked['symlinks']
        if self._interrupted():
            return self.result

        by_level = {}
        for task in dirs:
            by_level.setdefault(task['depth'], []).append(task)
        for level in sorted(by_level):
            if self._interrupted():
                break
            self._run_level(by_level[level], self._make_dir)

        if files and not self._interrupted():
            self._run_level(files, self._copy_one_file)

        if not self._interrupted():
            link_tasks = [
                ((t['dev'], t['ino']), t['dst_abs'], t['dst_disp'])
                for t in files if t['nlink'] > 1 and plan.preserve_links
            ]
            if link_tasks:
                self._run_level(link_tasks, self._make_link)
            if symlinks:
                self._run_level(symlinks, self._copy_one_symlink)

        if plan.preserve and not self._interrupted():
            for level in sorted(by_level, reverse=True):
                if self._interrupted():
                    break
                self._run_level(by_level[level], self._apply_dir_metadata)

        return self.result


def default_workers():
    from runtime_guards import resolve_resource_budget
    return resolve_resource_budget('TOFU_AGENT_WORKERS', maximum=sys.maxsize)


def configured_workers():
    raw = os.environ.get('TOFU_CP_WORKERS', '').strip()
    if raw:
        try:
            return max(1, int(raw))
        except ValueError:
            pass
    return default_workers()


def run_copy_plan(plan, cwd, *, workers=None, on_verbose=None, on_error=None,
                  stop_check=None, deadline=None):
    """Execute a parsed plan. Returns :class:`CopyResult`."""
    engine = _Engine(plan, cwd, workers=workers or configured_workers(),
                     on_verbose=on_verbose, on_error=on_error,
                     stop_check=stop_check, deadline=deadline)
    return engine.run()


def literal_cp_segment(segment):
    """Whether a cp segment's words reach cp verbatim, so the engine may replace it."""
    from lib.project_mod.command_analysis import shell_source_has_expansion
    return not shell_source_has_expansion(segment)


def plan_cp_splice(command):
    """Rewrite standalone cp segments to the helper (Rust engine)."""
    if os.name != 'posix' or not command or not command.strip():
        return None
    from lib.project_mod import _rust_bridge
    return _rust_bridge.call('copy_plan_splice', {
        'command': command, 'python_exe': os.path.abspath(sys.executable),
        'helper_path': os.path.abspath(__file__), 'workers': configured_workers(),
    })


def helper_main(argv=None):
    args = list(sys.argv[1:] if argv is None else argv)
    workers = configured_workers()
    while args and args[0].startswith('--') and args[0] != '--':
        if args[0] == '--workers' and len(args) > 1:
            try:
                workers = max(1, min(64, int(args[1])))
            except ValueError:
                pass
            args = args[2:]
        else:
            args = args[1:]
    if args and args[0] == '--':
        args = args[1:]
    plan = parse_cp_argv(args)
    if plan is None:
        try:
            os.execvp('cp', ['cp'] + args)
        except OSError:
            return 127
    out = _fd_line_sink(sys.stdout.fileno())
    err = _fd_line_sink(sys.stderr.fileno())
    result = run_copy_plan(
        plan, os.getcwd(), workers=workers,
        on_verbose=out, on_error=err)
    return result.exit_code


def _fd_line_sink(fd):
    def write(text):
        data = (text + '\n').encode('utf-8', errors='replace')
        view = memoryview(data)
        while view:
            try:
                written = os.write(fd, view)
            except InterruptedError:
                continue
            except OSError:
                return
            view = view[written:]
    return write


if __name__ == '__main__':  # pragma: no cover - exercised via run_command
    raise SystemExit(helper_main())
