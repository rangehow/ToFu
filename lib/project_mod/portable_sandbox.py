"""Portable, zero-privilege command sandbox for *restricted* agent runs.

Design goal: the project must run **no matter which server it is migrated
to** — a locked-down shared cluster (no namespaces, no container runtime)
AND a permissive host (real bwrap/podman) — without per-host configuration
or privileged setup requests.

We therefore use **strongest-available-wins** layering, all gated on the
``abs_path_guard`` restricted-context flag so the chatui *product* (local
desktop / CLI) is completely unaffected:

  Layer 2 (always available, no privilege): wrap the command so that
    * ``HOME`` / ``TMPDIR`` point INSIDE the workspace (so ``~``, pip, git,
      pytest scratch all stay contained), and
    * a generated shim dir is prepended to ``PATH`` whose ``rm`` / ``rmdir``
      / ``unlink`` / ``mv`` refuse any ABSOLUTE target resolving outside the
      workspace. This catches the shell-delete failure mode (the one a weak
      model actually hits) on every POSIX host.

  Layer 3 (opportunistic, only if the host allows it): if a real sandbox
    binary works here (bwrap → podman → proot, probed once and cached),
    wrap the command in it with a workspace-only writable bind + read-only
    rootfs. On a locked host the probe fails and we silently fall back to
    Layer 2.

HONEST SCOPE: Layer 2 is a guard-rail, not a kernel boundary — a determined
adversary can bypass a PATH ``rm`` shim (e.g. ``python -c "os.unlink(...)"``
or calling ``/bin/rm`` by absolute path). It is fully sufficient for the
real threat (a weak/misaligned model flailing with ``rm -rf``), and it is
100% portable. Layer 3 provides a genuine boundary ONLY where the host
permits namespaces. The command-level delete guard in ``tools.py``
(``_is_catastrophic_delete``) remains the always-on first line and DOES
cover the ``/bin/rm``-by-absolute-path and python-unlink-via-shell cases it
can parse.
"""
from __future__ import annotations

import os
import subprocess
import threading

from lib.log import get_logger
from lib.project_mod import _rust_bridge

logger = get_logger(__name__)

# Opt-out escape hatch (set to '0' to disable the portable wrapper entirely).
_ENABLED = os.environ.get('TOFU_PORTABLE_SANDBOX', '1').strip().lower() not in (
    '0', 'false', 'no', 'off')

# Layer-3 backend probe is done once and cached.
_BACKEND_LOCK = threading.Lock()
_BACKEND_PROBED = False
_BACKEND: str | None = None   # 'bwrap' | 'podman' | None  (proot handled separately)


# ──────────────────────────────────────────────────────────────────
#  Layer 3: opportunistic real-isolation backend probe
# ──────────────────────────────────────────────────────────────────

def _probe_backend() -> str | None:
    """Return the strongest working isolation backend on THIS host, or None.

    Probed once (cached). We don't just check ``which`` — we actually run a
    trivial command, because on locked-down hosts the binary may exist but
    fail at namespace-creation time (the exact situation that makes a static
    'is it installed?' check misleading)."""
    global _BACKEND_PROBED, _BACKEND
    with _BACKEND_LOCK:
        if _BACKEND_PROBED:
            return _BACKEND
        _BACKEND_PROBED = True
        _BACKEND = None

        # bwrap: cleanest user-namespace sandbox when the kernel allows it.
        if _which('bwrap'):
            try:
                r = subprocess.run(
                    ['bwrap', '--ro-bind', '/', '/', '--dev', '/dev',
                     '--bind', '/tmp', '/tmp', 'true'],
                    capture_output=True, timeout=10)
                if r.returncode == 0:
                    _BACKEND = 'bwrap'
                    logger.info('[portable_sandbox] backend: bwrap (real isolation)')
                    return _BACKEND
            except Exception as e:
                logger.debug('[portable_sandbox] bwrap probe failed: %s', e)

        # podman rootless: heavier, but a genuine boundary where available.
        if _which('podman'):
            try:
                r = subprocess.run(['podman', 'info'], capture_output=True, timeout=20)
                if r.returncode == 0:
                    _BACKEND = 'podman'
                    logger.info('[portable_sandbox] backend: podman (real isolation)')
                    return _BACKEND
            except Exception as e:
                logger.debug('[portable_sandbox] podman probe failed: %s', e)

        logger.info('[portable_sandbox] no namespace backend usable on this host '
                    '— using portable Layer-2 guard (HOME/TMPDIR jail + rm shim)')
        return _BACKEND


def _which(binary: str) -> str | None:
    return _rust_bridge.call('ps_which', {'binary': binary, 'path_env': os.environ.get('PATH', '')})


_SHIMMED = {'rm': 'remove', 'rmdir': 'remove', 'unlink': 'remove', 'mv': 'move'}


def _ensure_shim_dir(workspace: str) -> str | None:
    """Create (idempotently) the per-workspace shim bin dir and return it (Rust)."""
    res = _rust_bridge.call('ps_ensure_shim_dir', {
        'workspace': workspace, 'path_env': os.environ.get('PATH', ''),
    })
    if res.get('error'):
        logger.warning('[portable_sandbox] shim dir setup failed (%s) — '
                       'falling back to command-guard only', res['error'])
    return res.get('shim_dir')


def _real_binary(name: str) -> str | None:
    """Resolve the real system binary, skipping our own shim dir (Rust)."""
    return _rust_bridge.call('ps_real_binary', {'name': name, 'path_env': os.environ.get('PATH', '')})


def prepare_env(env: dict, workspace: str) -> dict:
    """Mutate *env* in place for a restricted run (Rust)."""
    if not _ENABLED or not workspace:
        return env
    res = _rust_bridge.call('ps_prepare_env', {
        'existing_path': env.get('PATH', ''), 'workspace': workspace,
        'host_path': os.environ.get('PATH', ''),
    })
    if res.get('tmp_error'):
        logger.debug('[portable_sandbox] workspace TMPDIR setup failed (%s) — '
                     'leaving temp env unchanged', res['tmp_error'])
    if res.get('shim_error'):
        logger.warning('[portable_sandbox] shim dir setup failed (%s) — '
                       'falling back to command-guard only', res['shim_error'])
    env.update(res.get('updates') or {})
    return env


def wrap_command(
    full_command: str,
    workspace: str,
    *,
    writable_cache_dir: str | None = None,
) -> str:
    """Wrap *full_command* with a real-isolation backend IF one works on this host (Rust)."""
    if not _ENABLED or not workspace:
        return full_command
    if _probe_backend() == 'bwrap':
        res = _rust_bridge.call('ps_wrap_bwrap', {
            'full_command': full_command, 'workspace': workspace,
            'writable_cache_dir': writable_cache_dir, 'current_uid': os.getuid(),
        })
        if res.get('unsafe_cache_dir'):
            logger.warning('[portable_sandbox] refused unsafe writable cache bind: %s',
                           writable_cache_dir)
        return res['command']
    return full_command


def status() -> dict:
    """Introspection helper for logging/tests."""
    return {
        'enabled': _ENABLED,
        'backend': _probe_backend(),
        'shimmed': sorted(_SHIMMED),
    }
