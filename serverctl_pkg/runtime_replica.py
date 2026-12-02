"""Verified local replicas of Python environments that live on slow volumes."""
from __future__ import annotations

from collections.abc import Iterable, Mapping
from dataclasses import asdict, dataclass, field
import json
import os
from pathlib import Path
import subprocess
import sys
import time

from serverctl_pkg._rust_bridge import call as _rust_call

SCHEMA, COPY_THREADS, REJECTIONS_BEFORE_UNSUPPORTED = 1, 16, 3
MANIFEST_NAME, LEASE_NAME, REJECTED_NAME = '.tofu-replica.json', '.tofu-replica.lease', '.tofu-replica.rejected'
LIVE_NAME, STATUS_NAME, LOCK_NAME, LOG_NAME = 'live', 'build-status.json', 'build.lock', 'build.log'
BUILDING_STATE, UNSUPPORTED_STATE = 'building', 'unsupported'
FAILURE_BACKOFF_SECONDS, MAX_FAILURE_BACKOFF_SECONDS, IDLE_REGISTRY_SECONDS = 1800.0, 24 * 3600.0, 30 * 24 * 3600.0
_PACKAGE_ROOT = Path(__file__).resolve().parent.parent
_PROCESS_LEASES: list[int] = []


@dataclass(frozen=True, slots=True)
class Environment:
    prefix: str
    base_prefix: str
    python: str
    purelib: str
    platlib: str
    stdlib: str
    cache_tag: str
    base_python: str = ''
    @property
    def kind(self) -> str:
        return 'venv' if self.prefix != self.base_prefix else 'prefix'


@dataclass(slots=True)
class WorkerRuntime:
    python: str
    replica: bool
    reason: str
    generations: list[str] = field(default_factory=list)
    lease_fds: list[int] = field(default_factory=list)
    build_root: str = ''
    build_pythons: list[str] = field(default_factory=list)
    status: dict[str, object] = field(default_factory=dict)
    def close_parent_lock(self) -> None:
        for fd in self.lease_fds:
            _close(fd)
        self.lease_fds = []


_manifest = lambda g: _rust_call('serverctl_rr_manifest', {'generation': str(g)})
_write_json = lambda p, v: _rust_call('serverctl_rr_write_json', {'path': str(p), 'value': v}, sanitize=True)
replica_origin = lambda prefix=None: _rust_call('serverctl_rr_replica_origin', {'prefix': prefix or sys.prefix})
serves_environment = lambda prefix, ep: bool(_rust_call('serverctl_rr_serves_environment', {'prefix': prefix, 'environment_prefix': ep}))
authoritative_interpreter = lambda python=None: str(_rust_call('serverctl_rr_authoritative_interpreter', {'python': python or sys.executable}))
source_package_directories = lambda prefix=None: list(_rust_call('serverctl_rr_source_package_directories', {'prefix': prefix or sys.prefix}))
fingerprint = lambda env: _rust_call('serverctl_rr_fingerprint', {'environment': asdict(env)})
registry_path = lambda root, sp: Path(_rust_call('serverctl_rr_registry_path', {'root': os.fspath(root), 'source_prefix': sp}))
mapped_generations = lambda root: frozenset(_rust_call('serverctl_rr_mapped_generations', {'root': os.fspath(root)}))
reject_generation = lambda g, r: _rust_call('serverctl_rr_reject_generation', {'generation': os.fspath(g), 'reason': str(r), 'now': time.time()})


def runs_marked_environment(target_python: str, environment_prefix: str = '') -> bool:
    return serves_environment(sys.prefix, environment_prefix) if environment_prefix else os.path.realpath(authoritative_interpreter()) == os.path.realpath(target_python)


def hold_process_leases() -> int:
    if _PROCESS_LEASES:
        return len(_PROCESS_LEASES)
    gen = Path(os.path.realpath(sys.prefix))
    if (m := _manifest(gen)) is None:
        return 0
    base = m.get('baseGeneration')
    for p in [gen] + ([Path(base)] if isinstance(base, str) and base else []):
        if (fd := lease_generation(p)) is not None:
            _PROCESS_LEASES.append(fd)
    return len(_PROCESS_LEASES)


