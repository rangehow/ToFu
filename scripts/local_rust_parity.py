#!/usr/bin/env python3
"""Local source-bound Rust build-and-parity runner.

Responsibility:
  Export an exact Git HEAD tree via ``git archive --format=tar``, compile a
  Rust binary with ``cargo build --locked --offline`` inside an isolated
  ``CARGO_TARGET_DIR`` under ``$TMPDIR``, bind the compiled binary's SHA-256
  and snapshot digests to existing post-build provenance environment variables,
  execute a parity oracle against that clean snapshot and binary, and emit a
  structured JSON receipt.

Entry points:
  - CLI: ``python3 scripts/local_rust_parity.py --crate-dir ... --bin ... --oracle-cmd ...``
  - Programmatic: ``parse_args()``, ``run_parity()``, ``main()``

Provenance and isolation boundaries:
  - Guarantees local source-to-binary binding for a clean Git HEAD snapshot
    (``provenance_kind: "local-source-bound"``) without mutating the caller's
    working tree or shared Cargo target directories.
  - Does NOT claim OS, container, network, or credential isolation: local Cargo
    build scripts and oracle commands execute with the caller's host
    permissions.

Dependencies:
  Python standard library only, plus local ``git`` and ``cargo`` executables.
"""
from __future__ import annotations

from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import time
from typing import Mapping, Sequence

RECEIPT_SCHEMA = 'tofu.local-rust-parity-receipt/v1'
PROVENANCE_KIND = 'local-source-bound'
ISOLATION_CLAIM = 'none (local host execution; no OS/container/network sandbox)'
REFUSAL_EXIT_CODE = 125
_HEX40_RE = re.compile(r'^[0-9a-f]{40}$')
_ENV_NAME_RE = re.compile(r'^[A-Za-z_][A-Za-z0-9_]*$')

_KNOWN_RUNNER_FLAGS = frozenset({
    '--repo',
    '--crate-dir',
    '--bin',
    '--profile',
    '--binary-relpath',
    '--cargo-arg',
    '--python',
    '--binary-env',
    '--receipt',
    '--allow-dirty',
    '--keep-temp',
    '--oracle-cmd',
    '-h',
    '--help',
})

_VALUE_FLAGS = frozenset({
    '--repo',
    '--crate-dir',
    '--bin',
    '--profile',
    '--binary-relpath',
    '--cargo-arg',
    '--python',
    '--binary-env',
    '--receipt',
})


class ParityRunnerError(Exception):
    """Precondition or provenance failure; exits with code 125."""


@dataclass(frozen=True)
class RunConfig:
    repo: Path | None
    crate_dir: str
    bin_name: str | None
    profile: str
    binary_relpath: str
    cargo_args: tuple[str, ...]
    oracle_cmd: tuple[str, ...]
    python_exe: str
    binary_envs: tuple[str, ...]
    receipt_path: Path | None
    allow_dirty: bool
    keep_temp: bool


@dataclass(frozen=True)
class GitState:
    repo_root: Path
    commit_sha: str
    tree_sha: str
    clean_tree: bool
    dirty_summary: tuple[str, ...]


def _usage_text() -> str:
    return (
        'usage: local_rust_parity.py --crate-dir DIR (--bin NAME | --binary-relpath PATH)\n'
        '                            [--repo DIR] [--profile release|dev|NAME]\n'
        '                            [--cargo-arg ARG ...] [--python PATH]\n'
        '                            [--binary-env VAR ...] [--receipt PATH]\n'
        '                            [--allow-dirty] [--keep-temp]\n'
        '                            (--oracle-cmd CMD... | -- CMD...)\n'
        '\n'
        'Export exact Git HEAD via `git archive --format=tar`, build locally with\n'
        '`cargo build --locked --offline` in an isolated $TMPDIR target directory,\n'
        'verify binary SHA-256, run the parity oracle against the extracted snapshot,\n'
        'and write a local-source-bound JSON receipt.\n'
        '\n'
        'Oracle command placeholders: {binary}, {binary_sha256}, {snapshot},\n'
        '{python}, {tmpdir}. Use `--` before the oracle command when the oracle\n'
        'accepts flags that collide with runner options.\n'
    )


