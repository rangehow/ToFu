"""lib/desktop_dist/builder.py — build the desktop app ON the server."""
from __future__ import annotations

import os
import shlex
import shutil
import subprocess
import sys
import threading
import time

from lib.log import get_logger, log_context
from lib.runtime.build_identity import write_build_revision
from lib.tools.process_environment import inherited_child_environment
from serverctl_pkg._rust_bridge import call as _rust_call

from . import store

logger = get_logger(__name__)
_REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
_BUILD_TIMEOUT_S = int(os.environ.get('TOFU_DESKTOP_BUILD_TIMEOUT_S', 3600))
_worker_lock = threading.Lock()
_worker: threading.Thread | None = None


def is_running() -> bool:
    t = _worker
    return bool(t and t.is_alive())


def state() -> dict:
    b = store.load_manifest().get('build')
    return b if isinstance(b, dict) else {'state': 'idle'}


def artifact_name(version: str) -> str:
    return _rust_call('desktop_dist_builder_artifact_name', {'version': version})


def node_artifact_name(version: str, arch: str = 'x86_64') -> str:
    return _rust_call('desktop_dist_builder_node_artifact_name', {'version': version, 'arch': arch})


def start(reason: str = 'manual') -> dict:
    global _worker
    with _worker_lock:
        if _worker and _worker.is_alive():
            return state()
        _worker = threading.Thread(target=_run_safe, args=(reason,),
                                   name='desktop-dist-builder', daemon=True)
        _worker.start()
    return state()


def _run_safe(reason: str) -> None:
    try:
        _run(reason)
    except Exception as e:
        logger.error('[DesktopDist] build crashed: %s', e, exc_info=True)
        _set_state(state='error', error=f'crash: {e}')


def _set_state(**kw) -> None:
    store.update_section('build', **kw)


def _run(reason: str) -> None:
    version, sha, t0 = _read_version(), _git('rev-parse', 'HEAD').strip(), time.time()
    _set_state(state='running', version=version, git_sha=sha, reason=reason,
               started_at=t0, finished_at=None, error=None)
    workdir = os.path.join(store._store_dir(), 'build', f'{sha[:12]}-{int(t0)}')
    os.makedirs(workdir, exist_ok=True)
    log_path = os.path.join(store._store_dir(), 'build.log')
    with open(log_path, 'w', encoding='utf-8') as log_fh, \
            log_context('desktop_dist_build', logger=logger):
        _set_state(log=log_path)
        try:
            dist = _pipeline(workdir, version, sha, log_fh)
            _record_built_artifact(dist, version, sha, log_fh)
        except Exception as e:
            logger.error('[DesktopDist] build failed (log: %s): %s', log_path, e)
            _set_state(state='error', error=str(e), finished_at=time.time())
            return
    shutil.rmtree(workdir, ignore_errors=True)
    _set_state(state='ok', finished_at=time.time(), error=None)
    logger.info('[DesktopDist] build ok in %.0fs (log: %s)', time.time() - t0, log_path)


def _pipeline(workdir: str, version: str, sha: str, log_fh) -> str:
    src = os.path.join(workdir, 'src')
    os.makedirs(src, exist_ok=True)
    _sh(f'git -C {_REPO_ROOT} archive HEAD | tar -x -C {src}', log_fh, shell=True)
    write_build_revision(src, sha)
    build_frontend(src, log_fh)

    venv, vpy = os.path.join(workdir, 'venv'), os.path.join(workdir, 'venv', 'bin', 'python')
    _sh(f'{sys.executable} -m venv {venv}', log_fh)
    _sh(f'{vpy} -m pip install --quiet --no-deps {shlex.quote(_tofu_search_source())}', log_fh)
    build_reqs = _requirements_without_tofu_search(os.path.join(src, 'requirements.txt'), workdir)
    _sh(f'{vpy} -m pip install --quiet -r {build_reqs} --extra-index-url https://pypi.org/simple '
        f'pyinstaller pystray pillow psycopg2-binary pyautogui pyperclip psutil', log_fh, cwd=src)
    _sh(f'{vpy} scripts/gen_desktop_icons.py', log_fh, cwd=src)
    _build_rust_node(src, workdir, log_fh)

    dist = os.path.join(workdir, 'dist')
    _sh(f'{vpy} -m PyInstaller tofu.spec --distpath {dist} '
        f'--workpath {os.path.join(workdir, "tmp")} --noconfirm', log_fh, cwd=src)

    env = _rust_call('desktop_dist_builder_smoke_env',
                     {'inherited_env': inherited_child_environment(), 'workdir': workdir})
    out = _sh(f'{dist}/Tofu/Tofu', log_fh, env=env, check=False)
    _kill_stragglers(dist)
    return _rust_call('desktop_dist_builder_smoke_finalize', {
        'dist': dist, 'workdir': workdir, 'returncode': out.returncode,
        'stdout': (out.stdout or b'').decode('utf-8', 'replace'),
        'stderr': (out.stderr or b'').decode('utf-8', 'replace'),
    })