def describe_environment(python: str) -> Environment | None:
    parsed = _rust_call('serverctl_rr_probe_describe', {'python': str(python or '')})
    return Environment(**parsed) if parsed else None


def _open_lock(path: Path, *, exclusive: bool, create: bool) -> int | None:
    import fcntl
    fd = None
    try:
        fd = os.open(path, os.O_RDWR | getattr(os, 'O_NOFOLLOW', 0) | (os.O_CREAT if create else 0), 0o600)
        fcntl.flock(fd, (fcntl.LOCK_EX if exclusive else fcntl.LOCK_SH) | fcntl.LOCK_NB)
        return fd
    except OSError:
        _close(fd)
        return None


def _close(fd: int | None) -> None:
    if fd is not None:
        try:
            os.close(fd)
        except OSError:
            pass


def lease_generation(generation: str | os.PathLike[str]) -> int | None:
    p = Path(generation)
    if (fd := _open_lock(p / LEASE_NAME, exclusive=False, create=False)) is None:
        return None
    if _manifest(p) is None:
        _close(fd)
        return None
    try:
        os.utime(p / LEASE_NAME)
    except OSError:
        pass
    return fd


def _fresh_generation(root: Path, env: Environment, digest: str, base: tuple[Environment, str] | None = None) -> Path | None:
    res = _rust_call('serverctl_rr_fresh_generation', {
        'root': str(root), 'environment': asdict(env), 'digest': digest,
        'base_environment': asdict(base[0]) if base else None, 'base_digest': base[1] if base else None})
    return Path(res) if res else None


def _build_admissible(root: Path, env: Environment, digest: str) -> bool:
    res = _rust_call('serverctl_rr_build_admissible', {'root': str(root), 'environment': asdict(env), 'digest': digest, 'now': time.time()})
    if res.get('need_space_check'):
        from serverctl_pkg import local_placement
        return local_placement.has_free_space(Path(res['registry']), int(res['copied_bytes']), required_inodes=int(res['copied_inodes']))
    return bool(res['admissible'])


def _placement(python: str, environ: Mapping[str, str]):
    from serverctl_pkg import local_placement
    return local_placement.choose_local_root(os.path.dirname(os.path.abspath(python)), local_placement.PURPOSE_RUNTIME, environ=environ)


def _base_of(env: Environment) -> tuple[Environment, str] | None:
    if env.kind != 'venv' or not env.base_python:
        return None
    base = describe_environment(env.base_python)
    if base is None or base.kind != 'prefix' or base.prefix != env.base_prefix:
        return None
    return (base, d) if (d := fingerprint(base)) else None


