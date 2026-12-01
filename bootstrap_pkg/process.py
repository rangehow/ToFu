"""Thin shim delegating bounded pre-boot subprocess execution to Rust ``tofu install exec``.

Wave 7A retired the 203-line Python watchdog/redaction/retry implementation into
``packages/tofu-cli/src/bounded_exec.rs``. Self-contained stdlib-only so
installer fixtures copying this file standalone continue to work.
"""
from __future__ import annotations

from collections import deque
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
from typing import Callable

OUTPUT_LIMIT = 64 * 1024
BUILD_HINT = 'cargo build --release -p tofu-cli --bin tofu'


def _resolve_tofu() -> str:
    root = Path(__file__).resolve().parent.parent
    override = (os.environ.get('TOFU_MANAGER_BINARY') or '').strip()
    if override and override != 'python':
        sibling = Path(override).with_name('tofu')
        if sibling.is_file() and os.access(sibling, os.X_OK):
            return str(sibling)
    for cand in (
        root / 'target' / 'release' / 'tofu',
        root / 'target' / 'debug' / 'tofu',
        root / 'packages' / 'tofu-cli' / 'target' / 'release' / 'tofu',
        root / 'packages' / 'tofu-cli' / 'target' / 'debug' / 'tofu',
    ):
        if cand.is_file() and os.access(cand, os.X_OK):
            return str(cand)
    found = shutil.which('tofu')
    if found and os.path.isfile(found) and os.access(found, os.X_OK):
        return found
    raise RuntimeError(f'Unified Rust CLI binary `tofu` not found. Build it with `{BUILD_HINT}`.')


def run_command(
    command: list[str],
    *,
    cwd: str | None = None,
    timeout: float = 300,
    emit: Callable[[str], None] | None = None,
    env: dict[str, str] | None = None,
    stdin_program: bytes | None = None,
) -> tuple[int, str]:
    """Run one command via Rust ``tofu install exec`` returning ``(rc, <=64 KiB tail)``."""
    binary = _resolve_tofu()
    cli = [binary, 'install', 'exec', '--timeout', str(timeout)]
    if cwd:
        cli.extend(['--cwd', str(cwd)])
    if stdin_program is not None:
        cli.append('--stdin-program')
    cli.extend(['--', *command])
    proc = subprocess.Popen(
        cli,
        env=None if env is None else dict(env),
        stdin=subprocess.PIPE if stdin_program is not None else subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        start_new_session=(os.name != 'nt'),
    )
    if stdin_program is not None and proc.stdin is not None:
        try:
            proc.stdin.write(stdin_program)
        except OSError:
            pass
        finally:
            try:
                proc.stdin.close()
            except OSError:
                pass
    output: deque[str] = deque()
    size = 0
    try:
        assert proc.stdout is not None
        while raw := proc.stdout.readline():
            line = raw.decode('utf-8', errors='replace').rstrip('\r\n')
            entry = line + '\n'
            output.append(entry)
            size += len(entry.encode('utf-8'))
            while size > OUTPUT_LIMIT and output:
                size -= len(output.popleft().encode('utf-8'))
            if emit:
                emit(line)
        proc.wait()
    except BaseException:
        if os.name != 'nt':
            for sig in (signal.SIGTERM, signal.SIGKILL):
                try:
                    os.killpg(proc.pid, sig)
                except ProcessLookupError:
                    pass
        else:
            proc.kill()
        proc.wait()
        raise
    finally:
        if proc.stdout:
            proc.stdout.close()
    return proc.returncode, ''.join(output)


def main(argv: list[str] | None = None) -> int:
    binary = _resolve_tofu()
    args = list(sys.argv[1:] if argv is None else argv)
    cmd = [binary, 'install', 'exec', *args]
    if argv is None:
        os.execv(binary, cmd)
    return int(subprocess.call(cmd))


if __name__ == '__main__':
    raise SystemExit(main())
