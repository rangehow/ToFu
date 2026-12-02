"""lib/desktop_dist/winbuilder.py — build the WINDOWS payload and NSIS wrapper."""
from __future__ import annotations

import os
import shlex
import shutil
import subprocess
import threading
import time

from lib.log import get_logger, log_context
from lib.runtime.build_identity import write_build_revision
from lib.tools.process_environment import inherited_child_environment
from serverctl_pkg._rust_bridge import call as _rust_call

from . import store, wintoolchain
from .builder import _git, _read_version

logger = get_logger(__name__)
_REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
_WINPY_Z = 'Z:\\opt\\winpy\\tools\\python.exe'
_BUILD_EXTRAS = ('pyinstaller', 'pystray', 'pillow', 'psycopg2-binary',
                 'pyautogui', 'pyperclip', 'psutil')
_TARGETS = {
    'full': {
        'spec': 'tofu.spec', 'app_dir': 'Tofu', 'exe': 'Tofu.exe',
        'smoke_env': 'TOFU_SMOKE', 'smoke_sentinel': 'TOFU_SMOKE_OK',
        'payload_prefix': 'payload',
        'residues': ('data', 'logs', 'uploads', 'project_sessions'),
    },
}
_BUILD_TIMEOUT_S = int(os.environ.get('TOFU_DESKTOP_WINBUILD_TIMEOUT_S', 5400))
_HOSTS_BEGIN, _HOSTS_END = '# TOFU-WINBUILD-HOSTS-BEGIN', '# TOFU-WINBUILD-HOSTS-END'
_TOFUDB_WIN_TARGET = 'x86_64-pc-windows-gnu'
_NSI_TEMPLATE = os.path.join(_REPO_ROOT, 'desktop', 'installer.nsi.tmpl')
_NSI_TARGETS = {
    'full': {
        'app_name': 'Tofu', 'app_exe': 'Tofu.exe', 'install_dir': 'Tofu',
        'setup_prefix': 'Tofu-Setup', 'label': 'Windows installer', 'kind': 'full',
    },
}
_NSI_PLACEHOLDERS = ('@APP_VERSION@', '@PAYLOAD_DIR@', '@OUT_FILE@', '@ASSET_DIR@',
                     '@ART_DIR@', '@APP_NAME@', '@APP_EXE@', '@INSTALL_DIR_NAME@')
_worker_lock, _worker = threading.Lock(), None
_installer_lock, _installer = threading.Lock(), None


def is_running() -> bool:
    return bool(_worker and _worker.is_alive())


def state() -> dict:
    b = store.load_manifest().get('winbuild')
    return b if isinstance(b, dict) else {'state': 'idle'}


def _set_state(**kw) -> None:
    store.update_section('winbuild', **kw)


def start(reason: str = 'manual', target: str = 'full') -> dict:
    global _worker
    with _worker_lock:
        if _worker and _worker.is_alive():
            return state()
        _worker = threading.Thread(target=_run_safe, args=(reason, target),
                                   name='desktop-winbuilder', daemon=True)
        _worker.start()
    return state()


def _run_safe(reason: str, target: str = 'full') -> None:
    try:
        _run(reason, target)
    except Exception as e:
        logger.error('[WinBuild] build crashed: %s', e, exc_info=True)
        _set_state(state='error', error=f'crash: {e}')


def deps_stamp(target: str = 'full') -> str:
    return _rust_call('desktop_dist_winbuilder_deps_stamp', {'repo_root': _REPO_ROOT})


def _payloads_dir() -> str:
    d = os.path.join(wintoolchain.data_root(), 'desktop_toolchain', 'payloads')
    os.makedirs(d, exist_ok=True)
    return d


def payload_path(sha: str, stamp: str | None = None, target: str = 'full') -> str:
    return _rust_call('desktop_dist_winbuilder_payload_path', {
        'payloads_dir': _payloads_dir(), 'sha': sha,
        'stamp': stamp or deps_stamp(target), 'target': target,
    })['path']


def cached_payload(sha: str, stamp: str | None = None, target: str = 'full') -> str | None:
    res = _rust_call('desktop_dist_winbuilder_payload_path', {
        'payloads_dir': _payloads_dir(), 'sha': sha,
        'stamp': stamp or deps_stamp(target), 'target': target,
    })
    return res['path'] if res['exists'] else None


