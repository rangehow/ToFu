"""Operator-facing ready report emitted after application startup succeeds."""

from __future__ import annotations

import logging
import os
import sys
import time
from collections.abc import Callable, Mapping
from typing import Any

from lib.runtime._rust_bridge import call as _rust_call


def _display_url_host(bind_host: str) -> str:
    """Turn a listener address into a browser-copyable URL host."""
    return _rust_call('server.boot_report.display_url_host', {'bind_host': str(bind_host or '')})


def announce_server_ready(
    *, host: str, port: int, tls_enabled: bool, configured_cert: bool,
    tls_requested: bool, behind_proxy: bool, force_no_tls: bool,
    vscode_proxy: str, feishu_ok: bool, mcp_config: Mapping[str, Any],
    auth_mode: str, bootstrap_token: str, boot_started_at: float,
    data_root: str, boot: Callable[..., Any],
    logger: logging.Logger, boot_logger: logging.Logger,
) -> str:
    """Publish readiness only after the native Quart startup hook completed."""
    from lib.version import __version__

    banner = _rust_call('server.boot_report.render_ready_banner', {
        'version': __version__, 'host': host, 'port': int(port),
        'tls_enabled': bool(tls_enabled), 'configured_cert': bool(configured_cert),
        'tls_requested': bool(tls_requested), 'behind_proxy': bool(behind_proxy),
        'force_no_tls': bool(force_no_tls), 'vscode_proxy': vscode_proxy or '',
        'feishu_ok': bool(feishu_ok), 'mcp_count': len(mcp_config or ()),
        'auth_mode': auth_mode or '', 'bootstrap_token': bootstrap_token or '',
        'boot_elapsed_s': time.time() - boot_started_at,
    })
    logger.info('Server starting\n%s', banner)

    try:
        from lib.llm.cache import CACHE_FIX_GEN
        try:
            from lib import boot_identity
            boot_id = boot_identity.BOOT_ID
        except Exception as exc:
            boot_logger.debug('[BootIdentity] boot id unavailable: %s', exc)
            boot_id = '?'
        boot('[CacheFixGen] CACHE_FIX_GEN=%d pid=%d bootId=%s (in-memory)' % (CACHE_FIX_GEN, os.getpid(), boot_id))
        try:
            from lib.llm.cache import _mid_placement_mode
            boot('[CacheMidMode] TOFU_CACHE_MID_MODE=%s pid=%d bootId=%s (in-memory)'
                 % (_mid_placement_mode(), os.getpid(), boot_id))
        except Exception as exc:
            boot_logger.warning('[CacheMidMode] self-report failed: %s', exc)
    except Exception as exc:
        boot_logger.warning('[CacheFixGen] self-report failed: %s', exc)

    try:
        from lib import boot_identity
        fp = boot_identity.code_fingerprint()
        boot('[CodeFingerprint] head=%s dirty=%s digest=%s' % (fp.get('head'), fp.get('dirty'), fp.get('digest')))
    except Exception as exc:
        boot_logger.warning('[CodeFingerprint] self-report failed: %s', exc)

    try:
        os.unlink(os.path.join(data_root, '.reexec_in_progress'))
    except FileNotFoundError as exc:
        boot_logger.debug('[Update] no re-exec marker to clear: %s', exc)
    except Exception as exc:
        boot_logger.debug('[Update] re-exec marker clear failed: %s', exc)

    boot('Ready — handing off to Hypercorn.')
    try:
        from lib.logging_pkg.log_record_values import text_value
        sys.stderr.write(f'\n{text_value(banner)}\n\n')
        sys.stderr.flush()
    except Exception as exc:
        boot_logger.debug('[Server] ready banner console echo failed: %s', exc)
    return banner


__all__ = ['announce_server_ready']
