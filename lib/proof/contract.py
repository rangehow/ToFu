"""Wire authority loader and validator for ``deliverable_proof_v1`` (Rust-backed)."""

from __future__ import annotations

import json
from functools import lru_cache
from pathlib import Path

from .errors import _call_proof


@lru_cache(maxsize=1)
def schema() -> dict:
    return json.loads(
        (Path(__file__).resolve().parents[2]
         / 'contracts/deliverable_proof_v1.schema.json').read_text())


def limit(name: str) -> int:
    return int(_call_proof('proof.limit', {'name': name}))


def validate_bundle(value: dict) -> dict:
    _call_proof('proof.validate_bundle', {'bundle': value})
    return value
