"""Explicit portfolio submission policy, separate from generic venue support (Rust-backed)."""
from __future__ import annotations

import hashlib
import json
from pathlib import Path

from lib.research import _rust_bridge as _rb

OWNER_CCF_A = 'owner-ccf-a'
EVIDENCE_PATH = Path(__file__).with_name('ccf_official_list.json')


def assess(policy: str | None, venue: str, *, commitment_venue: str | None = None,
           paper_type: str | None = None, evidence: dict | None = None) -> dict:
    """Return auditable readiness, never assign a tier from model memory."""
    if policy is not None and evidence is None:
        evidence = json.loads(EVIDENCE_PATH.read_text(encoding='utf-8'))
        if evidence.get('status') == 'verified':
            from .venue_registry import http_download
            try:
                raw, _ = http_download(evidence['source']['url'])
                if hashlib.sha256(raw).hexdigest() != evidence['source'].get('sha256'):
                    evidence = {**evidence, 'status': 'unverifiable'}
            except (OSError, ValueError, RuntimeError):
                evidence = {**evidence, 'status': 'unavailable'}
    return _rb.call(
        'longform_assess_portfolio',
        {
            'policy': policy,
            'venue': venue,
            'commitment_venue': commitment_venue,
            'paper_type': paper_type,
            'evidence': evidence or {},
        },
        sanitize=True,
    )
