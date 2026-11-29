"""Native display-name canonicalization matches the Python oracle."""
from __future__ import annotations

import random

import pytest

from lib.model_routing import display_names as names

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(names._native is None,
                       reason='native model-routing extension absent'),
]

CASES = [
    'deepseek-v4.1-flash',
    'gemini-4-carbon',
    'GLM-5.3-Flash',
    'qwen3.7-plus',
    'MiniMax-M2.5-highspeed',
    'claude-fable-5-1',
    'deepseek-v4.1-flash-1017',
    'gpt-5.6-luna',
    'mistral-large-4-0',
    'Hy4 preview',
    'deepseek v3.2',
    'Veo 3.1 Fast Generate 001',
    '  spaced__out//name  ',
    'brand-v1',
    'v2',
    '001',
    '',
]


@pytest.mark.parametrize('value', CASES)
def test_canonical_and_issues_match_python(value):
    assert (names.canonical_display_name(value)
            == names._python_canonical_display_name(value))
    assert (names.display_name_issues(value, 'wire-model-id')
            == names._python_display_name_issues(value, 'wire-model-id'))


@pytest.mark.parametrize('declared', [
    None, '', 'deepseek-v4.1-flash', 'Deepseek V4.1 Flash',
    'Mistral Large 4', 'GPT-5.6 Luna', 'My House Model', 'GLM-5.3',
])
def test_resolution_matches_python(declared):
    for model_id in ('deepseek-v4.1-flash', 'gpt-5.6-luna',
                     'deepseek-flash', 'mistral-large-4-0', 'glm-5.3'):
        assert (names.resolve_display_name(model_id, declared)
                == names._python_resolve_display_name(model_id, declared))
        if isinstance(declared, str):
            assert (names.is_derived_display_name(declared, model_id)
                    == names._python_is_derived_display_name(declared, model_id))


def test_random_ascii_spellings_match_python():
    rng = random.Random(7)
    alphabet = 'abcXYZ019 ._-/'
    for _ in range(2000):
        value = ''.join(rng.choice(alphabet) for _ in range(rng.randrange(0, 30)))
        assert (names.canonical_display_name(value)
                == names._python_canonical_display_name(value)), value
        assert (names.display_name_issues(value, 'wire')
                == names._python_display_name_issues(value, 'wire')), value


def test_non_ascii_input_still_uses_the_python_oracle():
    for value, model_id in (
        ('Café Modèle', 'café-modèle'),
        ('模型 名称', '模型-名称'),
        ('ＡＢＣ', 'abc'),
    ):
        assert (names.canonical_display_name(value)
                == names._python_canonical_display_name(value))
        assert (names.display_name_issues(value, model_id)
                == names._python_display_name_issues(value, model_id))
        assert (names.resolve_display_name(model_id, value)
                == names._python_resolve_display_name(model_id, value))
