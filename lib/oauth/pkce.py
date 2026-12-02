"""lib/oauth/pkce.py — PKCE (Proof Key for Code Exchange) helpers.

Single-path pure-Rust RFC 7636 authority via `tofu-oauth-cli`.
"""

from lib.log import get_logger
from lib.oauth._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['generate_pkce_codes']


def generate_pkce_codes() -> dict:
    """Generate a PKCE code verifier and challenge pair (RFC 7636)."""
    pair = dict(_rust_call('generate_pkce_codes'))
    logger.debug('[PKCE] Generated codes (verifier_len=%d, challenge_len=%d)',
                 len(pair['code_verifier']), len(pair['code_challenge']))
    return pair
