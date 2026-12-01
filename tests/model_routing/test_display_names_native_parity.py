"""Pure-Rust display-name canonicalization, resolution, and Unicode handling."""
from __future__ import annotations

import random

import pytest

from lib.model_routing import display_names as names

pytestmark = pytest.mark.unit

CASES = [
    ("deepseek-v4.1-flash", "DeepSeek V4.1 Flash"),
    ("gemini-4-carbon", "Gemini 4 Carbon"),
    ("GLM-5.3-Flash", "GLM 5.3 Flash"),
    ("qwen3.7-plus", "Qwen 3.7 Plus"),
    ("MiniMax-M2.5-highspeed", "MiniMax M2.5 Highspeed"),
    ("claude-fable-5-1", "Claude Fable 5.1"),
    ("deepseek-v4.1-flash-1017", "DeepSeek V4.1 Flash 1017"),
    ("gpt-5.6-luna", "GPT 5.6 Luna"),
    ("mistral-large-4-0", "Mistral Large 4.0"),
    ("Hy4 preview", "Hy4 Preview"),
    ("deepseek v3.2", "DeepSeek V3.2"),
    ("Veo 3.1 Fast Generate 001", "Veo 3.1 Fast Generate 001"),
    ("  spaced__out//name  ", "Spaced Out Name"),
    ("brand-v1", "Brand V1"),
    ("v2", "V2"),
    ("001", "001"),
    ("", ""),
]


@pytest.mark.parametrize("value,expected", CASES)
def test_canonical_display_name_is_exact_and_idempotent(value, expected):
    canonical = names.canonical_display_name(value)
    assert canonical == expected
    assert names.canonical_display_name(canonical) == canonical
    if canonical:
        assert names.display_name_issues(canonical, "wire-model-id") == []
    else:
        assert names.display_name_issues(canonical, "wire-model-id") == [
            "display_name.empty"
        ]


def test_resolution_precedence_and_derived_detection():
    assert names.resolve_display_name("deepseek-v4.1-flash", None) == "DeepSeek V4.1 Flash"
    assert names.resolve_display_name("deepseek-v4.1-flash", "My House Model") == "My House Model"
    assert names.is_derived_display_name("DeepSeek V4.1 Flash", "deepseek-v4.1-flash") is True
    assert names.is_derived_display_name("My House Model", "deepseek-v4.1-flash") is False
    assert names.is_derived_display_name("", "deepseek-v4.1-flash") is True


def test_random_ascii_spellings_are_idempotent_and_separator_free():
    rng = random.Random(7)
    alphabet = "abcXYZ019 ._-/"
    for _ in range(300):
        value = "".join(rng.choice(alphabet) for _ in range(rng.randrange(0, 30)))
        canonical = names.canonical_display_name(value)
        assert names.canonical_display_name(canonical) == canonical
        assert "-" not in canonical and "_" not in canonical
        if canonical and canonical != "wire":
            assert names.display_name_issues(canonical, "wire") == []


def test_non_ascii_input_runs_cleanly_in_rust():
    for value, model_id, expected in (
        ("Café Modèle", "café-modèle", "Café Modèle"),
        ("模型 名称", "模型-名称", "模型 名称"),
        ("ＡＢＣ", "abc", "ＡＢＣ"),
    ):
        assert names.canonical_display_name(value) == expected
        assert names.display_name_issues(expected, model_id) == []
        assert names.resolve_display_name(model_id, value) == expected
