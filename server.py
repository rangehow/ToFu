#!/usr/bin/env python3
"""Retired Python server entrypoint — a pure exec shim for ``tofu-server``.

The production HTTP/API process is the Rust composition in
``packages/tofu-server``. This file contains no application, route, storage,
execution or lifecycle logic: it resolves the compiled ``tofu-server`` binary,
translates the historical CLI spelling, and ``execv``s it in this same process
(no Python parent survives, no Python child is spawned).

Retained options are exactly the contract the Rust binary implements:
``--host``/``--port`` (mapped to ``--listen``), ``--listen`` and ``--no-tls``.
TLS options are refused because ``tofu-server`` has no TLS listener; silently
serving plaintext would downgrade the deployment.

Usage:
    python server.py [--host HOST] [--port PORT] [--no-tls] [--listen ADDR]
    python server.py --version
    python server.py --help

Build the binary with:
    cargo build --release --manifest-path packages/tofu-server/Cargo.toml
"""
from __future__ import annotations

import os
import shutil
import sys

BASE_DIR = os.path.dirname(os.path.abspath(__file__))
BUILD_HINT = 'cargo build --release --manifest-path packages/tofu-server/Cargo.toml'
DEFAULT_HOST = '0.0.0.0'
DEFAULT_PORT = '15000'


def resolve_server_binary(
    base_dir: str = BASE_DIR,
    environ: dict[str, str] | None = None,
) -> str:
    """Resolve the compiled Rust ``tofu-server`` executable or fail closed."""
    env = os.environ if environ is None else environ
    override = str(env.get('TOFU_SERVER_BINARY') or '').strip()
    if override:
        if os.path.isfile(override) and os.access(override, os.X_OK):
            return override
        raise RuntimeError(
            f'TOFU_SERVER_BINARY={override!r} is not an executable file. '
            f'Build it with `{BUILD_HINT}`.')

    for candidate in (
        os.path.join(base_dir, 'target', 'release', 'tofu-server'),
        os.path.join(base_dir, 'target', 'debug', 'tofu-server'),
        os.path.join(base_dir, 'packages', 'tofu-server', 'target', 'release', 'tofu-server'),
        os.path.join(base_dir, 'packages', 'tofu-server', 'target', 'debug', 'tofu-server'),
    ):
        if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
            return candidate

    from_path = shutil.which('tofu-server', path=env.get('PATH'))
    if from_path and os.path.isfile(from_path) and os.access(from_path, os.X_OK):
        return from_path

    raise RuntimeError(
        'Rust server binary `tofu-server` not found. '
        f'Build it with `{BUILD_HINT}` (or set TOFU_SERVER_BINARY).')


def server_argv(args: list[str], environ: dict[str, str] | None = None) -> list[str]:
    """Translate the retained CLI spelling to ``tofu-server serve`` argv."""
    env = os.environ if environ is None else environ
    for name in ('TOFU_TLS', 'TLS_CERTFILE', 'TLS_KEYFILE'):
        if str(env.get(name) or '').strip():
            raise ValueError(
                f'{name} requests TLS, but tofu-server composes plaintext '
                'HTTP only; terminate TLS at a reverse proxy instead')
    host = str(env.get('BIND_HOST') or DEFAULT_HOST).strip() or DEFAULT_HOST
    port = str(env.get('PORT') or DEFAULT_PORT).strip() or DEFAULT_PORT
    listen = ''
    index = 0
    while index < len(args):
        argument = args[index]
        if argument == '--host':
            if index + 1 >= len(args):
                raise ValueError('--host requires a value')
            host = args[index + 1].strip() or host
            index += 2
        elif argument.startswith('--host='):
            host = argument.split('=', 1)[1].strip() or host
            index += 1
        elif argument == '--port':
            if index + 1 >= len(args):
                raise ValueError('--port requires a value')
            port = args[index + 1].strip() or port
            index += 2
        elif argument.startswith('--port='):
            port = argument.split('=', 1)[1].strip() or port
            index += 1
        elif argument == '--listen':
            if index + 1 >= len(args):
                raise ValueError('--listen requires a value')
            listen = args[index + 1].strip()
            index += 2
        elif argument.startswith('--listen='):
            listen = argument.split('=', 1)[1].strip()
            index += 1
        elif argument == '--no-tls':
            index += 1
        elif argument == '--workers':
            if index + 1 >= len(args):
                raise ValueError('--workers requires a value')
            if args[index + 1] != '1':
                raise ValueError('--workers must be 1')
            index += 2
        elif argument.startswith('--workers='):
            if argument.split('=', 1)[1] != '1':
                raise ValueError('--workers must be 1')
            index += 1
        elif argument in ('--certfile', '--keyfile') or argument.startswith(
                ('--certfile=', '--keyfile=')):
            raise ValueError(
                f'{argument} requests TLS, but tofu-server composes plaintext '
                'HTTP only; terminate TLS at a reverse proxy instead')
        elif not argument.startswith('-'):
            raise ValueError('positional server arguments are not supported')
        else:
            raise ValueError(f'unsupported server option: {argument}')
    if not listen:
        try:
            port_value = int(port)
        except (TypeError, ValueError):
            raise ValueError('--port must be an integer from 1 to 65535') from None
        if not 1 <= port_value <= 65535:
            raise ValueError('--port must be an integer from 1 to 65535')
        listen = f'{host}:{port}'
    return ['serve', '--listen', listen]


def _print_help() -> None:
    print(
        'usage: python server.py [--host HOST] [--port PORT] [--no-tls] '
        '[--listen ADDR]\n\n'
        'Starts the Rust tofu-server composition (HTTP/API, storage-backed '
        'native routes and the resident native execution owner).\n\n'
        'This Python file is a retirement shim only; it execs the compiled '
        'binary and contains no server logic.\n'
        f'Build: {BUILD_HINT}\n'
        'Lifecycle operations: python serverctl.py --help\n'
        'Diagnostics        : python serverctl.py doctor')


def main(argv: list[str] | None = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    if '--version' in args:
        try:
            with open(os.path.join(BASE_DIR, 'VERSION'), encoding='utf-8') as version_file:
                version = version_file.read().strip() or 'unknown'
        except OSError:
            version = 'unknown'
        sys.stdout.write(f'Tofu {version}\n')
        return 0
    if any(argument in ('-h', '--help') for argument in args):
        _print_help()
        return 0
    try:
        argv_out = server_argv(args)
        binary = resolve_server_binary()
    except (RuntimeError, ValueError) as exc:
        sys.stderr.write(f'server.py: {exc}\n')
        return 2
    os.environ.setdefault('TOFU_PROJECT_PATH', BASE_DIR)
    os.execv(binary, [binary, *argv_out])
    return 127  # unreachable: execv replaces this process


if __name__ == '__main__':
    raise SystemExit(main())
