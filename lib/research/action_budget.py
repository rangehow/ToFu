"""Explicit cumulative policy for research actions (Rust-backed); zero keeps progress unbounded."""
from __future__ import annotations

from copy import deepcopy
from functools import lru_cache
import json
from pathlib import Path

from lib.research import _rust_bridge as _rb


@lru_cache(maxsize=1)
def _schema():
    path = Path(__file__).resolve().parents[2] / 'contracts/research_action_observation_v1.schema.json'
    return json.loads(path.read_text())['$defs']['actionLogicalBudget']


def action_logical_budget_schema():
    return deepcopy(_schema())


def normalize_action_logical_budget(value=None):
    return _rb.call('research_normalize_action_logical_budget', {'value': value}, sanitize=True)