def _run(reason: str, target: str = 'full') -> None:
    version, sha, stamp, t0 = _read_version(), _git('rev-parse', 'HEAD').strip(), deps_stamp(target), time.time()
    cached = cached_payload(sha, stamp, target)
    if cached:
        logger.info('[WinBuild] payload cache hit for %s (%s)', sha[:12], cached)
        _set_state(state='ok', version=version, git_sha=sha, deps_stamp=stamp, reason=reason,
                   cached=True, target=target, payload=cached, started_at=t0,
                   finished_at=time.time(), error=None)
        return
    _set_state(state='running', version=version, git_sha=sha, deps_stamp=stamp, reason=reason,
               cached=False, target=target, started_at=t0, finished_at=None, error=None)
    workdir = os.path.join(wintoolchain.rootfs_dir(), 'work', f'{sha[:12]}-{int(t0)}')
    os.makedirs(workdir, exist_ok=True)
    log_path = os.path.join(_payloads_dir(), 'winbuild.log')
    with open(log_path, 'w', encoding='utf-8') as log_fh, \
            log_context('desktop_winbuild', logger=logger):
        _set_state(log=log_path)
        try:
            wintoolchain.provision()
            dist = _pipeline(workdir, version, sha, log_fh, target=target)
            dest = _cache_payload(dist, sha, stamp, log_fh, target=target)
        except Exception as e:
            logger.error('[WinBuild] build failed (log: %s): %s', log_path, e)
            _set_state(state='error', error=str(e), finished_at=time.time())
            return
    shutil.rmtree(workdir, ignore_errors=True)
    _set_state(state='ok', payload=dest, finished_at=time.time(), error=None)
    logger.info('[WinBuild] payload ok in %.0fs: %s', time.time() - t0, dest)


def _pipeline(workdir: str, version: str, sha: str, log_fh, target: str = 'full') -> str:
    tgt, src = _TARGETS[target], os.path.join(workdir, 'src')
    os.makedirs(src, exist_ok=True)
    _sh(f'git -C {_REPO_ROOT} archive HEAD | tar -x -C {src}', log_fh, shell=True)
    write_build_revision(src, sha)
    from . import builder as _linux_builder
    _linux_builder.build_frontend(src, log_fh)
    _build_tofudb_exe(src, log_fh)

    winpy = _ensure_winpython(log_fh)
    _ensure_guest_hosts(log_fh)
    pip_env = _wine_env(_pip_index_env())
    _wpystep('pip-tofu-search',
             f'{winpy} -m pip install --no-warn-script-location --no-deps {_z(_tofu_search_source(workdir))}',
             log_fh, env=pip_env)
    build_reqs = _linux_builder._requirements_without_tofu_search(os.path.join(src, 'requirements.txt'), workdir)
    _wpystep('pip-requirements',
             f'{winpy} -m pip install --no-warn-script-location -r {_z(build_reqs)} {" ".join(_BUILD_EXTRAS)}',
             log_fh, cwd=src, env=pip_env, timeout=_BUILD_TIMEOUT_S)
    _wpystep('gen-icons', f'{winpy} scripts/gen_desktop_icons.py', log_fh, cwd=src)

    dist = os.path.join(workdir, 'dist')
    _wpystep('pyinstaller',
             f'{winpy} -m PyInstaller {tgt["spec"]} --distpath {_z(dist)} '
             f'--workpath {_z(os.path.join(workdir, "tmp"))} --noconfirm',
             log_fh, cwd=src, timeout=_BUILD_TIMEOUT_S)

    smoke_env = _wine_env({
        tgt['smoke_env']: '1', 'TOFU_DEPLOYMENT_MODE': 'personal', 'TOFU_PROCESS_ROLE': 'all',
        'TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE': '1',
        'TOFU_STORAGE_PROJECT_ROOT': _z(os.path.join(workdir, 'smoke-authority')),
    })
    out = _wstep('smoke', f'{_z(os.path.join(dist, tgt["app_dir"], tgt["exe"]))}',
                 log_fh, sentinel=tgt['smoke_sentinel'], env=smoke_env, timeout=600)
    return _rust_call('desktop_dist_winbuilder_smoke_finalize', {
        'dist': dist, 'workdir': workdir, 'target': target,
        'stderr': (out.stderr or b'').decode('utf-8', 'replace'),
    })


