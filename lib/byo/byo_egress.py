"""SSRF egress guard for BYO provider base URLs (pure-Rust backed)."""

from __future__ import annotations

import os
import socket

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)
__all__ = ['EgressDenied', 'validate_egress_url', 'is_egress_allowed']


class EgressDenied(ValueError):
    """Raised when a BYO base_url targets a forbidden address."""


def is_egress_allowed(url: str) -> tuple[bool, str]:
    parsed = _tail_call('byo.egress_parse_url', {
        'url': url or '', 'allow_hosts_raw': os.environ.get('TOFU_BYO_ALLOW_HOSTS') or '',
    }, sanitize=True, strict=False)
    if parsed['decision'] != 'resolve':
        return parsed['decision'] == 'allow', str(parsed['reason'])

    host, port = str(parsed['host']), parsed.get('port')
    remote_sub = False
    if parsed.get('eligible_subscription_origin'):
        from lib.proxy import is_subscription_host
        remote_sub = bool(is_subscription_host(host))

    try:
        infos = socket.getaddrinfo(host, port or None, proto=socket.IPPROTO_TCP)
    except socket.gaierror as e:
        logger.debug('[BYOEgress] DNS resolution failed for %r: %s', host, e)
        return (True, '') if remote_sub else (False, f'DNS resolution failed: {e}')
    if not infos:
        return (True, '') if remote_sub else (False, 'DNS returned no addresses')

    verdict = _tail_call('byo.egress_check_ips', {
        'host': host, 'ips': [str(info[4][0]) for info in infos],
        'block_loopback_raw': os.environ.get('TOFU_BYO_BLOCK_LOOPBACK', ''),
        'block_private_raw': os.environ.get('TOFU_BYO_BLOCK_PRIVATE', ''),
    })
    return bool(verdict['allowed']), str(verdict['reason'])


def validate_egress_url(url: str) -> None:
    allowed, reason = is_egress_allowed(url)
    if not allowed:
        logger.warning('[BYOEgress] denied base_url %r: %s', url, reason)
        raise EgressDenied(str(_tail_call('byo.egress_format_denied', {'reason': reason})))
