"""Choose fast local storage for runtime/build/index caches and task checkouts."""
from __future__ import annotations

from collections.abc import Callable, Mapping, MutableMapping
from dataclasses import asdict, dataclass
from functools import lru_cache
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

_REAL_WHICH, _REAL_RUN = shutil.which, subprocess.run
PURPOSE_RUNTIME, PURPOSE_NATIVE_BUILD = 'runtime-replica', 'native-build'
PURPOSE_WORKSPACES, PURPOSE_LANES = 'task-workspaces', 'agent-lanes'
PURPOSE_INDEXES, PURPOSE_NATIVE_AUTHORITY = 'reconstructible-indexes', 'native-authority'
MODE_KNOBS = {PURPOSE_RUNTIME: 'TOFU_RUNTIME_REPLICA', PURPOSE_NATIVE_BUILD: 'TOFU_RUNTIME_REPLICA',
              PURPOSE_INDEXES: 'TOFU_INDEX_FASTPATH', PURPOSE_NATIVE_AUTHORITY: 'TOFU_DB_FASTPATH'}
DEFAULT_MODES = {PURPOSE_RUNTIME: 'auto', PURPOSE_NATIVE_BUILD: 'auto', PURPOSE_WORKSPACES: 'on',
                 PURPOSE_LANES: 'on', PURPOSE_INDEXES: 'auto', PURPOSE_NATIVE_AUTHORITY: 'auto'}
_ROOT_LEAVES = {PURPOSE_RUNTIME: 'runtime-replicas', PURPOSE_NATIVE_BUILD: 'native-builds', PURPOSE_WORKSPACES: 'workspaces',
                PURPOSE_LANES: 'lanes', PURPOSE_INDEXES: 'indexes', PURPOSE_NATIVE_AUTHORITY: 'native-authority'}
_DURABLE_PURPOSES = frozenset({PURPOSE_WORKSPACES, PURPOSE_LANES, PURPOSE_NATIVE_AUTHORITY})
_UNRECONSTRUCTIBLE_PURPOSES = frozenset({PURPOSE_NATIVE_AUTHORITY})
_TEMPORARY_DISK_PURPOSES = frozenset(_ROOT_LEAVES) - _UNRECONSTRUCTIBLE_PURPOSES
MIN_SPEEDUP, SLOW_LOOKUP_US, _LATENCY_SAMPLES = 3.0, 50.0, 24
_OFF_VALUES = frozenset({'0', 'false', 'no', 'off', 'disabled'})
_ON_VALUES = frozenset({'1', 'true', 'yes', 'on', 'enabled', 'force'})
_NETWORK_FILESYSTEMS = frozenset({'9p', 'afs', 'beegfs', 'bgfuse', 'ceph', 'cifs', 'davfs', 'davfs2', 'gfs2', 'glusterfs',
                                  'gpfs', 'lustre', 'ncpfs', 'nfs', 'nfs4', 'ocfs2', 'smb', 'smb2', 'smb3', 'sshfs'})
_NETWORK_FUSE_PREFIXES = ('fuse.beegfs', 'fuse.bgfuse', 'fuse.ceph', 'fuse.glusterfs', 'fuse.sshfs')
_LOCAL_BLOCK_FILESYSTEMS = frozenset({'apfs', 'bcachefs', 'btrfs', 'exfat', 'ext2', 'ext3', 'ext4', 'f2fs', 'hfs', 'hfsplus',
                                      'jfs', 'nilfs2', 'ntfs', 'ntfs3', 'reiserfs', 'ufs', 'vfat', 'xfs', 'zfs'})
_MEMORY_FILESYSTEMS = frozenset({'ramfs', 'tmpfs'})
_OVERLAY_FILESYSTEMS = frozenset({'aufs', 'overlay', 'overlayfs'})
REMOTE_CLASSES, LOCAL_CLASSES = frozenset({'network-filesystem', 'userspace-filesystem'}), frozenset({'local-block', 'container-overlay'})
_INDEX_ENV_KEYS = ('TOFU_INDEX_FASTPATH', 'TOFU_LOCAL_DIR', 'XDG_CACHE_HOME', 'HOME', 'XDG_RUNTIME_DIR')
_ERRORS = {'ValueError': ValueError, 'PermissionError': PermissionError, 'FileNotFoundError': FileNotFoundError,
           'OSError': OSError, 'KeyError': KeyError, 'RuntimeError': RuntimeError}