def _cache_payload(staging: str, sha: str, stamp: str, log_fh, target: str = 'full') -> str:
    res = _rust_call('desktop_dist_winbuilder_cache_payload', {
        'staging': staging, 'dest': payload_path(sha, stamp, target), 'target': target,
    })
    logger.info('[WinBuild] payload cached: %s (%d bytes)', res['dest'], res['size'])
    return res['dest']


def _wine_env(extra: dict | None = None) -> dict:
    return _rust_call('desktop_dist_winbuilder_wine_env', {
        'host_env': dict(os.environ),
        'guest_wineprefix': wintoolchain._GUEST_WINEPREFIX,
        'extra': extra or {},
    })


def _z(host_path: str) -> str:
    return wintoolchain.guest_z(host_path)


def _wstep(name: str, inner: str, log_fh, *, sentinel: str | None = None,
           env: dict | None = None, timeout: int = 1800, cwd_z: str | None = None):
    prep = _rust_call('desktop_dist_winbuilder_wstep_prepare',
                      {'name': name, 'inner': inner, 'sentinel': sentinel, 'cwd_z': cwd_z})
    argv = wintoolchain._wine_argv('cmd', '/c', prep['cmd_str'])
    logger.info('[WinBuild] step %s: %.200s', name, inner)
    out = subprocess.run(argv, capture_output=True, timeout=timeout, env=env or _wine_env())
    stdout, stderr = (out.stdout or b'').decode('utf-8', 'replace'), (out.stderr or b'').decode('utf-8', 'replace')
    log_fh.write(f'── step {name} ──\n{stdout}\n{stderr}\n')
    log_fh.flush()
    _rust_call('desktop_dist_winbuilder_wstep_verify',
               {'name': name, 'sentinel': prep['sentinel'], 'stdout': stdout})
    return out


def _wpystep(name: str, inner: str, log_fh, *, cwd: str | None = None,
             env: dict | None = None, timeout: int = 1800):
    return _wstep(name, inner, log_fh, env=env, timeout=timeout, cwd_z=_z(cwd) if cwd else None)


def _host_pip_config() -> tuple[str, list, list]:
    try:
        text = subprocess.run(['pip', 'config', 'list'], capture_output=True, timeout=30).stdout.decode('utf-8', 'replace')
    except Exception as e:
        logger.debug('[WinBuild] pip config list failed (%s)', e)
        text = ''
    res = _rust_call('desktop_dist_winbuilder_parse_pip_config', {'text': text})
    return res['index_url'], res['extra'], res['trusted']


def _ensure_guest_hosts(log_fh) -> None:
    index_url, extra, _trusted = _host_pip_config()
    hosts = _rust_call('desktop_dist_winbuilder_hosts_extract', {'index_url': index_url, 'extra': extra})
    lines = []
    for host in hosts:
        out = subprocess.run(['getent', 'hosts', host], capture_output=True, timeout=15)
        ip = (out.stdout.decode('utf-8', 'replace').split() or [''])[0] if out.returncode == 0 else ''
        if ip:
            lines.append(f'{ip}\t{host}')
        else:
            logger.warning('[WinBuild] could not resolve %s on the host', host)
    if not lines:
        return
    _rust_call('desktop_dist_winbuilder_hosts_write', {'rootfs_dir': wintoolchain.rootfs_dir(), 'lines': lines})
    log_fh.write(f'── guest hosts injected: {lines} ──\n')
    log_fh.flush()


def _pip_index_env() -> dict:
    index_url, extra, trusted = _host_pip_config()
    res = _rust_call('desktop_dist_winbuilder_pip_index_env',
                     {'index_url': index_url, 'extra': extra, 'trusted': trusted})
    return res['env']


def _conda_tools_add(package: str, log_fh) -> None:
    conda = shutil.which('conda') or shutil.which('mamba')
    if not conda:
        raise RuntimeError(f'{package} not provisioned and no conda/mamba to install it with')
    res = _rust_call('desktop_dist_winbuilder_conda_tools_cmd',
                     {'conda': conda, 'cache_dir': wintoolchain.cache_dir(), 'package': package})
    _sh(res['cmd'], log_fh, timeout=1800)