def normalize_relative_posix_path(raw: str, *, label: str) -> str:
    """Validate and normalize a relative POSIX path that cannot escape its root."""
    if not raw or any(ch in raw for ch in ('\n', '\r', '\0')):
        raise ParityRunnerError(f'{label} must be a nonempty relative path without control characters')
    posix = PurePosixPath(raw)
    if posix.is_absolute() or not posix.parts or any(part in ('', '.', '..') for part in posix.parts):
        raise ParityRunnerError(f'{label} must be a normalized relative path without "..": {raw!r}')
    normalized = str(posix)
    if normalized != raw.strip('/'):
        raise ParityRunnerError(f'{label} must be a normalized relative path: {raw!r}')
    return normalized


def profile_target_subdir(profile: str) -> str:
    """Map a Cargo profile name to its subdirectory under CARGO_TARGET_DIR."""
    if not profile or any(ch in profile for ch in ('/', '\\', '\0', '\n', '\r')) or profile in ('.', '..'):
        raise ParityRunnerError(f'invalid cargo profile: {profile!r}')
    if profile in ('dev', 'debug'):
        return 'debug'
    return profile


def _split_single_oracle_token(token: str) -> list[str]:
    """Split a single quoted command string unless it names an existing file path."""
    if not token:
        raise ParityRunnerError('--oracle-cmd must not be empty')
    if any(ch.isspace() for ch in token) and not Path(token).exists():
        parts = shlex.split(token)
        if not parts:
            raise ParityRunnerError('--oracle-cmd must not be empty')
        return parts
    return [token]


def _is_runner_flag(token: str) -> bool:
    if token in _KNOWN_RUNNER_FLAGS:
        return True
    name, sep, _ = token.partition('=')
    return bool(sep) and name in (_VALUE_FLAGS | {'--oracle-cmd'})


def parse_args(argv: Sequence[str]) -> RunConfig:
    """Parse CLI arguments without invoking a shell or hiding oracle flags."""
    args_list = list(argv)
    if '--' in args_list:
        boundary = args_list.index('--')
        head, trailing = args_list[:boundary], args_list[boundary + 1:]
    else:
        head, trailing = args_list, []

    repo: Path | None = None
    crate_dir: str | None = None
    bin_name: str | None = None
    profile = 'release'
    binary_relpath_arg: str | None = None
    cargo_args: list[str] = []
    python_arg: str | None = None
    binary_envs: list[str] = []
    receipt_path: Path | None = None
    allow_dirty = False
    keep_temp = False
    oracle_cmd_tokens: list[str] | None = None

    idx = 0
    while idx < len(head):
        token = head[idx]
        if token in ('-h', '--help'):
            print(_usage_text(), end='')
            raise SystemExit(0)
        if token == '--allow-dirty':
            allow_dirty = True
            idx += 1
            continue
        if token == '--keep-temp':
            keep_temp = True
            idx += 1
            continue
        if token == '--oracle-cmd':
            if oracle_cmd_tokens is not None:
                raise ParityRunnerError('--oracle-cmd may only be supplied once')
            idx += 1
            collected: list[str] = []
            while idx < len(head) and not _is_runner_flag(head[idx]):
                collected.append(head[idx])
                idx += 1
            if not collected:
                raise ParityRunnerError('--oracle-cmd requires a command')
            oracle_cmd_tokens = (
                _split_single_oracle_token(collected[0]) if len(collected) == 1 else collected
            )
            continue
        if token.startswith('--oracle-cmd='):
            if oracle_cmd_tokens is not None:
                raise ParityRunnerError('--oracle-cmd may only be supplied once')
            oracle_cmd_tokens = _split_single_oracle_token(token.split('=', 1)[1])
            idx += 1
            continue

        flag, has_eq, attached = token.partition('=')
        if flag in _VALUE_FLAGS:
            if has_eq:
                value = attached
                idx += 1
            else:
                idx += 1
                if idx >= len(head):
                    raise ParityRunnerError(f'{flag} requires a value')
                value = head[idx]
                idx += 1
            if flag == '--repo':
                repo = Path(value)
            elif flag == '--crate-dir':
                crate_dir = value
            elif flag == '--bin':
                bin_name = value
            elif flag == '--profile':
                profile = value
            elif flag == '--binary-relpath':
                binary_relpath_arg = value
            elif flag == '--cargo-arg':
                cargo_args.append(value)
            elif flag == '--python':
                python_arg = value
            elif flag == '--binary-env':
                if not _ENV_NAME_RE.fullmatch(value):
                    raise ParityRunnerError(f'invalid --binary-env variable name: {value!r}')
                binary_envs.append(value)
            elif flag == '--receipt':
                receipt_path = Path(value)
            continue

        raise ParityRunnerError(f'unrecognized argument: {token!r} (use `--` before oracle commands)')

    if oracle_cmd_tokens is not None and trailing:
        raise ParityRunnerError('specify either --oracle-cmd or trailing `-- <cmd...>`, not both')
    final_oracle = tuple(oracle_cmd_tokens if oracle_cmd_tokens is not None else trailing)
    if not final_oracle:
        raise ParityRunnerError('an oracle command is required via --oracle-cmd or `-- <cmd...>`')

    if not crate_dir:
        raise ParityRunnerError('--crate-dir is required')
    if not Path(crate_dir).is_absolute() and crate_dir not in ('.', './'):
        crate_dir = normalize_relative_posix_path(crate_dir.replace('\\', '/'), label='--crate-dir')

    profile_subdir = profile_target_subdir(profile)
    if bin_name is not None:
        if not bin_name or any(ch in bin_name for ch in ('/', '\\', '\0', '\n', '\r')):
            raise ParityRunnerError(f'invalid --bin name: {bin_name!r}')
    if binary_relpath_arg is not None:
        binary_relpath = normalize_relative_posix_path(binary_relpath_arg, label='--binary-relpath')
    elif bin_name is not None:
        suffix = '.exe' if os.name == 'nt' else ''
        binary_relpath = normalize_relative_posix_path(
            f'{profile_subdir}/{bin_name}{suffix}', label='binary_relpath',
        )
    else:
        raise ParityRunnerError('either --bin or --binary-relpath is required')

    # Use abspath (NOT resolve) so a project .venv/bin/python3 symlink keeps its pyvenv.cfg.
    python_exe = os.path.abspath(python_arg if python_arg is not None else sys.executable)
    if not os.path.isfile(python_exe) or not os.access(python_exe, os.X_OK):
        raise ParityRunnerError(f'python interpreter is not an executable file: {python_exe}')

    resolved_receipt = Path(os.path.abspath(receipt_path)) if receipt_path is not None else None
    resolved_repo = Path(os.path.abspath(repo)) if repo is not None else None

    return RunConfig(
        repo=resolved_repo,
        crate_dir=crate_dir,
        bin_name=bin_name,
        profile=profile,
        binary_relpath=binary_relpath,
        cargo_args=tuple(cargo_args),
        oracle_cmd=final_oracle,
        python_exe=python_exe,
        binary_envs=tuple(binary_envs),
        receipt_path=resolved_receipt,
        allow_dirty=allow_dirty,
        keep_temp=keep_temp,
    )


