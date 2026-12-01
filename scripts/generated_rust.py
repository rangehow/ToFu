"""Generated Rust formatting and tofu-xtask delegation helpers.

Entries:
- format_generated_rust: formats a ``.rs`` file with rustfmt inside its crate.
- run_xtask / run_xtask_cli / run_xtask_stdout / run_xtask_json: delegates
  contract rendering and drift checks to ``packages/tofu-xtask``.
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
XTASK_MANIFEST = ROOT / 'packages' / 'tofu-xtask' / 'Cargo.toml'


def _crate_of(output: Path) -> Path:
    for directory in Path(output).resolve().parents:
        if (directory / 'Cargo.toml').is_file():
            return directory
    raise ValueError(f'{output} is not inside a Cargo crate')


def format_generated_rust(source: str, output: Path) -> str:
    """``source`` as rustfmt formats it inside ``output``'s crate, else an explicit failure."""
    from serverctl_pkg.native_engine import resolve_cargo
    crate = _crate_of(output)
    with open(crate / 'Cargo.toml', 'rb') as manifest:
        edition = tomllib.load(manifest)['package']['edition']
    cargo, environment = resolve_cargo(os.environ, root=ROOT)
    rustfmt = shutil.which('rustfmt', path=environment['PATH']) if cargo else None
    if rustfmt is None:
        raise RuntimeError('generated Rust needs rustfmt: no Rust toolchain found '
                           '(set CARGO_HOME/RUSTUP_HOME in the environment or .env)')
    # cwd selects the crate's toolchain override and any rustfmt.toml.
    completed = subprocess.run([rustfmt, '--edition', edition, '--emit', 'stdout'],
                               input=source, text=True, capture_output=True,
                               cwd=crate, env=environment, check=False)
    if completed.returncode != 0:
        raise RuntimeError(f'rustfmt rejected generated Rust for {output}: {completed.stderr.strip()}')
    return completed.stdout


def run_xtask(
    subcommand: str,
    *,
    args: tuple[str, ...] | list[str] = (),
    root: Path = ROOT,
    stdin: str | None = None,
) -> subprocess.CompletedProcess[str]:
    """Invoke ``tofu-xtask <subcommand>`` using the repository's resolved Cargo."""
    from serverctl_pkg.native_engine import resolve_cargo

    cargo, environment = resolve_cargo(os.environ, root=root)
    if cargo is None:
        raise RuntimeError(
            f'the {subcommand} renderer needs Rust: no cargo found '
            '(set CARGO_HOME/RUSTUP_HOME in the environment or .env)')
    command = [
        cargo, 'run', '--quiet', '--locked',
        '--manifest-path', str(root / 'packages' / 'tofu-xtask' / 'Cargo.toml'),
        '--', subcommand, '--root', str(root), *args,
    ]
    return subprocess.run(
        command,
        cwd=root,
        env=environment,
        input=stdin,
        capture_output=True,
        text=True,
        check=False,
    )


def run_xtask_cli(
    subcommand: str,
    argv: list[str] | None = None,
    *,
    root: Path = ROOT,
    description: str | None = None,
) -> int:
    """Standard ``[--check]`` CLI wrapper forwarding to ``tofu-xtask <subcommand>``."""
    parser = argparse.ArgumentParser(description=description)
    parser.add_argument('--check', action='store_true')
    parsed = parser.parse_args(argv)
    result = run_xtask(
        subcommand,
        args=('--check',) if parsed.check else (),
        root=root,
    )
    if result.stdout:
        sys.stdout.write(result.stdout)
    if result.stderr:
        sys.stderr.write(result.stderr)
    return result.returncode


def run_xtask_stdout(
    subcommand: str,
    *,
    args: tuple[str, ...] | list[str] = (),
    root: Path = ROOT,
    stdin: str | None = None,
    error_cls: type[BaseException] = ValueError,
) -> str:
    """Invoke ``tofu-xtask`` and return stdout, raising ``error_cls`` on failure."""
    result = run_xtask(subcommand, args=args, root=root, stdin=stdin)
    if result.returncode != 0:
        message = result.stderr.strip().removeprefix('tofu-xtask: ')
        raise error_cls(message or f'tofu-xtask {subcommand} failed')
    return result.stdout


def run_xtask_json(
    subcommand: str,
    *,
    args: tuple[str, ...] | list[str] = (),
    root: Path = ROOT,
    stdin: str | None = None,
) -> dict[str, str]:
    """Invoke ``tofu-xtask <subcommand> --emit-json`` and decode the output map."""
    return json.loads(
        run_xtask_stdout(subcommand, args=(*args, '--emit-json'), root=root, stdin=stdin))
