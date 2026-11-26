#!/usr/bin/env python3
"""Run ``cargo`` for a checkout on a Hope CPU node instead of the Tofu pod.

Responsibility: move Rust builds and tests off the production pod (its CPU
quota and local disk are shared with the server) while keeping their result
identical to a local run. The command snapshots the checkout as Git sees it
(tracked and untracked files, uncommitted edits included, ignored files
excluded) into one archive on DolphinFS, submits one CPU-only Hope job that
unpacks it on node-local disk and runs the same ``cargo`` arguments with the
same toolchain and registry, streams the job's output, and exits with cargo's
exit status. Contract and measurements: ``docs/RUST_BUILDS.md``.

Entry point (from any directory inside a checkout)::

    python3 scripts/remote_cargo.py -C packages/tofu-contracts test --offline

Dependencies: Git, ``tar``, ``zstd`` (installed on DolphinFS so the node runs
the same binary), the Hope CLI (``HOPE_BIN`` or ``hope`` on PATH, already
logged in: this command never logs in), ``HOPE_HOME_DIR``, the owner's Hope
queue policy (``lib.tools.hope_queue_policy``), and a toolchain and
``CARGO_HOME`` that this host can read.
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import os
import re
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path, PurePosixPath
from typing import NamedTuple

REPOSITORY = Path(__file__).resolve().parents[1]
if str(REPOSITORY) not in sys.path:
    sys.path.insert(0, str(REPOSITORY))

from lib.tools.hope_queue_policy import POLICY_ENV, load_policy, refusal  # noqa: E402

# A CPU queue in the cluster beside this host's DolphinFS pool (shxs/sh02): from
# omni_production (hlsc) a job wrote to the pool at about 0.3 MB/s and rustc
# took 5.4 min for 12 small crates (docs/RUST_BUILDS.md, "Queue").
QUEUE = 'root.shxs_training_cluster.hadoop-aipnlp.autoresearch_cpu'
# The image the compute patrol runs on (scripts/hope_patrol/submit.sh).
IMAGE = ('registry-offlinebiz.sankuai.com/custom_prod/com.sankuai.data.hadoop.gpu/aipnlp/'
         'training_python3.10_glibc2.35_cuda12.8_23e03877:1.0.0')
USERGROUP = 'hadoop-aipnlp'
# The remote container's request: one fixed job size on the Hope queue. It
# sizes the remote node, never local work (docs/RUST_BUILDS.md, "Job size").
WORKER_VCORES = 16
WORKER_MEMORY_MB = 65536
DOLPHINFS = '/mnt/dolphinfs/'
STATE_DIRECTORY = 'tofu-remote-cargo'
# Fixed node-local root inside the job's container: dependency artifacts in a
# seed stay fresh only when every job builds at the same absolute paths.
NODE_ROOT = '/tmp/tofu-remote-cargo'
# Cargo and rustc read these; a test run must see the caller's values.
FORWARDED_PREFIXES = ('CARGO_', 'RUST')
NOT_FORWARDED = frozenset({'CARGO_HOME', 'CARGO_TARGET_DIR', 'RUSTUP_HOME', 'RUSTUP_TOOLCHAIN',
                           'RUSTC', 'RUSTDOC', 'RUSTC_WRAPPER', 'RUSTC_WORKSPACE_WRAPPER'})
TERMINAL_STATES = frozenset({'FAILED', 'KILLED', 'FINISHED', 'SUCCEEDED', 'STOPPED', 'ERROR'})
# Liveness of the wait loop: how often the wrapper reads the job's log and
# asks Hope whether a job that never wrote its exit status has ended.
LOG_POLL_SECONDS = 2.0
STATUS_POLL_SECONDS = 30.0


class RemoteCargoError(RuntimeError):
    """A refusal before or around submission; the message says what to do."""


def git(checkout: Path, *args: str) -> str:
    return subprocess.run(['git', '-C', str(checkout), *args], check=True,
                          capture_output=True, text=True).stdout.strip()


def on_dolphinfs(path: str | Path) -> bool:
    return os.path.realpath(path).startswith(DOLPHINFS)


def snapshot_paths(checkout: Path) -> list[str]:
    """Paths Git sees in CHECKOUT now: tracked and untracked, minus ignored and deleted files."""
    listed = subprocess.run(['git', '-C', str(checkout), 'ls-files', '-co', '--exclude-standard', '-z'],
                            check=True, capture_output=True).stdout
    names = sorted({name for name in listed.decode('utf-8', 'surrogateescape').split('\0') if name})
    return [name for name in names
            if os.path.lexists(checkout / name)
            and (os.path.islink(checkout / name) or not os.path.isdir(checkout / name))]


def pack(root: Path, names: list[str], destination: Path, zstd: str) -> None:
    """Write NAMES under ROOT as one zstd tar at DESTINATION, published by rename."""
    temporary = destination.with_name(f'.{destination.name}.{os.getpid()}.tmp')
    listing = b''.join(name.encode('utf-8', 'surrogateescape') + b'\0' for name in names)
    try:
        with temporary.open('wb') as output:
            tar = subprocess.Popen(['tar', '--null', '--no-recursion', '-T', '-', '-cf', '-'],
                                   cwd=root, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
            compress = subprocess.Popen([zstd, '-1', '-T0', '-q', '-c'], stdin=tar.stdout, stdout=output)
            tar.stdout.close()
            tar.stdin.write(listing)
            tar.stdin.close()
            if compress.wait() != 0 or tar.wait() != 0:
                raise RemoteCargoError(f'packing {root} into {destination} failed')
        os.replace(temporary, destination)
    finally:
        temporary.unlink(missing_ok=True)


def pack_commit(checkout: Path, commit: str, destination: Path, zstd: str) -> None:
    """Archive immutable Git inputs, not a mutable working directory."""
    with destination.open('wb') as output:
        with subprocess.Popen(['git', 'archive', '--format=tar', commit],
                              cwd=checkout, stdout=subprocess.PIPE) as archive:
            try:
                packed = subprocess.run([zstd, '-1', '-T0', '-q', '-c'],
                                        stdin=archive.stdout, stdout=output)
            finally:
                archive.stdout.close()
            if archive.wait() != 0 or packed.returncode != 0:
                raise RemoteCargoError(f'packing clean source {commit} failed')


def tree_names(root: Path, *subdirectories: str) -> list[str]:
    """Every file and symlink below ROOT/SUBDIRECTORIES, relative to ROOT."""
    names = []
    for subdirectory in subdirectories:
        for directory, dirnames, filenames in os.walk(root / subdirectory):
            relative = os.path.relpath(directory, root)
            names += [os.path.join(relative, name) for name in filenames]
            names += [os.path.join(relative, name) for name in dirnames
                      if os.path.islink(os.path.join(directory, name))]
    return sorted(names)


def listing_digest(root: Path, names: list[str]) -> str:
    digest = hashlib.sha256()
    for name in names:
        info = os.lstat(root / name)
        digest.update(f'{name}\0{info.st_size}\0{info.st_mtime_ns}\0'.encode('utf-8', 'surrogateescape'))
    return digest.hexdigest()[:16]


def ensure_pack(packs: Path, kind: str, root: Path, names: list[str], key: str, zstd: str) -> Path:
    """The shared pack KIND--KEY, built from ROOT on first use; older KIND packs are removed."""
    destination = packs / f'{kind}--{key}.tar.zst'
    if not destination.exists():
        packs.mkdir(parents=True, exist_ok=True)
        pack(root, names, destination, zstd)
        for older in packs.glob(f'{kind}--*.tar.zst'):
            if older != destination:
                older.unlink(missing_ok=True)
    return destination


def forwarded_environment(environment: dict[str, str]) -> dict[str, str]:
    return {key: value for key, value in sorted(environment.items())
            if key.startswith(FORWARDED_PREFIXES) and key not in NOT_FORWARDED}


def toolchain(crate: Path, environment: dict[str, str]) -> tuple[Path, str]:
    """(sysroot, version) of the toolchain ``cargo`` would use in CRATE (rustup overrides included)."""
    def rustc(*args: str) -> str:
        return subprocess.run(['rustc', *args], cwd=crate, env=environment, check=True,
                              capture_output=True, text=True).stdout.strip()
    return Path(rustc('--print', 'sysroot')), rustc('-vV')


def lockfile(crate: Path, checkout: Path) -> Path | None:
    for directory in (crate, *crate.parents):
        if (directory / 'Cargo.lock').is_file():
            return directory / 'Cargo.lock'
        if directory == checkout:
            break
    return None


def seed_identity(rel: str, cargo_args: list[str], crate: Path, checkout: Path,
                  toolchain_key: str, forwarded: dict[str, str]) -> tuple[str, str]:
    """(family, key) of the shared dependency seed for this build.

    The family names one crate directory, cargo subcommand and profile; the
    key also covers what invalidates dependency artifacts: the lockfile, the
    toolchain and the forwarded Cargo/Rust environment.
    """
    subcommand = next((arg for arg in cargo_args if not arg.startswith('-')), 'build')
    profile = 'release' if '--release' in cargo_args or '-r' in cargo_args else 'dev'
    slug = re.sub(r'[^A-Za-z0-9_.-]+', '_', rel.strip('/')) or 'root'
    family = re.sub(r'[^A-Za-z0-9_.-]+', '_', f'{slug}--{subcommand}--{profile}')
    lock = lockfile(crate, checkout)
    digest = hashlib.sha256()
    digest.update(lock.read_bytes() if lock else b'no-lockfile')
    digest.update(toolchain_key.encode())
    digest.update(json.dumps(forwarded, sort_keys=True).encode())
    return family, digest.hexdigest()[:16]


class PostBuild(NamedTuple):
    binary: str
    runner: str


def post_build_path(value: str) -> str:
    """Accept only normalized, relative file paths for the post-build contract."""
    path = PurePosixPath(value)
    if (path.is_absolute() or not path.parts or '..' in path.parts
            or value != str(path) or any(c in value for c in '\n\r\0')):
        raise argparse.ArgumentTypeError('expected a normalized relative file path')
    return value


def file_sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open('rb') as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b''):
            digest.update(chunk)
    return digest.hexdigest()


def post_build_steps(post_build: PostBuild, source_sha256: str, python: Path, *,
                     source_commit: str, source_tree: str) -> tuple[str, str, str]:
    q = shlex.quote
    verify_source = f'''cp "$J/src.tar.zst" "$W/src.tar.zst" || finish 125
if ! echo {q(source_sha256 + '  src.tar.zst')} | (cd "$W" && sha256sum -c -); then
  echo "remote-cargo: source snapshot SHA-256 mismatch"; finish 125
fi
'''
    prepare_binary = f'''BIN="$W/target"/{q(post_build.binary)}
if [ "$(realpath -m -- "$BIN")" != "$BIN" ] || ! rm -f -- "$BIN"; then
  echo "remote-cargo: cannot clear the selected executable inside target"; finish 125
fi
'''
    run_oracle = f'''if [ "$RC" = 0 ]; then
  RUNNER="$W/src"/{q(post_build.runner)}
  if [ "$(realpath -e -- "$BIN")" != "$BIN" ] || [ ! -f "$BIN" ] || [ ! -x "$BIN" ] ||
     [ "$(realpath -e -- "$RUNNER")" != "$RUNNER" ] || [ ! -f "$RUNNER" ]; then
    echo "remote-cargo: missing fresh executable or regular snapshot runner"; finish 125
  fi
  echo "remote-cargo: source snapshot sha256={source_sha256}"
  if [ -n {q(source_commit)} ]; then
    echo "remote-cargo: clean source commit={source_commit} tree={source_tree}"
  fi
  BINARY_SUM=$(sha256sum < "$BIN") || finish 125
  BINARY_SHA=${{BINARY_SUM%% *}}
  echo "remote-cargo: binary sha256=$BINARY_SHA path=$BIN"
  mkdir -p "$W/oracle-home" "$W/oracle-tmp" || finish 125
  (cd "$W/src" && env -i PATH="$PATH" HOME="$W/oracle-home" TMPDIR="$W/oracle-tmp" \\
    PYTHONPATH="$W/src" PYTHONDONTWRITEBYTECODE=1 TOFU_REMOTE_PYTHON={q(str(python))} \\
    TOFU_REMOTE_SOURCE_COMMIT={q(source_commit)} TOFU_REMOTE_SOURCE_TREE={q(source_tree)} \\
    TOFU_REMOTE_SOURCE_SHA256={q(source_sha256)} TOFU_REMOTE_BINARY_SHA256="$BINARY_SHA" \\
    sh "$RUNNER" "$BIN")
  RC=$?
  echo "remote-cargo: post-build runner exited $RC"
fi
'''
    return verify_source, prepare_binary, run_oracle


def job_script(*, job_directory: Path, rel: str, cargo_args: list[str], toolchain_pack: Path,
               registry_pack: Path, zstd: str, forwarded: dict[str, str], seeds: Path,
               family: str, key: str, post_build: PostBuild | None = None,
               source_sha256: str = '', python: Path = Path('python3'),
               source_commit: str = '', source_tree: str = '') -> str:
    q = shlex.quote
    exports = '\n'.join(f'export {name}={q(value)}' for name, value in forwarded.items())
    shown = ' '.join(q(arg) for arg in cargo_args)
    archive = '"$J/src.tar.zst"'
    verify_source = prepare_binary = run_oracle = ''
    if post_build:
        archive = '"$W/src.tar.zst"'
        verify_source, prepare_binary, run_oracle = post_build_steps(
            post_build, source_sha256, python, source_commit=source_commit, source_tree=source_tree)
    return f'''#!/bin/sh
# Generated by scripts/remote_cargo.py; runs on a Hope CPU node.
J={q(str(job_directory))}
exec >>"$J/log" 2>&1
W={NODE_ROOT}
Z={q(zstd)}
SEEDS={q(str(seeds))}
FAMILY={q(family)}
KEY={q(key)}
finish() {{ echo "$1 $(wc -c <"$J/log")" >"$J/rc.tmp" && mv "$J/rc.tmp" "$J/rc"; exit 0; }}
unpack() {{ mkdir -p "$2" && "$Z" -dcq "$1" | tar -xf - -C "$2" $3; }}
MANIFEST="$W/target/.tofu-sources.sha256"
PATHS="$W/target/.tofu-sources.paths"
# The snapshot always unpacks with extraction-time mtimes, so cargo would treat
# every workspace crate as changed. A seed that recorded the source contents it
# was built from lets each unchanged file (and every directory whose entries are
# unchanged) keep an mtime older than the seed's artifacts: cargo then rebuilds
# exactly the units whose inputs differ, which is stricter than the mtime order
# a local build trusts.
reuse_seeded_sources() {{
  [ -f "$MANIFEST" ] && [ -f "$PATHS" ] || return 0
  (cd "$W/src" && find . -type f -o -type l) | LC_ALL=C sort > "$W/now.paths"
  if cmp -s "$W/now.paths" "$PATHS"; then
    find "$W/src" -type d -print | while IFS= read -r d; do touch -h -t 200001010000 "$d"; done
  fi
  (cd "$W/src" && sha256sum -c "$MANIFEST" 2>/dev/null) > "$W/checked"
  OK=$(grep -c ': OK$' "$W/checked")
  grep ': OK$' "$W/checked" | sed 's/: OK$//' |
    while IFS= read -r f; do
      case "$f" in '\\'*) continue ;; esac
      touch -h -t 200001010000 "$W/src/$f"
    done
  echo "remote-cargo: $OK of $(wc -l < "$W/now.paths") snapshot files match the seed"
}}
echo "remote-cargo: host=$(hostname) cpus=$(nproc) started $(date '+%F %T %Z')"
rm -rf "$W" && mkdir -p "$W/target" || finish 125
{verify_source}unpack {archive} "$W/src" -m || finish 125
unpack {q(str(toolchain_pack))} "$W/toolchain" || finish 125
unpack {q(str(registry_pack))} "$W/cargo-home" || finish 125
SEEDED_MANIFEST=0
SEED=$(ls -t "$SEEDS/$FAMILY"--*.tar.zst 2>/dev/null | head -n 1)
if [ -n "$SEED" ]; then
  if unpack "$SEED" "$W/target"; then
    echo "remote-cargo: seeded from $(basename "$SEED")"
    [ -f "$MANIFEST" ] && SEEDED_MANIFEST=1
  else rm -rf "$W/target" && mkdir -p "$W/target"; echo "remote-cargo: seed unreadable, building cold"; fi
fi
reuse_seeded_sources
echo "remote-cargo: unpacked at $(date '+%F %T %Z')"
export CARGO_HOME="$W/cargo-home"
export RUSTC="$W/toolchain/bin/rustc"
export RUSTDOC="$W/toolchain/bin/rustdoc"
export CARGO_TARGET_DIR="$W/target"
export PATH="$W/toolchain/bin:$PATH"
{exports}
{prepare_binary}cd "$W/src"/{q(rel)} || finish 125
echo {q('remote-cargo: cargo ' + shown)}
"$W/toolchain/bin/cargo" {shown}
RC=$?
echo "remote-cargo: cargo exited $RC at $(date '+%F %T %Z')"
if [ "$RC" = 0 ]; then
  (cd "$W/src" && find . -type f -o -type l | LC_ALL=C sort > "$PATHS") &&
    (cd "$W/src" && xargs -r -d '\n' sha256sum < "$PATHS" > "$MANIFEST.new") &&
    mv "$MANIFEST.new" "$MANIFEST" &&
    echo "remote-cargo: recorded $(wc -l < "$PATHS") source hashes for the seed"
fi
if [ "$RC" = 0 ] && {{ [ ! -f "$SEEDS/$FAMILY--$KEY.tar.zst" ] || [ "$SEEDED_MANIFEST" = 0 ]; }}; then
  TMP="$SEEDS/.$FAMILY--$KEY.$$.tmp"
  if mkdir -p "$SEEDS" && tar -cf - -C "$W/target" --exclude=incremental . | "$Z" -1 -T0 -q -o "$TMP" &&
     mv "$TMP" "$SEEDS/$FAMILY--$KEY.tar.zst"; then
    for old in "$SEEDS/$FAMILY"--*.tar.zst; do [ "$old" = "$SEEDS/$FAMILY--$KEY.tar.zst" ] || rm -f "$old"; done
    echo "remote-cargo: published seed $FAMILY--$KEY"
  fi
  rm -f "$TMP"
fi
{run_oracle}finish "$RC"
'''


def hope_config(name: str) -> str:
    return f'''[base]
type = ml-easy-job

[resource]
usergroup = {USERGROUP}
queue = {QUEUE}

[roles]
workers = 1
worker.memory = {WORKER_MEMORY_MB}
worker.vcore = {WORKER_VCORES}
worker.script = sh job.sh

[am]
am.memory = 2048
am.vcore = 1

[docker]
afo.docker.image.name = {IMAGE}

[data]
afo.data.prefetch = false

[failover]
afo.app.support.engine.failover = false
afo.role.worker.task.attempt.max.retry = 0

[others]
afo.app.name = {name}
afo.dolphinfs.otherusers = hadoop-nlp-sh02,hadoop-aipnlp
afo.use.hdfs.fuse = false
'''


def hope_issues(environment: dict[str, str]) -> list[str]:
    issues = []
    if not (environment.get('HOPE_BIN', '').strip()
            or shutil.which('hope', path=environment.get('PATH'))):
        issues.append('the Hope CLI is not on PATH and HOPE_BIN is unset')
    home = environment.get('HOPE_HOME_DIR', '')
    if not home or not Path(home, '.hope', '.token').is_file():
        issues.append('no Hope token under $HOPE_HOME_DIR/.hope: the owner must run '
                      '`hope login`; this command never logs in')
    return issues


def hope_cli(environment: dict[str, str]) -> str:
    issues = hope_issues(environment)
    if issues:
        raise RemoteCargoError(issues[0])
    return (environment.get('HOPE_BIN', '').strip()
            or shutil.which('hope', path=environment.get('PATH')))


def remote_prerequisites(common: Path, environment: dict[str, str]) -> list[str]:
    """Everything this host lacks for a Hope job; empty when the remote path can run."""
    missing = hope_issues(environment)
    if not on_dolphinfs(common):
        missing.append(f'{common} is not on DolphinFS, so a Hope node cannot read the job')
    zstd = shutil.which('zstd', path=environment.get('PATH'))
    if not zstd or not on_dolphinfs(zstd):
        missing.append(f'zstd ({zstd or "not on PATH"}) must be installed on DolphinFS '
                       'so the Hope node runs the same binary')
    return missing


def submit(hope: str, stage: Path, environment: dict[str, str]) -> str:
    result = subprocess.run([hope, 'run', 'job.hope', f'--usergroup={USERGROUP}'], cwd=stage,
                            env=environment, capture_output=True, text=True)
    output = result.stdout + result.stderr
    match = re.findall(r'run_id\D*(\d+)', output)
    if result.returncode != 0 or not match:
        raise RemoteCargoError(f'hope run failed (exit {result.returncode}):\n{output[-4000:]}')
    return match[-1]


def job_state(hope: str, run_id: str, environment: dict[str, str]) -> str:
    result = subprocess.run([hope, 'status', f'--runid={run_id}', '--json'], env=environment,
                            capture_output=True, text=True)
    states = re.findall(r'"state"\s*:\s*"([A-Za-z_]+)"', result.stdout)
    return states[0].upper() if states else ''


def retire_abandoned(jobs: Path) -> None:
    """Remove job directories whose wrapper on this host has exited (a killed run)."""
    host = socket.gethostname()
    for job in jobs.glob('*') if jobs.is_dir() else ():
        try:
            owner_host, owner_pid = (job / 'wrapper').read_text().split()
        except (OSError, ValueError):
            continue
        if owner_host != host:
            continue
        try:
            os.kill(int(owner_pid), 0)
        except ProcessLookupError:
            shutil.rmtree(job, ignore_errors=True)
        except PermissionError:
            continue


def wait_for(job: Path, hope: str, run_id: str, environment: dict[str, str], out) -> int:
    offset = 0
    last_status = time.monotonic()
    log = job / 'log'

    def drain() -> None:
        nonlocal offset
        if not log.exists():
            return
        with log.open('rb') as handle:
            handle.seek(offset)
            chunk = handle.read()
        offset += len(chunk)
        out.write(chunk.decode('utf-8', 'replace'))
        out.flush()

    while True:
        drain()
        rc = job / 'rc'
        if rc.exists():
            # The rename that publishes rc can reach this DolphinFS client before
            # the log's last bytes do; rc names the final log size to wait for.
            status, size = (rc.read_text().split() + ['125', '0'])[:2]
            while offset < int(size):
                time.sleep(LOG_POLL_SECONDS)
                drain()
            return int(status)
        if time.monotonic() - last_status >= STATUS_POLL_SECONDS:
            last_status = time.monotonic()
            state = job_state(hope, run_id, environment)
            if state in TERMINAL_STATES:
                time.sleep(LOG_POLL_SECONDS)
                if not rc.exists():
                    drain()
                    raise RemoteCargoError(f'Hope run {run_id} ended ({state}) without an exit status; '
                                           f'see `hope status --runid={run_id} --json`')
        time.sleep(LOG_POLL_SECONDS)


def run(directory: Path, cargo_args: list[str], environment: dict[str, str], out=sys.stdout, *,
        post_build: PostBuild | None = None, clean_source: bool = False) -> int:
    crate = directory.resolve()
    checkout = Path(git(crate, 'rev-parse', '--show-toplevel'))
    common = Path(git(crate, 'rev-parse', '--path-format=absolute', '--git-common-dir'))
    commit = tree = ''
    if clean_source:
        if not post_build or git(checkout, 'status', '--porcelain=v1', '--untracked-files=all'):
            raise RemoteCargoError('--clean-source requires --after-build and a clean checkout')
        commit = git(checkout, 'rev-parse', 'HEAD')
        tree = git(checkout, 'rev-parse', f'{commit}^{{tree}}')
    blocked = refusal([QUEUE], project=str(common.parent),
                      policy=load_policy(environment.get(POLICY_ENV, '')))
    if blocked:
        raise RemoteCargoError(blocked['error'])
    missing = remote_prerequisites(common, environment)
    if missing:
        raise RemoteCargoError(
            'remote cargo is unavailable on this host:\n  - ' + '\n  - '.join(missing)
            + '\nNo cargo command ran. Off the production pod, the only fallback is a direct '
              'local run in one crate directory, recorded as a local run with its risk '
              '(docs/RUST_BUILDS.md, "When remote builds are unavailable").')
    zstd = os.path.realpath(shutil.which('zstd', path=environment.get('PATH')))
    hope = hope_cli(environment)
    sysroot, version = toolchain(crate, environment)
    cargo_home = Path(environment.get('CARGO_HOME') or Path.home() / '.cargo')
    rel = os.path.relpath(crate, checkout)
    forwarded = forwarded_environment(environment)
    state = common / STATE_DIRECTORY
    jobs = state / 'jobs'
    retire_abandoned(jobs)
    job = jobs / f'{time.strftime("%Y%m%d-%H%M%S")}-{uuid.uuid4().hex[:8]}'
    job.mkdir(parents=True)
    run_id = ''
    stage = Path(tempfile.mkdtemp(prefix='remote-cargo-'))
    try:
        (job / 'wrapper').write_text(f'{socket.gethostname()} {os.getpid()}')
        started = time.monotonic()
        names = git(checkout, 'ls-tree', '-r', '--name-only', commit).splitlines() if commit else snapshot_paths(checkout)
        if post_build and post_build.runner not in names:
            raise RemoteCargoError('post-build runner must be included in the checkout snapshot')
        if commit:
            pack_commit(checkout, commit, job / 'src.tar.zst', zstd)
        else:
            pack(checkout, names, job / 'src.tar.zst', zstd)
        source_sha256 = file_sha256(job / 'src.tar.zst') if post_build else ''
        toolchain_names = [name for name in tree_names(sysroot, '.') if not name.startswith('share/doc/')]
        toolchain_key = hashlib.sha256(f'{sysroot}\0{version}'.encode()).hexdigest()[:16]
        toolchain_pack = ensure_pack(state / 'packs', 'toolchain', sysroot, toolchain_names, toolchain_key, zstd)
        registry_names = tree_names(cargo_home, 'registry/index', 'registry/cache')
        registry_names += [name for name in ('config.toml', 'config') if (cargo_home / name).is_file()]
        registry_pack = ensure_pack(state / 'packs', 'registry', cargo_home, registry_names,
                                    listing_digest(cargo_home, registry_names), zstd)
        family, key = seed_identity(rel, cargo_args, crate, checkout, toolchain_key, forwarded)
        out.write(f'remote-cargo: snapshot of {len(names)} files '
                  f'({(job / "src.tar.zst").stat().st_size >> 20} MiB) and packs ready in '
                  f'{time.monotonic() - started:.1f}s; submitting to {QUEUE}\n')
        out.flush()
        (stage / 'job.sh').write_text(job_script(
            job_directory=job, rel=rel, cargo_args=cargo_args, toolchain_pack=toolchain_pack,
            registry_pack=registry_pack, zstd=zstd, forwarded=forwarded, seeds=state / 'seeds',
            family=family, key=key, post_build=post_build, source_sha256=source_sha256,
            python=common.parent / '.venv/bin/python3', source_commit=commit, source_tree=tree))
        (stage / 'job.hope').write_text(hope_config(f'tofu-remote-cargo-{family}'[:120]))
        run_id = submit(hope, stage, environment)
        out.write(f'remote-cargo: Hope run_id={run_id}\n')
        out.flush()
        return wait_for(job, hope, run_id, environment, out)
    except BaseException:
        if run_id and not (job / 'rc').exists():
            stop(hope, stage, run_id, environment, out)
        raise
    finally:
        shutil.rmtree(job, ignore_errors=True)
        shutil.rmtree(stage, ignore_errors=True)


def stop(hope: str, stage: Path, run_id: str, environment: dict[str, str], out) -> None:
    """Stop this command's own job; the CLI needs the submitted conf even with --runid."""
    result = subprocess.run([hope, 'stop', 'job.hope', f'--runid={run_id}'], cwd=stage,
                            env=environment, capture_output=True, text=True)
    verdict = 'stopped' if result.returncode == 0 else f'could not stop (exit {result.returncode})'
    out.write(f'remote-cargo: {verdict} Hope run {run_id}\n')


