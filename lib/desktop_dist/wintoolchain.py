"""lib/desktop_dist/wintoolchain.py — the userspace Wine toolchain."""
from __future__ import annotations

import os
import stat
import subprocess
import threading
import time

from lib.log import get_logger
from lib.runtime.runtime_paths import data_root
from serverctl_pkg._rust_bridge import call as _rust_call

from . import store

logger = get_logger(__name__)
_WINE_VERSION = '11.14'
_APT_KEY_ANCHOR = (
    "create_new_keyring() { if [ ! -r \"$FORCED_KEYRING\" ]; then "
    "TRUSTEDFILE='/dev/null'; FORCED_KEYRING=\"$TRUSTEDFILE\"; fi; }")
_APT_KEY_PATCHED = (
    "create_new_keyring() { true; }  # TOFU-TOOLCHAIN-PATCH: container "
    "seccomp blocks access(2) (ENOSYS); dash [ -r ] misfires -> forced "
    "keyring rewritten to /dev/null -> apt NO_PUBKEY")
_APT_KEY_MARKER = 'TOFU-TOOLCHAIN-PATCH'
_PROOT_BINDS = ('/dev', '/proc', '/sys')
_GUEST_WINEPREFIX = '/tmp/tofu_win_tc_wineprefix'
_provision_lock = threading.Lock()


def cache_dir() -> str:
    d = os.path.join(data_root(), 'desktop_toolchain', 'cache')
    os.makedirs(d, exist_ok=True)
    return d


def local_root() -> str:
    return os.environ.get('TOFU_WIN_TC_DIR', '/tmp/tofu_win_tc')


def rootfs_dir() -> str:
    return os.path.join(local_root(), 'rootfs')


def wine_dir() -> str:
    return os.path.join(local_root(), 'wine-k')


def _guest_wineprefix_host_sides() -> tuple[str, str]:
    sides = _rust_call('desktop_dist_wintc_wineprefix_host_sides', {'rootfs_dir': rootfs_dir()})
    return sides[0], sides[1]


def state() -> dict:
    w = store.load_manifest().get('wintc')
    return w if isinstance(w, dict) else {'state': 'idle'}


def _set_state(**kw) -> None:
    store.update_section('wintc', **kw)


def is_provisioned() -> bool:
    return _rust_call('desktop_dist_wintc_is_provisioned', {
        'cache_dir': cache_dir(), 'rootfs_dir': rootfs_dir(), 'wine_dir': wine_dir(),
    })


def _stage_plan() -> dict:
    return _rust_call('desktop_dist_wintc_stage_plan', {
        'cache_dir': cache_dir(), 'local_root': local_root(),
        'rootfs_dir': rootfs_dir(), 'wine_dir': wine_dir(),
    })


def provision(force: bool = False) -> dict:
    with _provision_lock:
        if not force and is_provisioned():
            w = state()
            if w.get('state') == 'ok':
                return w
        t0 = time.time()
        _set_state(state='provisioning', wine_version=_WINE_VERSION, started_at=t0, error=None)
        try:
            _ensure_proot()
            _ensure_rootfs()
            _patch_apt_key()
            _ensure_guest_libs()
            _ensure_wine_tree()
            _ensure_wineprefix()
            smoke()
        except Exception as e:
            logger.error('[WinTC] provision failed: %s', e, exc_info=True)
            _set_state(state='error', error=str(e), finished_at=time.time())
            raise
        _set_state(state='ok', finished_at=time.time(), error=None)
        logger.info('[WinTC] provisioned in %.0fs (wine %s)', time.time() - t0, _WINE_VERSION)
        return state()


def _download(url: str, dest: str, sha256: str) -> None:
    from lib.http_transport.client import http_get
    part = dest + '.part'
    with http_get(url, stream=True, timeout=120) as resp:
        resp.raise_for_status()
        with open(part, 'wb') as f:
            for chunk in resp.iter_content(chunk_size=1024 * 1024):
                if chunk:
                    f.write(chunk)
    _rust_call('desktop_dist_wintc_verify_and_commit', {
        'part_path': part, 'dest_path': dest, 'expected_sha256': sha256, 'url': url,
    })


