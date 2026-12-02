"""微信 ClawBot iLink HTTP protocol: headers, trusted hosts, message text (C12, single-path Rust cutover)."""
from __future__ import annotations

import base64
import secrets
from typing import Any

from lib.channels._rust_bridge import call as _rust
from lib.channels.model import WECHAT


def client_version() -> str:
    return _rust('channels.wechat.client_version', {})['version']


def app_headers() -> dict[str, str]:
    return {'iLink-App-Id': WECHAT['appId'], 'iLink-App-ClientVersion': client_version()}


def bot_headers(token: str) -> dict[str, str]:
    uin = base64.b64encode(str(secrets.randbits(32)).encode('ascii')).decode('ascii')
    return {**app_headers(), 'AuthorizationType': 'ilink_bot_token', 'X-WECHAT-UIN': uin,
            **({'Authorization': f'Bearer {token}'} if token else {})}


def base_info() -> dict[str, str]:
    return {'channel_version': WECHAT['channelVersion'], 'bot_agent': 'Tofu/1.0'}


def trusted_base(url: str, configured: str) -> str | None:
    return _rust('channels.wechat.trusted_base', {'url': url or '', 'configured': configured or ''})['base']


def send_refusal(code: Any, detail: Any = '') -> tuple[str, str] | None:
    ref = _rust('channels.wechat.send_refusal', {'code': code, 'detail': detail})['refusal']
    return (ref[0], ref[1]) if ref is not None else None


def message_text(items: Any) -> str:
    return _rust('channels.wechat.message_text', {
        'items': list(items) if isinstance(items, (list, tuple)) else [],
    })['text']


__all__ = ['app_headers', 'base_info', 'bot_headers', 'client_version', 'message_text', 'send_refusal',
           'trusted_base']
