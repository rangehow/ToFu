"""lib.presence.conflict — notify-only file-set overlap detection backed by Rust."""
from __future__ import annotations

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)
_short = lambda s, n=8: (s or '')[:n]


def _peer_key(peer: dict) -> str:
    return _tail_call('presence.peer_key', {'conv_id': peer.get('convId') or '', 'agent_id': peer.get('agentId') or ''})


def _peer_label(peer: dict) -> str:
    return _tail_call('presence.peer_label', {'peer': peer}, sanitize=True, strict=False)


def detect_overlaps(peers: list[dict], *, exclude_key: str | None = None) -> list[dict]:
    advisories = _tail_call('presence.detect_overlaps', {'peers': peers, 'exclude_key': exclude_key}, sanitize=True, strict=False)
    for adv in advisories:
        logger.info('[presence-overlap] path=%s peers=%s', adv['path'], ','.join(adv['peers']))
    return advisories
