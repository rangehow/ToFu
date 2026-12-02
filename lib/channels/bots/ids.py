"""Bot platform identifiers (docs/CHANNELS.md C12) — single-path Rust cutover."""
from __future__ import annotations

from lib.channels._rust_bridge import call as _rust
from lib.channels.model import ThreadKey

_SECONDS_DIGITS = 10
_DIGEST_DIGITS = 22


def encode(provider_id: str) -> str:
    return _rust('channels.bots_ids.encode', {'provider_id': provider_id})['encoded']


def decode(key: str) -> str:
    return _rust('channels.bots_ids.decode', {'key': key})['decoded']


def thread_key(channel: str, kind: str, provider_id: str) -> ThreadKey:
    """The thread of a private chat (``uid``: the user) or a group (``gid``)."""
    res = _rust('channels.bots_ids.thread_key', {
        'channel': channel, 'kind': kind, 'provider_id': provider_id,
    })
    return ThreadKey(res['channel'], res['kind'], res['external_id'])


def peer(thread: ThreadKey) -> str:
    """The provider ID a bot thread addresses."""
    return decode(thread.external_id)


def external_id(seconds: int, provider_message_id: str) -> str:
    return _rust('channels.bots_ids.external_id', {
        'seconds': int(seconds), 'provider_message_id': str(provider_message_id),
    })['external_id']


__all__ = ['decode', 'encode', 'external_id', 'peer', 'thread_key']
