"""Recognize cookie-authenticated shell file downloads before subprocess spawn.

Single-path Rust cutover backed by `packages/tofu-project/src/download_intent.rs`.
"""

from __future__ import annotations

from dataclasses import dataclass

from lib.project_mod import _rust_bridge


@dataclass(frozen=True)
class AuthenticatedDownloadIntent:
    downloader: str
    url: str
    requested_output: str
    block_reason: str = ''

    @property
    def redirectable(self) -> bool:
        return bool(self.url) and not self.block_reason


def parse_authenticated_download_command(
    command: str,
) -> AuthenticatedDownloadIntent | None:
    """Return a narrow cookie-bearing file-download intent, else ``None``."""
    source = str(command or '').strip()
    if not source:
        return None
    raw = _rust_bridge.call('parse_authenticated_download_command', {'command': source})
    if raw is None:
        return None
    return AuthenticatedDownloadIntent(
        downloader=raw['downloader'],
        url=raw['url'],
        requested_output=raw['requested_output'],
        block_reason=raw.get('block_reason', ''),
    )


__all__ = [
    'AuthenticatedDownloadIntent', 'parse_authenticated_download_command',
]