def select_worker_runtime(python: str, environ: Mapping[str, str] | None = None, *, avoid: str = '') -> WorkerRuntime:
    from serverctl_pkg import local_placement
    env_map = os.environ if environ is None else environ
    mode = local_placement.placement_mode(local_placement.PURPOSE_RUNTIME, env_map)
    status: dict[str, object] = {'mode': mode, 'sourcePython': python}
    if mode == 'off':
        return WorkerRuntime(python, False, 'disabled', status=status)
    pl = _placement(python, env_map)
    status['placement'] = pl.as_status()
    if not pl.selected:
        return WorkerRuntime(python, False, pl.reason, status=status)
    if (env := describe_environment(python)) is None:
        return WorkerRuntime(python, False, 'environment-unsupported', status=status)
    status['sourcePrefix'] = env.prefix
    if (digest := fingerprint(env)) is None:
        return WorkerRuntime(python, False, 'fingerprint-unavailable', status=status)
    root = Path(pl.root)
    reg = registry_path(root, env.prefix)
    status['build'] = _rust_call('serverctl_rr_select_status_build', {'registry': str(reg), 'digest': digest})['previous_status']
    base = _base_of(env)
    generation = _fresh_generation(root, env, digest, base)
    builds: list[str] = []
    if base is not None and _placement(env.base_python, env_map).selected:
        if (bg := _fresh_generation(root, *base)) is not None:
            try:
                os.utime(bg / LEASE_NAME)
            except OSError:
                pass
        elif _build_admissible(root, *base):
            builds.append(env.base_python)
    if generation is not None:
        try:
            os.utime(generation / LEASE_NAME)
        except OSError:
            pass
    elif builds or _build_admissible(root, env, digest):
        builds.append(python)
    common = {'build_root': str(root), 'build_pythons': builds, 'status': status}
    if generation is None:
        return WorkerRuntime(python, False, 'replica-pending' if builds else 'replica-unavailable', **common)
    if avoid and os.path.realpath(avoid) == os.path.realpath(generation):
        return WorkerRuntime(python, False, 'replica-suspect', **common)
    bg_s = (_manifest(generation) or {}).get('baseGeneration')
    gens = [generation] + ([Path(bg_s)] if isinstance(bg_s, str) and bg_s else [])
    leases: list[int] = []
    for p in gens:
        if (fd := lease_generation(p)) is None:
            for held in leases:
                _close(held)
            return WorkerRuntime(python, False, 'replica-lease-unavailable', **common)
        leases.append(fd)
    status['generation'] = generation.name
    return WorkerRuntime(str(generation / env.python), True, 'replica', generations=[str(p) for p in gens], lease_fds=leases, **common)


def request_build(pythons: Iterable[str], root: str | os.PathLike[str], *, launcher: str | None = None) -> bool:
    from serverctl_pkg import local_placement
    sources = [p for p in dict.fromkeys(pythons) if p]
    if not sources:
        return False
    rp = Path(root)
    try:
        local_placement.ensure_private_directory(rp)
    except OSError:
        return False
    if (probe := _open_lock(rp / LOCK_NAME, exclusive=True, create=True)) is None:
        return False
    _close(probe)
    prep = _rust_call('serverctl_rr_request_build_prep', {'root': str(rp), 'launcher': authoritative_interpreter(launcher), 'pythons': sources})
    try:
        with open(prep['log_path'], 'ab') as log:
            subprocess.Popen(prep['argv'], cwd=str(_PACKAGE_ROOT), stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
                             start_new_session=True, close_fds=True, env=prep['clean_env'])
        return True
    except OSError:
        return False


def _claim(generation: Path, mapped: frozenset[str]) -> tuple[bool, int | None]:
    if os.path.realpath(generation) in mapped:
        return False, None
    if not (generation / LEASE_NAME).exists():
        return True, None
    fd = _open_lock(generation / LEASE_NAME, exclusive=True, create=False)
    return fd is not None, fd


def collect_garbage(registry: Path, mapped: frozenset[str] = frozenset()) -> int:
    removed = 0
    for g in _rust_call('serverctl_rr_scan_gc', {'registry': str(registry)})['candidates']:
        ok, claim = _claim(Path(g), mapped)
        if ok:
            try:
                _rust_call('serverctl_rr_remove_generation_files', {'generation': g})
                removed += 1
            except OSError:
                pass
            finally:
                _close(claim)
    return removed


def collect_idle_registries(root: Path, *, everything: bool = False, keep: Iterable[Path] = ()) -> dict[str, int]:
    from serverctl_pkg import local_placement
    mapped = mapped_generations(root)
    scan = _rust_call('serverctl_rr_scan_idle_registries', {
        'root': str(root), 'everything': bool(everything), 'crowded': not local_placement.has_free_space(root),
        'keep': [str(Path(p)) for p in keep], 'now': time.time()})
    removed = retired = 0
    for item in scan['registries']:
        reg, gens = Path(item['registry']), [Path(g) for g in item['generations']]
        if item['retire']:
            claims: list[tuple[Path, int | None]] = []
            try:
                for g in gens:
                    ok, c = _claim(g, mapped)
                    if not ok:
                        raise OSError('busy')
                    claims.append((g, c))
                (reg / LIVE_NAME).unlink(missing_ok=True)
                while claims:
                    g, c = claims.pop()
                    try:
                        _rust_call('serverctl_rr_remove_generation_files', {'generation': str(g)})
                    finally:
                        _close(c)
                _rust_call('serverctl_rr_remove_tree', {'path': str(reg)})
                retired += 1
                continue
            except OSError:
                for _g, c in claims:
                    _close(c)
        removed += collect_garbage(reg, mapped)
    return {'generationsRemoved': removed, 'registriesRetired': retired}


