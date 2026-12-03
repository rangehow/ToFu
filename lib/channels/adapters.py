"""Channel adapters an overlay installs (entry-point group ``tofu.channel_adapters``)."""
from __future__ import annotations

import threading

from lib.channels.model import ChannelError
from lib.log import get_logger
from tofu_extensions import extension_entry_points

logger = get_logger(__name__)
CHANNEL_ADAPTER_GROUP = 'tofu.channel_adapters'
_cache: dict[str, object] | None = None
_lock = threading.Lock()


def installed_channel_adapters() -> dict[str, object]:
    global _cache
    with _lock:
        if _cache is None:
            adapters: dict[str, object] = {}
            for entry in extension_entry_points(CHANNEL_ADAPTER_GROUP):
                try:
                    adapter = entry.load()
                    adapters.setdefault(adapter.channel, adapter)
                except Exception as exc:
                    logger.warning('[Channels] channel adapter %r failed to load: %s',
                                   getattr(entry, 'name', '?'), exc, exc_info=True)
            _cache = adapters
        return dict(_cache)


def channel_adapter(channel: str):
    return installed_channel_adapters().get(channel)


def require_channel_adapter(channel: str):
    adapter = channel_adapter(channel)
    if adapter is None:
        raise ChannelError('channel_unavailable', f'The {channel} channel is not installed on this server')
    return adapter


def clear_channel_adapter_cache() -> None:
    global _cache
    with _lock:
        _cache = None


__all__ = ['CHANNEL_ADAPTER_GROUP', 'channel_adapter', 'clear_channel_adapter_cache',
           'installed_channel_adapters', 'require_channel_adapter']