def _rcall(op: str, payload: dict | None = None):
    try:
        from serverctl_pkg._rust_bridge import call
        return call(op, payload)
    except ImportError:
        t = Path(__file__).resolve().parents[1] / 'packages/tofu-runtime-ops/target'
        cli = _REAL_WHICH('tofu-runtime-ops-cli') or next(
            (str(c) for c in (t / 'release/tofu-runtime-ops-cli', t / 'debug/tofu-runtime-ops-cli') if c.is_file() and os.access(c, os.X_OK)), None)
        if not cli:
            raise RuntimeError('Rust tofu-runtime-ops-cli binary not found')
        proc = _REAL_RUN([cli, op], input=json.dumps(payload or {}), capture_output=True, text=True, check=False)
        if proc.returncode != 0:
            try:
                err = json.loads(proc.stderr.strip().splitlines()[-1])
                raise _ERRORS.get(err.get('error_type', ''), RuntimeError)(err.get('error', proc.stderr))
            except (IndexError, ValueError):
                raise RuntimeError(proc.stderr.strip() or f'{op} failed') from None
        return json.loads(proc.stdout)


@dataclass(frozen=True, slots=True)
class Volume:
    filesystem_type: str = 'unknown'
    mount_point: str = ''
    storage_class: str = 'unknown'
    persistence: str = 'unknown'
    executable: bool = True
    device: str = ''
    @classmethod
    def _from(cls, d: dict) -> Volume:
        return cls(d['filesystem_type'], d['mount_point'], d['storage_class'], d['persistence'], bool(d['executable']), d['device'])


@dataclass(frozen=True, slots=True)
class Placement:
    selected: bool
    purpose: str
    mode: str
    reason: str
    root: str = ''
    source: Volume = Volume()
    target: Volume = Volume()
    source_latency_us: float | None = None
    target_latency_us: float | None = None
    free_bytes: int | None = None
    as_status = lambda self: _rcall('serverctl_lp_as_status', asdict(self))
    @classmethod
    def _from(cls, d: dict) -> Placement:
        return cls(bool(d['selected']), d['purpose'], d['mode'], d['reason'], d.get('root', ''), Volume._from(d['source']),
                   Volume._from(d['target']), d.get('source_latency_us'), d.get('target_latency_us'), d.get('free_bytes'))


_user_id = lambda: int(fn()) if (fn := getattr(os, 'getuid', None)) is not None else 0
source_timestamp_is_stable = lambda mtime_ns, ctime_ns, *, now_ns=None: bool(_rcall('serverctl_lp_source_timestamp_is_stable', {'mtime_ns': int(mtime_ns), 'ctime_ns': int(ctime_ns), 'now_ns': now_ns}))
classify_filesystem = lambda fs: str(_rcall('serverctl_lp_classify_filesystem', {'filesystem_type': str(fs)}))
read_mountinfo = lambda: str(_rcall('serverctl_lp_read_mountinfo', {}))
temporary_root = lambda: _resolved('/tmp' if os.name == 'posix' else tempfile.gettempdir())
measure_lookup_latency = lambda directory, *, samples=_LATENCY_SAMPLES: _rcall('serverctl_lp_measure_lookup_latency', {'directory': os.fspath(directory), 'samples': int(samples)})
workspace_namespace = lambda data_root: str(_rcall('serverctl_lp_workspace_namespace', {'data_root': os.fspath(data_root)}))
local_workspace_roots = lambda data_root, environ=None: [r / workspace_namespace(data_root) for r in candidate_roots(PURPOSE_WORKSPACES, environ)]
ensure_private_directory = lambda path: _rcall('serverctl_lp_ensure_private_directory', {'path': os.fspath(path), 'uid': _user_id()})
reserve_bytes = lambda total_bytes: int(_rcall('serverctl_lp_reserve_bytes', {'total_bytes': int(total_bytes)}))
age_cleaned = lambda path, *, tmpfiles_text=None, cron_cleaners=None: bool(_rcall('serverctl_lp_age_cleaned', {
    'path': os.fspath(path), 'temporary_root': temporary_root(), 'tmpfiles_text': tmpfiles_text,
    'cron_cleaners': list(cron_cleaners) if cron_cleaners is not None else None, 'platform': sys.platform}))