def _record_built_artifact(dist: str, version: str, sha: str, log_fh) -> None:
    packed = _rust_call('desktop_dist_builder_pack_artifact', {
        'dist': dist, 'store_dir': store._store_dir(), 'version': version, 'sha': sha,
    })
    entry = packed['entry']
    store.record_artifact(entry)
    logger.info('[DesktopDist] built %s (%d bytes, sha256 %.12s)',
                entry['filename'], entry['size'], entry['sha256'])
    if packed.get('bundled_node'):
        ne = store.stage_node_binary(
            packed['bundled_node'], version=version, os_key='linux', arch='x86_64',
            source='built', filename=node_artifact_name(version, 'x86_64'), git_sha=sha)
        logger.info('[DesktopDist] staged Rust node %s (%d bytes, sha256 %.12s)',
                    ne['filename'], ne['size'], ne['sha256'])


def _build_rust_node(src: str, workdir: str, log_fh) -> str | None:
    if not shutil.which('cargo'):
        return None
    prep = _rust_call('desktop_dist_builder_rust_node_prep', {
        'src': src, 'workdir': workdir, 'inherited_env': inherited_child_environment(),
    })
    if not prep['manifest_exists']:
        return None
    _sh(f'cargo build --release --locked --offline '
        f'--manifest-path {shlex.quote(prep["manifest"])} --bin tofu-node',
        log_fh, cwd=src, env=prep['env'])
    return _rust_call('desktop_dist_builder_rust_node_stage',
                      {'src': src, 'target_dir': prep['target_dir']})


def _tofu_search_source() -> str:
    return _rust_call('desktop_dist_builder_tofu_search_source',
                      {'repo_root': os.path.abspath(_REPO_ROOT)})


def _requirements_without_tofu_search(req_path: str, workdir: str) -> str:
    res = _rust_call('desktop_dist_builder_filter_requirements',
                     {'req_path': req_path, 'workdir': workdir})
    logger.info('[DesktopDist] requirements filter dropped: %s', res['dropped'])
    return res['out_path']


def _read_version() -> str:
    return _rust_call('desktop_dist_builder_read_version', {'repo_root': _REPO_ROOT})


def _git(*args) -> str:
    out = subprocess.run(['git', '-C', _REPO_ROOT, *args], capture_output=True, timeout=60)
    if out.returncode != 0:
        raise RuntimeError(f'git {args[0]} failed: {out.stderr[:200]!r}')
    return out.stdout.decode('utf-8', 'replace')


def build_frontend(src: str, log_fh) -> None:
    os.symlink(os.path.join(_REPO_ROOT, 'node_modules'), os.path.join(src, 'node_modules'))
    _sh('npm run build:frontend', log_fh, cwd=src)
    _sh(f'{sys.executable} scripts/verify_frontend_dist.py', log_fh, cwd=src)


def _sh(cmd: str, log_fh, *, cwd: str | None = None, env: dict | None = None,
        shell: bool = False, check: bool = True):
    logger.info('[DesktopDist] build step: %s', cmd)
    out = subprocess.run(cmd if shell else shlex.split(cmd), cwd=cwd, env=env,
                         shell=shell, capture_output=True, timeout=_BUILD_TIMEOUT_S)
    for stream, tag in ((out.stdout, 'out'), (out.stderr, 'err')):
        if stream:
            log_fh.write(f'── {tag} ({cmd[:60]}) ──\n{stream.decode("utf-8", "replace")}\n')
    log_fh.flush()
    if check and out.returncode != 0:
        raise RuntimeError(f'step failed (rc={out.returncode}): {cmd}')
    return out


def _kill_stragglers(dist: str) -> None:
    binary = os.path.join(dist, 'Tofu', 'Tofu')
    for _ in range(20):
        if subprocess.run(['pgrep', '-f', binary], capture_output=True).returncode != 0:
            return
        subprocess.run(['pkill', '-TERM', '-f', binary], capture_output=True)
        time.sleep(0.5)
    logger.warning('[DesktopDist] smoke straggler survived 10s — escalating to KILL')
    subprocess.run(['pkill', '-KILL', '-f', binary], capture_output=True)
    time.sleep(0.5)


def _sha256_file(path: str) -> str:
    return _rust_call('desktop_dist_builder_sha256_file', {'path': path})


__all__ = ['start', 'state', 'is_running', 'artifact_name', 'node_artifact_name']