def _git_stdout(cwd: Path, *args: str) -> str:
    result = subprocess.run(
        ['git', *args],
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        detail = result.stderr.strip() or f'git {" ".join(args)} exited {result.returncode}'
        raise ParityRunnerError(f'git failure in {cwd}: {detail}')
    return result.stdout


def resolve_repo_and_crate(repo_arg: Path | None, crate_arg: str) -> tuple[Path, str]:
    """Resolve the Git repository root and the crate's normalized relative path."""
    crate_path = Path(crate_arg)
    if repo_arg is not None:
        anchor = repo_arg
    elif crate_path.is_absolute():
        anchor = crate_path
    else:
        anchor = Path.cwd()
    if not anchor.exists():
        raise ParityRunnerError(f'repository or crate path does not exist: {anchor}')
    toplevel = Path(_git_stdout(anchor, 'rev-parse', '--show-toplevel').strip()).resolve()

    if crate_path.is_absolute():
        resolved_crate = crate_path.resolve()
        try:
            rel_posix = resolved_crate.relative_to(toplevel).as_posix()
        except ValueError as error:
            raise ParityRunnerError(
                f'--crate-dir {crate_arg!r} is outside Git repository {toplevel}'
            ) from error
    else:
        rel_posix = crate_arg.replace('\\', '/').strip('/')

    if rel_posix in ('', '.'):
        return toplevel, '.'
    normalized = normalize_relative_posix_path(rel_posix, label='--crate-dir')
    return toplevel, normalized


def inspect_git_state(repo_root: Path, *, allow_dirty: bool) -> GitState:
    """Inspect HEAD commit/tree SHAs and enforce clean-tree provenance by default."""
    commit_sha = _git_stdout(repo_root, 'rev-parse', 'HEAD').strip()
    if not _HEX40_RE.fullmatch(commit_sha):
        raise ParityRunnerError(f'unexpected HEAD commit SHA: {commit_sha!r}')
    tree_sha = _git_stdout(repo_root, 'rev-parse', f'{commit_sha}^{{tree}}').strip()
    if not _HEX40_RE.fullmatch(tree_sha):
        raise ParityRunnerError(f'unexpected HEAD tree SHA: {tree_sha!r}')
    status_raw = _git_stdout(repo_root, 'status', '--porcelain=v1', '--untracked-files=all')
    dirty_lines = tuple(line for line in status_raw.splitlines() if line)
    clean_tree = not dirty_lines
    if not clean_tree and not allow_dirty:
        preview = '; '.join(dirty_lines[:5])
        suffix = f' (+{len(dirty_lines) - 5} more)' if len(dirty_lines) > 5 else ''
        raise ParityRunnerError(
            f'refusing to run source-bound parity on a dirty Git working tree ({len(dirty_lines)} path(s): '
            f'{preview}{suffix}). Commit or stash changes first, or pass --allow-dirty strictly for '
            f'non-certifying debug runs.'
        )
    return GitState(
        repo_root=repo_root,
        commit_sha=commit_sha,
        tree_sha=tree_sha,
        clean_tree=clean_tree,
        dirty_summary=dirty_lines[:20],
    )


def file_sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open('rb') as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b''):
            digest.update(chunk)
    return digest.hexdigest()