def _run(argv: list[str], *, timeout: int = 1800, env: dict | None = None) -> subprocess.CompletedProcess:
    logger.info('[WinTC] step: %s', ' '.join(argv[:3]) + (' …' if len(argv) > 3 else ''))
    out = subprocess.run(argv, capture_output=True, timeout=timeout, env=env)
    if out.returncode != 0:
        tail = (out.stderr or out.stdout or b'')[-400:].decode('utf-8', 'replace')
        raise RuntimeError(f'step failed (rc={out.returncode}): {argv[0]} … {tail}')
    return out


def _ensure_proot() -> None:
    p = _stage_plan()['proot']
    if not p['ready']:
        _download(p['url'], p['dest'], p['sha256'])
        os.chmod(p['dest'], os.stat(p['dest']).st_mode | stat.S_IXUSR)


def _ensure_rootfs() -> None:
    r = _stage_plan()['rootfs']
    if r['ready']:
        return
    if not r['tarball_exists']:
        _download(r['url'], r['tarball'], r['sha256'])
    os.makedirs(rootfs_dir(), exist_ok=True)
    _run(r['extract_argv'])


def _apt_key_patched() -> bool:
    return _rust_call('desktop_dist_wintc_apt_key_patched', {'rootfs_dir': rootfs_dir()})


def _patch_apt_key(path: str | None = None) -> None:
    target = path or os.path.join(rootfs_dir(), 'usr', 'bin', 'apt-key')
    if _rust_call('desktop_dist_wintc_patch_apt_key', {'path': target}).get('patched'):
        logger.info('[WinTC] guest apt-key patched (seccomp access(2) trap)')


def _guest_proot_argv(fake_root: bool) -> list[str]:
    return _rust_call('desktop_dist_wintc_guest_proot_argv', {
        'cache_dir': cache_dir(), 'rootfs_dir': rootfs_dir(), 'fake_root': fake_root,
    })


def _ensure_guest_libs() -> None:
    g = _stage_plan()['guest_libs']
    if g['ready']:
        return
    _run(g['update_argv'], timeout=900)
    _run(g['install_argv'], timeout=2400)
    with open(g['sentinel'], 'w') as f:
        f.write(str(time.time()))


def _ensure_wine_tree() -> None:
    w = _stage_plan()['wine_tree']
    if not w['ready']:
        if not w['tarball_exists']:
            _download(w['url'], w['tarball'], w['sha256'])
        os.makedirs(w['dest'], exist_ok=True)
        _run(w['extract_argv'])
    _strip_preloaders(w['dest'])


def _preloaders_present(wine_tree: str | None = None) -> bool:
    return _rust_call('desktop_dist_wintc_preloaders_present',
                      {'wine_tree': wine_tree or wine_dir()})


def _strip_preloaders(wine_tree: str | None = None) -> None:
    for p in _rust_call('desktop_dist_wintc_strip_preloaders',
                        {'wine_tree': wine_tree or wine_dir()})['disabled']:
        logger.info('[WinTC] preloader disabled: %s', p)


def _ensure_wineprefix() -> None:
    for d in _guest_wineprefix_host_sides():
        os.makedirs(d, exist_ok=True)


def _wine_argv(*args: str) -> list[str]:
    """The probe-proven wine invocation (traps 2 & 3 baked in)."""
    tree = wine_dir()
    argv = [os.path.join(cache_dir(), 'proot'),
            '-r', rootfs_dir()]
    for b in _PROOT_BINDS:
        argv += ['-b', b]
    argv += ['-b', f'{tree}:{tree}',
             'env', f'WINEPREFIX={_GUEST_WINEPREFIX}',
             os.path.join(tree, 'bin', 'wine')]
    argv += list(args)
    return argv


def wine(*args: str, timeout: int = 1800) -> subprocess.CompletedProcess:
    return _run(_wine_argv(*args), timeout=timeout)


def smoke() -> None:
    out = wine('--version', timeout=300)
    ver = _rust_call('desktop_dist_wintc_smoke_verdict',
                     {'stdout': (out.stdout or b'').decode('utf-8', 'replace')})
    logger.info('[WinTC] smoke ok: %s', ver)


def guest_z(host_path: str) -> str:
    return _rust_call('desktop_dist_wintc_guest_z', {
        'rootfs_dir': rootfs_dir(), 'host_path': host_path, 'cwd': os.getcwd(),
    })


__all__ = ['provision', 'state', 'is_provisioned', 'wine', 'smoke',
           'guest_z', 'cache_dir', 'local_root', 'rootfs_dir', 'wine_dir']
