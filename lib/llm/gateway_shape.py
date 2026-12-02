"""Declared gateway request shapes for the Anthropic Messages wire (Rust-backed)."""
from __future__ import annotations

import os

from lib.llm._rust_bridge import call as _rust_call
from lib.provider.gateway_profiles import gateway_trait


def apply_gateway_anthropic_shape(body: dict, base_url) -> dict:
    """Make ``body['system']`` start with the gateway's declared identity."""
    declared = gateway_trait('anthropic_system_identity', base_url=base_url)
    if not declared:
        return body
    updated = _rust_call("wire_apply_gateway_anthropic_shape", {
        "body": body,
        "identity": declared['text'],
        "accepted_prefix": declared['accepted_prefix'],
    })
    body['system'] = updated['system']
    return body


def gateway_anthropic_headers(base_url) -> dict:
    """Headers the gateway's profile requires: its working-directory header, if declared."""
    header = gateway_trait('working_directory_header', base_url=base_url)
    return {header: os.getcwd() or '/'} if header else {}


__all__ = ['apply_gateway_anthropic_shape', 'gateway_anthropic_headers']