scratch_disk = lambda *, mountinfo_text=None: _rcall('serverctl_lp_scratch_disk', {
    'temporary_root': (r := temporary_root()), 'mountinfo_text': mountinfo_text, 'age_cleaned': age_cleaned(r)})


def _resolved(path: str | os.PathLike[str]) -> str:
    try:
        return str(Path(path).expanduser().resolve(strict=False))
    except (OSError, RuntimeError):
        return os.path.abspath(os.fspath(path))


def _nearest_existing(path: Path) -> Path:
    while not path.exists() and path.parent != path:
        path = path.parent
    return path


def ephemeral_roots(environ: Mapping[str, str]) -> list[str]:
    roots = list(dict.fromkeys([temporary_root(), _resolved(tempfile.gettempdir())]))
    if rt := str(environ.get('XDG_RUNTIME_DIR', '') or '').strip():
        roots.append(_resolved(rt))
    return roots


def describe_volume(path: str | os.PathLike[str], *, mountinfo_text: str | None = None, environ: Mapping[str, str] | None = None) -> Volume:
    return Volume._from(_rcall('serverctl_lp_describe_volume', {
        'path': os.fspath(path), 'mountinfo_text': mountinfo_text, 'ephemeral_roots': ephemeral_roots(os.environ if environ is None else environ)}))


def placement_mode(purpose: str, environ: Mapping[str, str] | None = None) -> str:
    if purpose not in MODE_KNOBS:
        return DEFAULT_MODES[purpose]
    environment = os.environ if environ is None else environ
    value = str(environment.get(MODE_KNOBS[purpose], '') or '')
    return str(_rcall('serverctl_lp_placement_mode', {'purpose': purpose, 'env_value': value}))


def candidate_roots(purpose: str, environ: Mapping[str, str] | None = None) -> list[Path]:
    env = os.environ if environ is None else environ
    try:
        home = str(Path.home())
    except (KeyError, RuntimeError):
        home = ''
    return [Path(p) for p in _rcall('serverctl_lp_candidate_roots', {
        'purpose': purpose, 'environ': {str(k): str(v) for k, v in env.items()}, 'temporary_root': temporary_root(), 'uid': _user_id(), 'home': home})]


def has_free_inodes(path: str | os.PathLike[str], required: int = 0) -> bool:
    if (statvfs := getattr(os, 'statvfs', None)) is None:
        return True
    try:
        info = statvfs(_nearest_existing(Path(path)))
    except OSError:
        return False
    return bool(_rcall('serverctl_lp_has_free_inodes', {'total_inodes': int(info.f_files), 'avail_inodes': int(info.f_favail), 'required': int(required)}))


def has_free_space(path: str | os.PathLike[str], required_bytes: int = 0, *, required_inodes: int = 0,
                   disk_usage: Callable[[str], object] = shutil.disk_usage) -> bool:
    try:
        u = disk_usage(str(_nearest_existing(Path(path))))
    except OSError:
        return False
    return bool(_rcall('serverctl_lp_has_free_space', {'free_bytes': int(u.free), 'total_bytes': int(u.total),
                                                       'required_bytes': int(required_bytes), 'inodes_ok': has_free_inodes(path, required_inodes)}))


def pin_temporary_directory(environ: MutableMapping[str, str] | None = None) -> str | None:
    if (scratch := scratch_disk()) is None:
        return None
    (os.environ if environ is None else environ)['TMPDIR'] = tempfile.tempdir = scratch
    return scratch