def _interrupt(_signum, _frame):
    raise KeyboardInterrupt


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description='Run cargo for this checkout on a Hope CPU node (docs/RUST_BUILDS.md).',
        usage='remote_cargo.py [-C DIR] [--after-build BINARY RUNNER] <cargo arguments>')
    parser.add_argument('-C', dest='directory', type=Path, default=Path.cwd(),
                        help='crate directory to run cargo in (default: current directory)')
    parser.add_argument('--after-build', nargs=2, metavar=('BINARY', 'RUNNER'), type=post_build_path,
                        help='after cargo build, run snapshot shell script RUNNER with fresh target-relative BINARY')
    parser.add_argument('--clean-source', action='store_true',
                        help='require a clean checkout and archive its immutable HEAD for --after-build')
    args, cargo_args = parser.parse_known_args(argv)
    post_build = PostBuild(*args.after_build) if args.after_build else None
    if cargo_args[:1] == ['--']:
        cargo_args = cargo_args[1:]
    if not cargo_args:
        parser.error('give the cargo arguments, e.g. `test --offline`')
    if post_build and cargo_args[0] != 'build':
        parser.error('--after-build requires the cargo build subcommand')
    signal.signal(signal.SIGTERM, _interrupt)
    try:
        return run(args.directory, cargo_args, dict(os.environ), post_build=post_build,
                   clean_source=args.clean_source)
    except RemoteCargoError as error:
        print(f'remote-cargo: {error}', file=sys.stderr)
        return 125
    except KeyboardInterrupt:
        return 130


if __name__ == '__main__':
    with contextlib.suppress(BrokenPipeError):
        raise SystemExit(main())