def _build_tofudb_exe(src: str, log_fh) -> None:
    from . import builder as _linux_builder
    cargo_home = os.environ.get('CARGO_HOME') or os.path.expanduser('~/.cargo')
    prep = _rust_call('desktop_dist_winbuilder_tofudb_prep', {
        'cache_dir': wintoolchain.cache_dir(), 'local_root': wintoolchain.local_root(),
        'inherited_env': inherited_child_environment(), 'cargo_home': cargo_home,
        'host_path': os.environ.get('PATH', ''),
    })
    for package in prep['missing_tools']:
        _conda_tools_add(package, log_fh)
    env = prep['env']
    _linux_builder._sh(f'rustup target add {_TOFUDB_WIN_TARGET}', log_fh, env=env)
    _linux_builder._sh(f'cargo zigbuild --release --target {_TOFUDB_WIN_TARGET} '
                       '--manifest-path packages/tofu-db/Cargo.toml', log_fh, cwd=src, env=env)
    _rust_call('desktop_dist_winbuilder_tofudb_stage', {'local_root': wintoolchain.local_root(), 'src': src})


def _ensure_tool(tool: str, pkg: str, log_fh) -> str:
    res = _rust_call('desktop_dist_winbuilder_find_tool', {'cache_dir': wintoolchain.cache_dir(), 'tool': tool})
    if res['exists']:
        return res['path']
    _conda_tools_add(pkg, log_fh)
    res2 = _rust_call('desktop_dist_winbuilder_find_tool', {'cache_dir': wintoolchain.cache_dir(), 'tool': tool})
    if not res2['exists']:
        raise RuntimeError(f'{tool} missing after provision: {res2["path"]}')
    return res2['path']


def _ensure_msiextract(log_fh) -> str:
    return _ensure_tool('msiextract', 'msitools', log_fh)


def _ensure_winpython_tk(log_fh) -> None:
    rootfs = wintoolchain.rootfs_dir()
    chk = _rust_call('desktop_dist_winbuilder_tk_check',
                     {'rootfs_dir': rootfs, 'cache_dir': wintoolchain.cache_dir()})
    if chk['already_grafted']:
        return
    if not chk['msi_exists']:
        wintoolchain._download(chk['msi_url'], chk['msi_path'], chk['msi_sha256'])
    _sh(f'cd {chk["staging_dir"]} && {_ensure_msiextract(log_fh)} {chk["msi_path"]}', log_fh, shell=True)
    _rust_call('desktop_dist_winbuilder_tk_graft', {'rootfs_dir': rootfs, 'staging_dir': chk['staging_dir']})
    logger.info('[WinBuild] tcl/tk grafted into the winpy')


def _ensure_winpython(log_fh) -> str:
    chk = _rust_call('desktop_dist_winbuilder_winpy_check',
                     {'rootfs_dir': wintoolchain.rootfs_dir(), 'cache_dir': wintoolchain.cache_dir()})
    if not chk['exe_exists']:
        if not chk['nupkg_exists']:
            wintoolchain._download(chk['nupkg_url'], chk['nupkg'], chk['nupkg_sha256'])
        _sh(f'unzip -q -o {chk["nupkg"]} -d {chk["dest_dir"]} "tools/*"', log_fh)
    if not os.path.isfile(chk['exe']):
        raise RuntimeError(f'nuget python missing after extract: {chk["exe"]}')
    _ensure_winpython_tk(log_fh)
    return _WINPY_Z


def _tofu_search_source(workdir: str) -> str:
    return _rust_call('desktop_dist_winbuilder_tofu_search_source',
                      {'repo_root': os.path.abspath(_REPO_ROOT), 'workdir': workdir})


def _sh(cmd: str, log_fh, *, shell: bool = False, timeout: int = _BUILD_TIMEOUT_S):
    logger.info('[WinBuild] native step: %.200s', cmd)
    out = subprocess.run(cmd if shell else shlex.split(cmd), shell=shell, capture_output=True, timeout=timeout)
    for stream, tag in ((out.stdout, 'out'), (out.stderr, 'err')):
        if stream:
            log_fh.write(f'── {tag} ({cmd[:60]}) ──\n{stream.decode("utf-8", "replace")}\n')
    log_fh.flush()
    if out.returncode != 0:
        raise RuntimeError(f'native step failed (rc={out.returncode}): {cmd[:120]}')
    return out


def _ensure_makensis(log_fh) -> str:
    override = os.environ.get('TOFU_MAKENSIS', '').strip()
    return override or _ensure_tool('makensis', 'nsis', log_fh)


def _render_nsi(version: str, payload_dir: str, out_file: str,
                target: str = 'full', art_dir: str = '') -> str:
    return _rust_call('desktop_dist_winbuilder_render_nsi', {
        'template_path': _NSI_TEMPLATE, 'version': version, 'payload_dir': payload_dir,
        'out_file': out_file, 'target': target, 'art_dir': art_dir,
    })


