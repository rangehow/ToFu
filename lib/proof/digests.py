"""Canonical content addressing for proof bundles (Rust-backed)."""

from __future__ import annotations

from lib.server_boot._tail_bridge import call as _tail_call


def canonical_bytes(value) -> bytes:
    return str(_tail_call('proof.canonical_json', {'value': value})).encode('utf-8')


def sha256_digest(value) -> str:
    return str(_tail_call('proof.sha256_digest', {'value': value}))


def bundle_id(bundle_without_id: dict) -> str:
    return str(_tail_call('proof.bundle_id', {'bundle': bundle_without_id}))
