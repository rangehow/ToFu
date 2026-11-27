"""Provider-error examples are fixture data and retain their stream oracle.

The stream golden generator is tracked Python under packages/, so the
hardware-policy source scan also sees it. Provider replies belong under the
crate's tests/fixtures; they must still produce the same raw SSE and projected
errors as the committed differential corpus.
"""

from __future__ import annotations

import json
from pathlib import Path
import runpy

import pytest


pytestmark = pytest.mark.unit

ROOT = Path(__file__).resolve().parents[2]
CRATE = ROOT / 'packages' / 'tofu-core-rs'
FIXTURES = CRATE / 'tests' / 'fixtures'


@pytest.mark.parametrize('name', [
    'openai_error_subscription_capacity_no_reset',
    'openai_error_subscription_400',
    'openai_error_subscription_other_status',
])
def test_provider_error_fixture_preserves_stream_oracle(name):
    provider_errors = json.loads(
        (FIXTURES / 'stream_provider_error_inputs.json').read_text(encoding='utf-8'))
    assert set(provider_errors) == {
        'openai_error_subscription_capacity_no_reset',
        'openai_error_subscription_400',
        'openai_error_subscription_other_status',
    }
    golden = json.loads((FIXTURES / 'stream_golden.json').read_text(encoding='utf-8'))
    expected = next(case for case in golden['cases'] if case['name'] == name)
    generator = runpy.run_path(str(CRATE / 'scripts' / 'gen_stream_golden.py'))
    actual = dict(generator['openai_error_branch_cases']())[name]
    fixture_sse = generator['sse']({'error': provider_errors[name]})
    assert actual == fixture_sse == expected['sse']
    assert generator['project'](expected['protocol'], expected['model'], actual) == expected['expected']
