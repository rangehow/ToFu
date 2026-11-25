"""The preset-prompt/moderation benchmark reports work, not timing artifacts.

``benchmarks/preset_prompt_moderation.py`` is valid evidence only while its
static prompt is byte-identical across calls (no date/random), its clean
sanitizer output is the input unchanged, and its blocked sample is still
filtered through the same shipped map. Clocks are observations; the structural
flags are the contract.
"""
from __future__ import annotations

import importlib.util
from pathlib import Path

import pytest

pytestmark = pytest.mark.unit

ROOT = Path(__file__).resolve().parents[2]


@pytest.fixture(scope='module')
def benchmark():
    spec = importlib.util.spec_from_file_location(
        'preset_prompt_moderation_measure',
        ROOT / 'benchmarks' / 'preset_prompt_moderation.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_static_prompt_is_byte_stable_and_date_free(benchmark):
    rows = benchmark.measure_static_prompt(samples=1)
    assert set(rows) == set(benchmark._STATIC_CASES)
    for row in rows.values():
        assert row['byte_identical_across_calls'] is True
        assert row['has_volatile_date'] is False
        assert row['bytes'] > 0
        assert row['p50_ms'] >= 0


def test_clean_text_is_unchanged_and_blocked_sample_is_still_filtered(benchmark):
    rows = benchmark.measure_gateway_sanitize([2], samples=1)
    row = rows['2']
    assert row['clean_output_byte_identical'] is True
    assert row['blocked_sample_still_filtered'] is True
    assert row['messages'] == 2
    assert row['no_scope']['n'] == 1
    assert row['steady_reuse']['n'] == 1