def choose_local_root(source_path: str | os.PathLike[str], purpose: str, *, environ: Mapping[str, str] | None = None,
                      required_bytes: int = 0, mountinfo_text: str | None = None,
                      latency_probe: Callable[[str], float | None] = measure_lookup_latency,
                      disk_usage: Callable[[str], object] = shutil.disk_usage, create: bool = True) -> Placement:
    env = os.environ if environ is None else environ
    mode = placement_mode(purpose, env)
    if mode == 'off':
        return Placement(False, purpose, mode, 'disabled')
    if os.name != 'posix':
        return Placement(False, purpose, mode, 'unsupported-platform')
    temp_root = temporary_root()
    temp_cand = str(Path(temp_root) / f'tofu-{_user_id()}-{_ROOT_LEAVES[purpose]}') if purpose in _ROOT_LEAVES else ''
    candidates = candidate_roots(purpose, env)
    scratch = scratch_disk(mountinfo_text=mountinfo_text) if temp_cand and Path(temp_cand) in candidates else None
    temp_cleaned = age_cleaned(_resolved(temp_cand)) if (scratch is not None and temp_cand) else False
    cand_rows = []
    for cand in candidates:
        existing = str(_nearest_existing(cand))
        accessible = cand.is_absolute() and os.access(existing, os.W_OK | os.X_OK)
        free = total = None
        inodes_ok = True
        if accessible:
            try:
                u = disk_usage(existing)
                free, total, inodes_ok = int(u.free), int(u.total), has_free_inodes(existing)
            except OSError:
                free = total = None
        cand_rows.append({'candidate': str(cand), 'existing': existing, 'accessible': accessible, 'free': free, 'total': total, 'has_inodes': inodes_ok})
    p1 = _rcall('serverctl_lp_choose_phase1', {
        'source_path': os.fspath(source_path), 'purpose': purpose, 'mode': mode, 'is_posix': True, 'required_bytes': int(required_bytes),
        'mountinfo_text': mountinfo_text, 'ephemeral_roots': ephemeral_roots(env), 'temporary_root': temp_root,
        'temp_candidate': temp_cand, 'scratch': scratch, 'temp_age_cleaned': temp_cleaned, 'candidates': cand_rows})
    if p1['done']:
        return Placement._from(p1['placement'])
    use_native, src_lat, passed = latency_probe is measure_lookup_latency, None, p1['passed']
    if mode == 'auto' and passed and not use_native:
        for item in passed:
            src_lat = latency_probe(p1['source_directory']) if src_lat is None else src_lat
            item['target_latency'] = latency_probe(item['existing'])
    return Placement._from(_rcall('serverctl_lp_choose_phase2', {
        'purpose': purpose, 'mode': mode, 'source': p1['source'], 'source_directory': p1['source_directory'],
        'last_target': p1['last_target'], 'reason': p1['reason'], 'passed': passed,
        'source_latency': src_lat, 'use_native_latency': use_native, 'create': bool(create), 'uid': _user_id()}))


@lru_cache(maxsize=64)
def _index_placement(source: str, environment: tuple[tuple[str, str], ...]) -> Placement:
    try:
        return choose_local_root(source, PURPOSE_INDEXES, environ=dict(environment), create=False)
    except (OSError, RuntimeError, ValueError):
        return Placement(False, PURPOSE_INDEXES, 'auto', 'candidate-unusable')


def index_cache_placement(source_path: str | os.PathLike[str], *, environ: Mapping[str, str] | None = None) -> Placement:
    env = os.environ if environ is None else environ
    return _index_placement(_resolved(source_path), tuple((k, str(env[k])) for k in _INDEX_ENV_KEYS if k in env))


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    source = args[0] if args else str(Path(__file__).resolve().parent.parent)
    rep = {p: choose_local_root(source, p, create=False).as_status()
           for p in (PURPOSE_RUNTIME, PURPOSE_NATIVE_BUILD, PURPOSE_WORKSPACES, PURPOSE_LANES, PURPOSE_INDEXES, PURPOSE_NATIVE_AUTHORITY)}
    print(json.dumps({'source': _resolved(source), 'scratchDisk': scratch_disk(), **rep}, indent=2, sort_keys=True))
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