def _freeze(env: Environment, generation: Path, inventory: dict) -> None:
    _rust_call('serverctl_rr_freeze', {'prefix': env.prefix, 'generation': str(generation),
                                       'files': inventory['files'], 'directories': inventory['directories']})


def _verify(env: Environment, generation: Path, base_generation: Path | None) -> str:
    return str(_rust_call('serverctl_rr_probe_verify', {
        'environment': asdict(env), 'generation': str(generation), 'base_generation': str(base_generation) if base_generation else ''}))


def build_environment(python: str, root: Path) -> dict:
    from serverctl_pkg import local_placement
    if (env := describe_environment(python)) is None:
        return {'state': 'unsupported-environment', 'sourcePython': python}
    reg = registry_path(root, env.prefix)
    local_placement.ensure_private_directory(reg)
    st: dict[str, object] = {'sourcePrefix': env.prefix, 'sourcePython': python, 'startedAt': time.time()}
    if (digest := fingerprint(env)) is None:
        return {**st, 'state': 'failed', 'error': 'fingerprint-unavailable'}
    st['fingerprint'] = digest
    sel = _rust_call('serverctl_rr_select_status_build', {'registry': str(reg), 'digest': digest})
    st.update(sel['carried'])
    base = _base_of(env)
    if _fresh_generation(root, env, digest, base) is not None:
        collect_garbage(reg, mapped_generations(root))
        return {**st, 'state': 'current'}
    if not _build_admissible(root, env, digest):
        return {**st, 'state': 'deferred'}
    failures = int(sel['failures'])
    _write_json(reg / STATUS_NAME, {**st, 'state': BUILDING_STATE, 'pid': os.getpid(), 'failures': failures})
    collect_garbage(reg, mapped_generations(root))
    base_gen, prev = (_fresh_generation(root, *base) if base else None), sel['reusable_previous']
    gen = reg / f'g-{digest[:12]}-{time.strftime("%Y%m%d%H%M%S")}-{os.urandom(4).hex()}'
    created = False
    try:
        inv = _rust_call('serverctl_rr_inventory', {'prefix': env.prefix, 'previous': prev})
        rb, ri = int(inv['copiedBytes']), int(inv['copiedInodes'])
        st.update(files=inv['files'], bytes=inv['bytes'], copiedBytes=rb, copiedInodes=ri)
        if not local_placement.has_free_space(reg, rb, required_inodes=ri):
            collect_idle_registries(root, everything=True, keep=[reg] + ([base_gen.parent] if base_gen else []))
            if not local_placement.has_free_space(reg, rb, required_inodes=ri):
                return {**st, 'state': 'insufficient-space', 'failures': failures + 1}
        gen.mkdir(mode=0o700)
        created = True
        copied = _rust_call('serverctl_rr_copy_tree', {'environment': asdict(env), 'generation': str(gen),
                                                       'base_generation': str(base_gen) if base_gen else '', 'previous': prev})
        _freeze(env, gen, copied)
        if fingerprint(env) != digest:
            _rust_call('serverctl_rr_remove_tree', {'path': str(gen)})
            return {**st, 'state': 'source-changed'}
        if err := _verify(env, gen, base_gen):
            _rust_call('serverctl_rr_remove_tree', {'path': str(gen)})
            det = _rust_call('serverctl_rr_select_status_build', {'registry': str(reg), 'digest': digest, 'verify_error': err})['deterministic']
            return {**st, 'state': UNSUPPORTED_STATE if det else 'failed', 'failures': failures + 1, 'error': err[:500]}
        _rust_call('serverctl_rr_publish_generation', {'registry': str(reg), 'generation': str(gen), 'manifest': {
            'schema': SCHEMA, 'fingerprint': digest, 'kind': env.kind, 'sourcePrefix': env.prefix,
            'sourcePython': os.path.join(env.prefix, env.python), 'python': env.python, 'purelib': env.purelib, 'platlib': env.platlib,
            'baseGeneration': str(base_gen) if base_gen else '', 'files': inv['files'], 'bytes': inv['bytes'], 'builtAt': time.time()}})
    except Exception as err:
        if created:
            _rust_call('serverctl_rr_remove_tree', {'path': str(gen)})
        return {**st, 'state': 'failed', 'failures': failures + 1, 'error': (str(err) or type(err).__name__)[:500]}
    collect_garbage(reg, mapped_generations(root))
    return {**st, 'state': 'published', 'generation': gen.name}