def export_git_archive(repo_root: Path, commit_sha: str, tar_path: Path) -> str:
    """Export exact Git commit tree via `git archive --format=tar` and return its SHA-256."""
    digest = hashlib.sha256()
    proc = subprocess.Popen(
        ['git', 'archive', '--format=tar', commit_sha],
        cwd=repo_root,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    assert proc.stdout is not None and proc.stderr is not None
    try:
        with tar_path.open('wb') as out:
            while True:
                chunk = proc.stdout.read(1024 * 1024)
                if not chunk:
                    break
                out.write(chunk)
                digest.update(chunk)
        stderr_bytes = proc.stderr.read()
        returncode = proc.wait()
    finally:
        proc.stdout.close()
        proc.stderr.close()

    if returncode != 0:
        detail = stderr_bytes.decode('utf-8', 'replace').strip() or f'exit code {returncode}'
        raise ParityRunnerError(f'git archive failed for {commit_sha}: {detail}')
    archive_sha = digest.hexdigest()
    verified_sha = file_sha256(tar_path)
    if verified_sha != archive_sha:
        raise ParityRunnerError('exported archive SHA-256 verification mismatch')
    return archive_sha


def extract_archive(tar_path: Path, dest_dir: Path) -> None:
    """Extract the verified archive safely into a fresh snapshot directory."""
    dest_dir.mkdir(parents=True, exist_ok=True)
    with tarfile.open(tar_path, 'r:') as archive:
        archive.extractall(dest_dir, filter='tar')


def build_cargo_command(config: RunConfig) -> list[str]:
    """Construct the offline locked Cargo build invocation."""
    cmd = ['cargo', 'build']
    extra = list(config.cargo_args)
    if '--locked' not in extra:
        cmd.append('--locked')
    if '--offline' not in extra:
        cmd.append('--offline')
    if config.profile == 'release':
        if '--release' not in extra and '-r' not in extra:
            cmd.append('--release')
    elif config.profile not in ('dev', 'debug'):
        cmd.extend(['--profile', config.profile])
    if config.bin_name is not None:
        cmd.extend(['--bin', config.bin_name])
    cmd.extend(extra)
    return cmd


def verify_compiled_binary(target_dir: Path, binary_relpath: str) -> tuple[Path, str]:
    """Verify the freshly compiled binary exists inside target_dir, is executable, and hash it."""
    target_root = target_dir.resolve()
    candidate = target_dir / binary_relpath
    if not candidate.exists():
        raise ParityRunnerError(
            f'compiled binary missing at {binary_relpath!r} inside {target_dir}'
        )
    resolved = candidate.resolve(strict=True)
    if not resolved.is_relative_to(target_root):
        raise ParityRunnerError(
            f'compiled binary {binary_relpath!r} resolves outside isolated target directory'
        )
    if not resolved.is_file() or not os.access(resolved, os.X_OK):
        raise ParityRunnerError(
            f'compiled binary {binary_relpath!r} is not an executable regular file'
        )
    return resolved, file_sha256(resolved)


def build_cargo_env(
    caller_env: Mapping[str, str],
    *,
    target_dir: Path,
    cargo_tmp: Path,
) -> dict[str, str]:
    """Build local Cargo environment with isolated target and temp directories."""
    build_env = dict(caller_env)
    build_env['CARGO_TARGET_DIR'] = str(target_dir)
    build_env['TMPDIR'] = str(cargo_tmp)
    return build_env


def build_oracle_env(
    caller_env: Mapping[str, str],
    *,
    snapshot_src: Path,
    oracle_home: Path,
    oracle_tmp: Path,
    python_exe: str,
    git_state: GitState,
    archive_sha256: str,
    binary_path: Path,
    binary_sha256: str,
    crate_relpath: str,
    bin_name: str | None,
    extra_binary_envs: Sequence[str],
) -> dict[str, str]:
    """Construct the constrained oracle environment using existing provenance variables only."""
    oracle_env: dict[str, str] = {
        'PATH': caller_env.get('PATH', os.defpath),
        'HOME': str(oracle_home),
        'TMPDIR': str(oracle_tmp),
        'PYTHONPATH': str(snapshot_src),
        'PYTHONDONTWRITEBYTECODE': '1',
        'TOFU_RUN_SERVER': '0',
        'TOFU_REMOTE_PYTHON': python_exe,
        'TOFU_REMOTE_SOURCE_SHA256': archive_sha256,
        'TOFU_REMOTE_BINARY_SHA256': binary_sha256,
    }
    ld_library_path = caller_env.get('LD_LIBRARY_PATH')
    if ld_library_path:
        oracle_env['LD_LIBRARY_PATH'] = ld_library_path

    # Only publish commit/tree provenance variables when the working tree was verified clean.
    # Oracles requiring `require_clean=True` therefore fail closed on `--allow-dirty` debug runs.
    if git_state.clean_tree:
        oracle_env['TOFU_REMOTE_SOURCE_COMMIT'] = git_state.commit_sha
        oracle_env['TOFU_REMOTE_SOURCE_TREE'] = git_state.tree_sha

    crate_tail = crate_relpath.rstrip('/').rsplit('/', 1)[-1]
    if bin_name == 'tofu-sql-authority' or crate_tail == 'tofu-sql-authority':
        oracle_env['TOFU_TEST_SQL_AUTHORITY_BIN'] = str(binary_path)
    if bin_name in ('tofu-engine', 'tofu-core-rs') or crate_tail == 'tofu-core-rs':
        oracle_env['TOFU_CORE_RS_BIN'] = str(binary_path)
    for var_name in extra_binary_envs:
        oracle_env[var_name] = str(binary_path)

    return oracle_env


def resolve_oracle_command(
    template: Sequence[str],
    *,
    binary_path: Path,
    binary_sha256: str,
    snapshot_src: Path,
    python_exe: str,
    oracle_tmp: Path,
) -> list[str]:
    """Substitute known explicit placeholders in oracle command argv tokens."""
    replacements = (
        ('{binary}', str(binary_path)),
        ('{binary_sha256}', binary_sha256),
        ('{snapshot}', str(snapshot_src)),
        ('{python}', python_exe),
        ('{tmpdir}', str(oracle_tmp)),
    )
    resolved: list[str] = []
    for token in template:
        updated = token
        for placeholder, value in replacements:
            if placeholder in updated:
                updated = updated.replace(placeholder, value)
        resolved.append(updated)
    return resolved


def _rmtree_work_root(root: Path) -> None:
    """Remove an isolated scratch tree even if an oracle left read-only entries."""
    def _onexc(func, path, exc):
        if isinstance(exc, PermissionError):
            target = Path(path)
            parent = target.parent
            try:
                if parent.exists():
                    os.chmod(parent, parent.stat().st_mode | 0o700)
                if target.exists():
                    os.chmod(target, target.stat().st_mode | 0o700)
                func(path)
                return
            except OSError:
                pass
        raise exc

    shutil.rmtree(root, onexc=_onexc)


def write_receipt(receipt: Mapping[str, object], receipt_path: Path | None) -> None:
    payload = json.dumps(receipt, indent=2, sort_keys=True, ensure_ascii=False) + '\n'
    if receipt_path is not None:
        receipt_path.parent.mkdir(parents=True, exist_ok=True)
        tmp_receipt = receipt_path.parent / f'.{receipt_path.name}.tmp.{os.getpid()}'
        try:
            tmp_receipt.write_text(payload, encoding='utf-8')
            os.replace(tmp_receipt, receipt_path)
        finally:
            if tmp_receipt.exists():
                tmp_receipt.unlink(missing_ok=True)
        print(f'local-rust-parity: receipt written to {receipt_path}', file=sys.stderr, flush=True)
    else:
        print(payload, end='', flush=True)


def run_parity(
    config: RunConfig,
    *,
    caller_env: Mapping[str, str] | None = None,
) -> tuple[int, dict[str, object]]:
    """Execute the full source-bound archive -> build -> hash -> oracle -> receipt pipeline."""
    started = time.monotonic()
    env_snapshot = dict(os.environ if caller_env is None else caller_env)
    repo_root, crate_relpath = resolve_repo_and_crate(config.repo, config.crate_dir)
    git_state = inspect_git_state(repo_root, allow_dirty=config.allow_dirty)

    if not git_state.clean_tree:
        print(
            'local-rust-parity: WARNING --allow-dirty enabled on a dirty working tree; '
            'exporting committed HEAD only (NON-CERTIFYING debug run)',
            file=sys.stderr,
            flush=True,
        )

    work_root = Path(tempfile.mkdtemp(prefix='tofu-local-rust-parity-'))
    tar_path = work_root / 'snapshot.tar'
    snapshot_src = work_root / 'src'
    target_dir = work_root / 'target'
    cargo_tmp = work_root / 'cargo-tmp'
    oracle_home = work_root / 'oracle-home'
    oracle_tmp = work_root / 'oracle-tmp'
    for directory in (snapshot_src, target_dir, cargo_tmp, oracle_home, oracle_tmp):
        directory.mkdir(parents=True, exist_ok=True)

    try:
        print(
            f'local-rust-parity: archiving HEAD commit={git_state.commit_sha} '
            f'tree={git_state.tree_sha} clean_tree={str(git_state.clean_tree).lower()}',
            file=sys.stderr,
            flush=True,
        )
        archive_sha256 = export_git_archive(repo_root, git_state.commit_sha, tar_path)
        print(
            f'local-rust-parity: archive sha256={archive_sha256}',
            file=sys.stderr,
            flush=True,
        )
        extract_archive(tar_path, snapshot_src)
        if not config.keep_temp:
            tar_path.unlink(missing_ok=True)

        crate_in_snapshot = snapshot_src if crate_relpath == '.' else snapshot_src / crate_relpath
        if not (crate_in_snapshot / 'Cargo.toml').is_file():
            raise ParityRunnerError(
                f'crate manifest not found in exported HEAD snapshot: {crate_relpath}/Cargo.toml'
            )

        cargo_cmd = build_cargo_command(config)
        print(
            f'local-rust-parity: building in {crate_relpath}: {shlex.join(cargo_cmd)}',
            file=sys.stderr,
            flush=True,
        )
        build_started = time.monotonic()
        try:
            build_proc = subprocess.run(
                cargo_cmd,
                cwd=crate_in_snapshot,
                env=build_cargo_env(env_snapshot, target_dir=target_dir, cargo_tmp=cargo_tmp),
                check=False,
            )
        except OSError as error:
            raise ParityRunnerError(f'failed to execute cargo build: {error}') from error
        build_elapsed = round(time.monotonic() - build_started, 3)

        if build_proc.returncode != 0:
            total_elapsed = round(time.monotonic() - started, 3)
            receipt: dict[str, object] = {
                'schema': RECEIPT_SCHEMA,
                'provenance_kind': PROVENANCE_KIND,
                'isolation_claim': ISOLATION_CLAIM,
                'commit_sha': git_state.commit_sha,
                'tree_sha': git_state.tree_sha,
                'archive_sha256': archive_sha256,
                'crate_dir': crate_relpath,
                'profile': config.profile,
                'binary_relpath': config.binary_relpath,
                'binary_sha256': None,
                'clean_tree': git_state.clean_tree,
                'cargo_command': cargo_cmd,
                'build_exit_code': build_proc.returncode,
                'command': list(config.oracle_cmd),
                'oracle_command_template': list(config.oracle_cmd),
                'exit_code': build_proc.returncode,
                'elapsed_seconds': total_elapsed,
                'build_elapsed_seconds': build_elapsed,
                'oracle_elapsed_seconds': 0.0,
                'temp_dir_retained': config.keep_temp,
            }
            if config.keep_temp:
                receipt['temp_dir'] = str(work_root)
            write_receipt(receipt, config.receipt_path)
            return build_proc.returncode, receipt

        binary_path, binary_sha256 = verify_compiled_binary(target_dir, config.binary_relpath)
        print(
            f'local-rust-parity: compiled {config.binary_relpath} sha256={binary_sha256}',
            file=sys.stderr,
            flush=True,
        )

        oracle_argv = resolve_oracle_command(
            config.oracle_cmd,
            binary_path=binary_path,
            binary_sha256=binary_sha256,
            snapshot_src=snapshot_src,
            python_exe=config.python_exe,
            oracle_tmp=oracle_tmp,
        )
        oracle_env = build_oracle_env(
            env_snapshot,
            snapshot_src=snapshot_src,
            oracle_home=oracle_home,
            oracle_tmp=oracle_tmp,
            python_exe=config.python_exe,
            git_state=git_state,
            archive_sha256=archive_sha256,
            binary_path=binary_path,
            binary_sha256=binary_sha256,
            crate_relpath=crate_relpath,
            bin_name=config.bin_name,
            extra_binary_envs=config.binary_envs,
        )
        print(
            f'local-rust-parity: running oracle: {shlex.join(oracle_argv)}',
            file=sys.stderr,
            flush=True,
        )
        oracle_started = time.monotonic()
        try:
            oracle_proc = subprocess.run(
                oracle_argv,
                cwd=snapshot_src,
                env=oracle_env,
                check=False,
            )
        except OSError as error:
            raise ParityRunnerError(f'failed to execute oracle command {oracle_argv[0]!r}: {error}') from error
        oracle_elapsed = round(time.monotonic() - oracle_started, 3)

        # Verify the compiled binary was not replaced or mutated during oracle execution.
        if not binary_path.is_file() or file_sha256(binary_path) != binary_sha256:
            raise ParityRunnerError(
                'compiled binary changed or disappeared during oracle execution'
            )

        total_elapsed = round(time.monotonic() - started, 3)
        receipt = {
            'schema': RECEIPT_SCHEMA,
            'provenance_kind': PROVENANCE_KIND,
            'isolation_claim': ISOLATION_CLAIM,
            'commit_sha': git_state.commit_sha,
            'tree_sha': git_state.tree_sha,
            'archive_sha256': archive_sha256,
            'crate_dir': crate_relpath,
            'profile': config.profile,
            'binary_relpath': config.binary_relpath,
            'binary_sha256': binary_sha256,
            'clean_tree': git_state.clean_tree,
            'cargo_command': cargo_cmd,
            'build_exit_code': 0,
            'command': oracle_argv,
            'oracle_command_template': list(config.oracle_cmd),
            'exit_code': oracle_proc.returncode,
            'elapsed_seconds': total_elapsed,
            'build_elapsed_seconds': build_elapsed,
            'oracle_elapsed_seconds': oracle_elapsed,
            'temp_dir_retained': config.keep_temp,
        }
        if config.keep_temp:
            receipt['temp_dir'] = str(work_root)
        write_receipt(receipt, config.receipt_path)
        return oracle_proc.returncode, receipt
    finally:
        if config.keep_temp:
            print(
                f'local-rust-parity: kept temp directory: {work_root}',
                file=sys.stderr,
                flush=True,
            )
        else:
            _rmtree_work_root(work_root)


def _handle_sigterm(_signum: int, _frame: object) -> None:
    raise KeyboardInterrupt('terminated by SIGTERM')


def main(argv: Sequence[str] | None = None) -> int:
    previous_sigterm = signal.getsignal(signal.SIGTERM)
    signal.signal(signal.SIGTERM, _handle_sigterm)
    try:
        config = parse_args(sys.argv[1:] if argv is None else argv)
        exit_code, _ = run_parity(config)
        return exit_code
    except ParityRunnerError as error:
        print(f'local-rust-parity: {error}', file=sys.stderr, flush=True)
        return REFUSAL_EXIT_CODE
    except KeyboardInterrupt:
        return 130
    finally:
        signal.signal(signal.SIGTERM, previous_sigterm)


if __name__ == '__main__':
    raise SystemExit(main())
