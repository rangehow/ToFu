"""Safe fallback for model-authored cookie-bearing shell file downloads.

The canonical capability is ``browser_download_url_to_server``. This adapter only
recognizes a narrow legacy model behavior before ``run_command`` spawns: a
single GET-like curl/wget file download carrying cookies.  It discards the
cookie material, reuses the task's explicit browser identity, and invokes the
same acquisition owner as the canonical tool.  It never becomes a general
shell parser or a second transfer implementation.
"""

from __future__ import annotations

from dataclasses import dataclass
import json

from lib.browser.log_safety import text_for_log, url_for_log
from lib.log import get_logger
from lib.project_mod.download_intent import (
    parse_authenticated_download_command,
)
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


@dataclass(frozen=True)
class AuthenticatedDownloadRedirect:
    tool_content: str
    display_command: str
    badge: str
    ok: bool
    receipt: dict | None = None


def _safe_requested_output(value: str) -> str:
    return text_for_log(value or '', max_chars=240) or '[not specified]'


def maybe_redirect_authenticated_download(
    *,
    task: dict,
    cfg: dict,
    command: str,
) -> AuthenticatedDownloadRedirect | None:
    """Redirect one recognized cookie download, block ambiguity, else ``None``."""
    intent = parse_authenticated_download_command(command)
    if intent is None:
        return None

    if intent.block_reason:
        reason = text_for_log(intent.block_reason, max_chars=260)
        spec = _rust_bridge.call(
            'handlers.build_download_redirect_blocked',
            {'downloader': intent.downloader, 'reason': reason},
            sanitize=True,
        )
        logger.warning(
            '[DownloadRedirect] blocked ambiguous cookie-bearing %s '
            'download before shell spawn: %s',
            intent.downloader,
            reason,
        )
        return AuthenticatedDownloadRedirect(
            tool_content=spec['tool_content'],
            display_command=spec['display_command'],
            badge=spec['badge'],
            ok=False,
        )

    from lib.search.search_bridge import bind_search_browser
    from lib.tasks_pkg.handlers.search import _core as search_core

    with bind_search_browser(
            task=task,
            client_id=(cfg or {}).get('browserClientId') or '',
            required_capabilities=('file_export',)):
        result = search_core.download_url_to_server(
            intent.url, owner_user_id=task.get('_userId', '') or '')

    requested_output = _safe_requested_output(intent.requested_output)
    if result.get('error_code'):
        spec = _rust_bridge.call(
            'handlers.build_download_redirect_error',
            {
                'downloader': intent.downloader,
                'error_code': result['error_code'],
                'error_msg': result.get('error_msg'),
                'retryable': bool(result.get('retryable')),
                'next_action': result.get('next_action'),
            },
            sanitize=True,
        )
        logger.info(
            '[DownloadRedirect] canonical acquisition failed for %s: %s',
            url_for_log(intent.url),
            result['error_code'],
        )
        return AuthenticatedDownloadRedirect(
            tool_content=spec['tool_content'],
            display_command=spec['display_command'],
            badge=spec['badge'],
            ok=False,
        )

    spec = _rust_bridge.call(
        'handlers.build_download_redirect_success',
        {
            'downloader': intent.downloader,
            'saved_path': result['saved_path'],
            'size_bytes': int(result.get('size_bytes') or 0),
            'sha256': result.get('sha256') or '',
            'content_type': result.get('content_type') or '',
            'transport': result.get('transport') or '',
            'requested_output': requested_output,
        },
        sanitize=True,
    )
    receipt = spec['receipt']
    logger.info(
        '[DownloadRedirect] safely staged %d bytes via %s for %s',
        receipt['sizeBytes'],
        receipt['transport'],
        url_for_log(intent.url),
    )
    return AuthenticatedDownloadRedirect(
        tool_content=spec['tool_content'],
        display_command=spec['display_command'],
        badge=spec['badge'],
        ok=True,
        receipt=receipt,
    )


__all__ = [
    'AuthenticatedDownloadRedirect', 'maybe_redirect_authenticated_download',
]