def main(argv: list[str] | None = None) -> int:
    import argparse
    from serverctl_pkg import local_placement
    p = argparse.ArgumentParser(prog='python -m serverctl_pkg.runtime_replica')
    sub = p.add_subparsers(dest='command', required=True)
    b = sub.add_parser('build')
    b.add_argument('--root', required=True)
    b.add_argument('--python', action='append', default=[])
    sub.add_parser('status').add_argument('--python', default='')
    pr = sub.add_parser('prune')
    pr.add_argument('--root', default='')
    pr.add_argument('--all', action='store_true')
    a = p.parse_args(argv)
    if a.command == 'build':
        try:
            os.nice(10)
        except OSError:
            pass
        root = Path(a.root)
        local_placement.ensure_private_directory(root)
        if (lock := _open_lock(root / LOCK_NAME, exclusive=True, create=True)) is None:
            return 0
        try:
            req = []
            for py in a.python:
                t0 = time.monotonic()
                res = build_environment(py, root)
                res.update(finishedAt=time.time(), seconds=round(time.monotonic() - t0, 1))
                if isinstance(pfx := res.get('sourcePrefix'), str) and pfx:
                    reg = registry_path(root, pfx)
                    req.append(reg)
                    if res.get('state') != 'deferred':
                        try:
                            _write_json(reg / STATUS_NAME, res)
                        except OSError:
                            pass
                print(json.dumps(res, sort_keys=True), flush=True)
            print(json.dumps(collect_idle_registries(root, keep=req), sort_keys=True), flush=True)
        finally:
            _close(lock)
        return 0
    if a.command == 'status':
        py = a.python or authoritative_interpreter()
        pl = _placement(py, os.environ)
        rep: dict[str, object] = {'python': py, 'placement': pl.as_status()}
        if pl.selected and (env := describe_environment(py)) is not None:
            root, d = Path(pl.root), fingerprint(env)
            reg = registry_path(root, env.prefix)
            gen = _fresh_generation(root, env, d, _base_of(env)) if d else None
            rep.update(sourcePrefix=env.prefix, kind=env.kind, registry=str(reg), fresh=gen is not None,
                       generation=gen.name if gen else None,
                       build=_rust_call('serverctl_rr_select_status_build', {'registry': str(reg), 'digest': d or ''})['previous_status'])
        print(json.dumps(rep, indent=2, sort_keys=True))
        return 0
    for root in ([Path(a.root)] if a.root else local_placement.candidate_roots(local_placement.PURPOSE_RUNTIME)):
        if not root.is_dir():
            continue
        if (lock := _open_lock(root / LOCK_NAME, exclusive=True, create=True)) is None:
            print(json.dumps({'root': str(root), 'state': 'build-running'}))
            continue
        try:
            print(json.dumps({'root': str(root), **collect_idle_registries(root, everything=a.all)}, sort_keys=True))
        finally:
            _close(lock)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
