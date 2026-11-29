#!/usr/bin/env python3
"""Retired remote Cargo entry: local compatibility, never a Hope job.

Normal built-ins retain their Cargo arguments and caller environment.  This is
not a sandbox: Cargo build scripts, tests, and plugins are trusted code.  See
``docs/RUST_BUILDS.md`` for the refused legacy cases and their alternatives.
"""
from __future__ import annotations

import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
from typing import NoReturn


class Refused(Exception):
    """A legacy operation cannot be migrated here without changing semantics."""


def parse(argv: list[str]) -> tuple[Path, list[str]]:
    directory = Path.cwd()
    # The old argparse interface consumed -C anywhere before `--`, even
    # after the Cargo verb; the last occurrence selected the working directory.
    # After `--` every byte belongs to Cargo or its test binary.
    boundary = argv.index('--') if '--' in argv else len(argv)
    before, after = argv[:boundary], argv[boundary:]
    args = []
    index = 0
    while index < len(before):
        arg = before[index]
        if arg == '-C':
            index += 1
            if index == len(before):
                raise Refused('-C requires a directory')
            directory = Path(before[index])
        elif arg.startswith('-C') and len(arg) > 2:
            directory = Path(arg[3:] if arg.startswith('-C=') else arg[2:])
        else:
            args.append(arg)
        index += 1
    before_separator = list(args)
    if after:
        # An initial `--` belongs to this wrapper; otherwise Cargo sees it.
        args.extend(after if args else after[1:])
    if any(arg == '--after-build' or arg.startswith('--after-build=') or
           arg == '--clean-source' for arg in before_separator):
        raise Refused('--after-build/--clean-source are temporarily unavailable: '
                      'a plain local build and runner do not prove the old source/binary provenance')
    if not args or args[0] not in {'build', 'test', 'check', 'clippy'}:
        raise Refused('only literal build/test/check/clippy are migrated; '
                      'clean, aliases and global Cargo options are not executed by this legacy entry')
    return directory, args


def checked_clippy_plugin(directory: Path) -> None:
    """Reject aliases; dispatch the plugin directly so a later alias change cannot run it."""
    # Cargo executes this environment alias even when `cargo --list` omits it.
    if 'CARGO_ALIAS_CLIPPY' in os.environ:
        raise Refused('CARGO_ALIAS_CLIPPY defines or overrides a clippy alias')
    try:
        listed = subprocess.run(['cargo', '--list', '--color=never'], cwd=directory,
                                text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                check=False)
    except OSError as error:
        raise Refused(f'could not inspect local Cargo commands: {error}') from error
    rows = [(match.group(1) or '').strip() for line in listed.stdout.splitlines()
            if (match := re.match(r'^\s+clippy(?:\s+(.*))?$', line))]
    if listed.returncode or len(rows) != 1 or rows[0].startswith('alias:'):
        raise Refused('clippy is an alias or Cargo command inspection is ambiguous; '
                      'the legacy wrapper will not execute it')


def run(directory: Path, args: list[str]) -> NoReturn:
    command = ['cargo', *args]
    if args[0] == 'clippy':
        checked_clippy_plugin(directory)
        # Cargo's external-subcommand protocol is `cargo-clippy clippy ...`.
        # Use it directly after inspection: unlike a second `cargo clippy`, it
        # cannot be redirected by a racing edit to a user-defined Cargo alias.
        command = ['cargo-clippy', *args]
        print('remote-cargo: invoking the local cargo-clippy plugin directly '
              'after rejecting aliases', file=sys.stderr, flush=True)
    else:
        print('remote-cargo: executing local Cargo; no Hope job is submitted', file=sys.stderr, flush=True)
    try:
        os.chdir(directory)
        environment = dict(os.environ)
        if args[0] == 'clippy':
            environment['CARGO'] = shutil.which('cargo') or 'cargo'
        # No intermediary remains to lose a signal or leave an orphaned Cargo.
        os.execvpe(command[0], command, environment)
    except OSError as error:
        raise Refused(f'could not start {command[0]} in {directory}: {error}') from error


def main(argv: list[str] | None = None) -> int:
    supplied = list(sys.argv[1:] if argv is None else argv)
    before_separator = supplied[:supplied.index('--')] if '--' in supplied else supplied
    if any(arg in ('--help', '-h') for arg in before_separator):
        print('usage: remote_cargo.py [-C DIR] [--] build|test|check|clippy [CARGO ARGS...]')
        print('Local-only compatibility; see docs/RUST_BUILDS.md for refused legacy operations.')
        return 0
    try:
        directory, args = parse(supplied)
        return run(directory, args)
    except Refused as error:
        print(f'remote-cargo: {error}\n'
              f'Original invocation: {shlex.join(["remote_cargo.py", *supplied])}\n'
              'No Cargo build/test/check/clippy ran. No Hope job was submitted.\n'
              'See docs/RUST_BUILDS.md for the local command and its evidence limits; '
              'inspect the target and obtain authorization before any direct clean.', file=sys.stderr)
        return 125
    except KeyboardInterrupt:
        return 130


if __name__ == '__main__':
    raise SystemExit(main())