def wrap_payload(payload_tar: str, version: str, sha: str, log_fh, *,
                 workdir: str | None = None, target: str = 'full') -> str:
    workdir = workdir or os.path.join(wintoolchain.rootfs_dir(), 'work', f'wrap-{int(time.time())}')
    payload_dir = os.path.join(workdir, 'payload')
    os.makedirs(payload_dir, exist_ok=True)
    _sh(shlex.join(['tar', 'xzf', payload_tar, '-C', payload_dir, '--strip-components=1']), log_fh)
    out_file = _compile_installer(payload_dir, version, workdir, log_fh, target=target)
    res = _rust_call('desktop_dist_winbuilder_wrap_commit', {
        'out_file': out_file, 'store_dir': store._store_dir(),
        'version': version, 'sha': sha, 'target': target,
    })
    store.record_artifact(res['entry'])
    logger.info('[WinBuild] installer built: %s (%d bytes)', res['entry']['filename'], res['entry']['size'])
    return res['dest']


def _compile_installer(payload_dir: str, version: str, workdir: str, log_fh,
                       *, target: str = 'full', makensis: str | None = None) -> str:
    from . import installer_art
    art_dir = os.path.join(workdir, 'art')
    installer_art.render(art_dir, _NSI_TARGETS[target]['app_name'], version)
    prep = _rust_call('desktop_dist_winbuilder_compile_prepare', {
        'template_path': _NSI_TEMPLATE, 'payload_dir': payload_dir,
        'version': version, 'workdir': workdir, 'art_dir': art_dir, 'target': target,
    })
    compiler = makensis if makensis is not None else _ensure_makensis(log_fh)
    _sh(shlex.join([compiler, '-V2', prep['script']]), log_fh, timeout=3600)
    _rust_call('desktop_dist_winbuilder_verify_output', {'out_file': prep['out_file'], 'name': prep['name']})
    return prep['out_file']


def start_installer(reason: str = 'manual', target: str = 'full') -> dict:
    global _installer
    with _installer_lock:
        if _installer and _installer.is_alive():
            return state()
        _installer = threading.Thread(target=lambda: build_installer(reason, target),
                                      name='desktop-wininstaller', daemon=True)
        _installer.start()
    return state()


def build_installer(reason: str = 'manual', target: str = 'full') -> dict:
    _run(reason, target)
    st = state()
    if st.get('state') != 'ok':
        return st
    with open(os.path.join(_payloads_dir(), 'winbuild.log'), 'a', encoding='utf-8') as log_fh:
        dest = wrap_payload(st['payload'], st['version'], st['git_sha'], log_fh, target=target)
    _set_state(installer=dest, wrapped_at=time.time())
    return state()


__all__ = ['start', 'state', 'is_running', 'cached_payload', 'payload_path',
           'deps_stamp', 'build_installer', 'start_installer', 'wrap_payload']


def _local_main() -> None:
    """Wrap a trusted, already-frozen payload without publishing anything."""
    import argparse
    import sys
    from pathlib import Path
    from tempfile import TemporaryDirectory

    parser = argparse.ArgumentParser(description=_local_main.__doc__)
    parser.add_argument('--payload-dir', type=Path, required=True, help='Directory containing Tofu.exe and _internal/')
    parser.add_argument('--output-dir', type=Path, required=True, help='Directory for the local installer executable')
    args = parser.parse_args()
    compiler = shutil.which(os.environ.get('TOFU_MAKENSIS', '').strip() or 'makensis')
    if not compiler:
        parser.error('makensis not found; put it on PATH or set TOFU_MAKENSIS')
    payload, output = args.payload_dir.resolve(), args.output_dir.resolve()
    if output.is_relative_to(payload):
        parser.error('--output-dir must be outside --payload-dir')
    output.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=output, prefix='.nsis-') as workdir:
        try:
            built = Path(_compile_installer(str(payload), _read_version(), workdir,
                                            sys.stderr, makensis=os.path.abspath(compiler)))
        except (RuntimeError, OSError, subprocess.TimeoutExpired) as exc:
            parser.exit(1, f'Installer build failed: {exc}\n')
        dest = built.replace(output / built.name)
    print(dest)


if __name__ == '__main__':
    _local_main()
