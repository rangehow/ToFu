"""Executable spec for creator identity attribution.

Relay providers (Bedrock, Azure, Vertex, NIM, DashScope) re-publish other
creators' models under decorated ids. These pins fix the stripping,
attribution and dedupe-key rules the directory and the catalog cleanup rely
on.
"""

from __future__ import annotations

import pytest

from lib.model_catalog._creator_identity import (
    brand_family,
    canonical_key,
    creator_family,
    has_regional_prefix,
    is_creator_row,
    strip_creator_namespace,
    strip_provider_resource_prefix,
    strip_routing_decoration,
)
from lib.model_catalog._score_matching import match_model, normalize_name


pytestmark = pytest.mark.unit


@pytest.mark.parametrize('raw,expected', [
    # Bedrock regional + namespace + revision markers.
    ('au.anthropic.claude-opus-4-6-v1', 'claude-opus-4-6'),
    ('global.anthropic.claude-opus-5', 'claude-opus-5'),
    ('us.anthropic.claude-haiku-4-5-20251001-v1:0',
     'claude-haiku-4-5-20251001'),
    ('anthropic.claude-opus-4-1-20250805-v1:0', 'claude-opus-4-1-20250805'),
    ('openai.gpt-5.6-sol', 'gpt-5.6-sol'),
    ('amazon.nova-pro-v1:0', 'nova-pro'),
    ('xai.grok-4.6', 'grok-4.6'),

    ('x-ai/grok-4.7', 'grok-4.7'),
    ('x-ai/grok-4.20-multi-agent', 'grok-4.20-multi-agent'),
    # Publisher path segments (NIM / DashScope style).
    ('deepseek-ai/DeepSeek-V3', 'DeepSeek-V3'),
    ('meta/llama-3-8b-instruct', 'llama-3-8b-instruct'),
    ('qwen/qwen3-235b-a22b', 'qwen3-235b-a22b'),
    ('openbmb/MiniCPM-V-4.6', 'MiniCPM-V-4.6'),
    ('google/gemma-2-2b-it', 'gemma-2-2b-it'),

    ('zai.glm-5', 'glm-5'),
    ('zai-org/glm-5-maas', 'glm-5'),
    ('stepfun-ai/step-3.7-flash', 'step-3.7-flash'),
    ('minimaxai/minimax-m2.7', 'minimax-m2.7'),
    ('meta/muse-glimmer-30b', 'muse-glimmer-30b'),
    ('mistralai/ministral-14b-instruct-2512',
     'ministral-14b-instruct-2512'),
    # Vertex snapshot markers.
    ('claude-opus-4-1@20250805', 'claude-opus-4-1'),
    ('gemini-2.5-pro@default', 'gemini-2.5-pro'),
    # Google's OpenAI-compatible listing names the API resource collection.
    ('models/gemini-2.5-pro', 'gemini-2.5-pro'),
    ('models/gemini-2.5-pro@default', 'gemini-2.5-pro'),
    ('models/aqa', 'aqa'),
    ('models', 'models'),
    ('models/', 'models/'),
    # First-party ids pass through untouched — including bare ``-vN`` model
    # names that only strip once relay decoration was seen.
    ('deepseek-v3', 'deepseek-v3'),
    ('deepseek-v3-0324', 'deepseek-v3-0324'),
    ('qwen2.5-7b-instruct', 'qwen2.5-7b-instruct'),
    ('gpt-4o', 'gpt-4o'),
    ('claude-haiku-4-5-20251001', 'claude-haiku-4-5-20251001'),
    ('glm-4.5v', 'glm-4.5v'),
    ('', ''),
    (None, ''),
])
def test_strip_routing_decoration(raw, expected):
    assert strip_routing_decoration(raw) == expected


@pytest.mark.parametrize('raw,expected', [
    ('models/gemini-2.5-pro', 'gemini-2.5-pro'),
    ('models/aqa', 'aqa'),
    ('cerebras-llama-4', 'cerebras-llama-4'),
    ('models', 'models'),
    ('models/', 'models/'),
    ('', ''),
    (None, ''),
])
def test_strip_provider_resource_prefix_removes_only_the_api_collection(raw, expected):
    assert strip_provider_resource_prefix(raw) == expected


# Publisher namespaces of creators that no hand-kept list names. The family
# taxonomy attributes the namespace and the bare id to the same creator.
AGREEING_NAMESPACES = [
    ('thinkingmachines/inkling-2-small', 'inkling-2-small', 'thinkingmachines'),
    ('thinkingmachines/thinkingmachines/inkling', 'inkling', 'thinkingmachines'),
    ('z-ai/glm-5.3-flashx-legal', 'glm-5.3-flashx-legal', 'zhipu'),
    ('inclusionai/ling-3.1-flash', 'ling-3.1-flash', 'bailing'),
    ('xiaomi/mimo-v2.6-pro', 'mimo-v2.6-pro', 'xiaomi'),
    ('bytedance-seed/seed-2.0-lite', 'seed-2.0-lite', 'bytedance'),
    ('meituan/longcat-2.0', 'longcat-2.0', 'meituan'),
    ('perplexity/sonar-pro-search', 'sonar-pro-search', 'perplexity'),
    ('meta-llama/llama-3.1-8b-instruct', 'llama-3.1-8b-instruct', 'meta'),
]


@pytest.mark.parametrize(('raw', 'bare', 'family'), AGREEING_NAMESPACES)
def test_an_agreeing_publisher_namespace_is_creator_decoration(raw, bare, family):
    """OpenRouter spells a creator's own id under the creator's namespace;
    kept, the namespace minted a second identity of one trained model."""
    assert strip_routing_decoration(raw) == bare
    assert strip_creator_namespace(raw) == bare
    assert creator_family(raw) == creator_family(bare) == family
    assert canonical_key(raw) == canonical_key(bare)


@pytest.mark.parametrize('raw', [
    'aion-labs/aion-3.5',      # unattributed: the namespace is the only creator evidence
    'xiaomi/glm-5',            # the namespace and the id name different creators
    'xiaomi.mimo-v2.6-pro',    # a dot separator is not a publisher path
    'perceptron/perceptron-mk1.5',
])
def test_a_namespace_without_agreeing_evidence_is_kept(raw):
    assert strip_creator_namespace(raw) == raw
    assert strip_routing_decoration(raw) == raw


@pytest.mark.parametrize(('raw', 'expected'), [
    ('zai-org/glm-5-maas', 'glm-5-maas'),
    ('au.anthropic.claude-opus-4-6-v1', 'au.anthropic.claude-opus-4-6-v1'),
    ('x-ai/grok-4.7', 'grok-4.7'),
    ('google/gemma-2-2b-it', 'gemma-2-2b-it'),
])
def test_strip_creator_namespace_removes_only_leading_creator_namespaces(raw, expected):
    """Re-keying stored rows needs the namespace-only part of the decoration
    strip: channel suffixes and regional prefixes keep their spelling."""
    assert strip_creator_namespace(raw) == expected


@pytest.mark.parametrize('raw,expected', [
    ('us.anthropic.claude-opus-5', True),
    ('global.openai.gpt-5.6-sol', True),
    ('anthropic.claude-opus-5', False),
    ('claude-opus-5', False),
    ('gpt-4o', False),
])
def test_has_regional_prefix(raw, expected):
    assert has_regional_prefix(raw) is expected


def test_canonical_key_unifies_creator_and_relay_skus():
    expected = canonical_key('claude-haiku-4-5')
    assert canonical_key('claude-haiku-4-5-20251001') == expected
    assert canonical_key('anthropic.claude-haiku-4-5-20251001-v1:0') == expected
    assert canonical_key('global.anthropic.claude-haiku-4-5') == expected
    assert canonical_key('claude-haiku-4-5@20251001') == expected

    gpt4o = canonical_key('gpt-4o')
    assert canonical_key('gpt-4o-2024-08-06') == gpt4o
    assert canonical_key('openai.gpt-4o') == gpt4o


    assert canonical_key('x-ai/grok-4.7') == canonical_key('grok-4.7')
    assert canonical_key('x-ai/grok-4.20-multi-agent') == canonical_key('grok-4.20-multi-agent')

    # Publisher namespaces and relay-only channel suffixes are not public
    # model identity. The creator spelling, Z.AI/Model-as-a-Service spellings,
    # and a provider-qualified spelling collapse onto one logical key.
    assert canonical_key('zai.glm-5') == canonical_key('glm-5')
    assert canonical_key('zai-org/glm-5-maas') == canonical_key('glm-5')
    assert canonical_key('stepfun-ai/step-3.7-flash') == canonical_key(
        'step-3.7-flash')
    assert canonical_key('deepseek-v3.2-maas') == canonical_key(
        'deepseek-v3.2')
    assert canonical_key('meta/muse-glimmer-30b') == canonical_key(
        'muse-glimmer-30b')
    # Six-digit version months distinguish models and must survive.
    assert canonical_key('deepseek-v3') != canonical_key('deepseek-v3-0324')
    assert canonical_key('kimi-k2-0711') != canonical_key('kimi-k2')


@pytest.mark.parametrize('raw,expected', [
    ('anthropic.claude-opus-5', 'anthropic'),
    ('global.anthropic.claude-opus-5', 'anthropic'),
    ('openai.gpt-5.6-sol', 'openai'),
    ('gpt-4o-2024-08-06', 'openai'),

    ('codex-mini', 'openai'),
    ('text-embedding-3-large', 'openai'),
    ('deep-research-preview-04-2026', 'openai'),
    ('xai.grok-4.6', 'xai'),
    ('amazon.nova-pro-v1:0', 'amazon'),
    ('deepseek-ai/DeepSeek-V3', 'deepseek'),
    ('qwen/qwen3-235b-a22b', 'alibaba'),

    ('qvq-max', 'alibaba'),
    ('meta/llama-3-8b-instruct', 'meta'),

    ('meta/muse-glimmer-30b', 'meta'),

    ('meta/esmfold', 'meta'),
    ('nvidia/usdcode', 'nvidia'),
    ('openai/whisper-large-v3', 'openai'),
    ('upstage/solar-10.7b-instruct', 'upstage'),
    ('deepseek.r1-v1:0', 'deepseek'),
    ('us.deepseek.r1-v1:0', 'deepseek'),
    ('muse-spark-1.2', 'meta'),
    ('muse-spark-1.2-contributor', 'meta'),
    ('zai.glm-5', 'zhipu'),
    ('zai-org/glm-5-maas', 'zhipu'),
    ('stepfun-ai/step-3.7-flash', 'stepfun'),
    ('minimaxai/minimax-m2.7', 'minimax'),
    ('mistralai/ministral-14b-instruct-2512', 'mistral'),

    ('labs-devstral-small-2512', 'mistral'),
    ('lyria-3-pro-preview', 'google'),
    ('models/gemini-4-argon', 'google'),
    ('models/aqa', None),
    ('google/gemma-2-2b-it', 'google'),
    ('phi-4', 'microsoft'),
    ('minimax-m2.5', 'minimax'),
    ('kimi-k2-0711', 'moonshot'),
    ('glm-4.6', 'zhipu'),
    ('hy4-preview', 'tencent'),
    ('hy3', 'tencent'),
    ('hy-mt2-7b', 'tencent'),
    ('hunyuan-2.0-thinking-20251109', 'tencent'),
    ('tencent/hunyuan-large', 'tencent'),
    ('doubao-seed-1-6', 'bytedance'),
    ('Ling-1T', 'bailing'),
    ('openbmb/minicpm5-1b', 'openbmb'),
    ('minicpm-v-4-6-1-3b', 'openbmb'),
    ('siliconflow/minicpm5-1b', 'openbmb'),
    # ink**ling** contains 'ling' but is Thinking Machines, not Ant Group.
    ('thinkingmachines/inkling', 'thinkingmachines'),
    ('inkling', 'thinkingmachines'),
    ('some-unrelated-model', None),
    ('', None),
])
def test_creator_family(raw, expected):
    assert creator_family(raw) == expected


def _aa_row(name: str, slug: str, creator: str) -> dict:
    keys = {normalize_name(name), normalize_name(slug)} - {''}
    return {'aa_name': name, 'aa_slug': slug, '_keys': keys,
            '_creator_keys': {normalize_name(creator)} - {''}}


def test_match_model_bridges_external_creator_spellings():
    """AA labels creators by its own names (SpaceXAI for Grok, InclusionAI
    for Ling/Ring, OpenBMB for MiniCPM); the family brand table must bridge
    them to the canonical creator ids or every score is filtered out."""
    rows = [
        _aa_row('Grok 4.1 Fast (Reasoning)', 'grok-4-1-fast-reasoning',
                'SpaceXAI'),
        _aa_row('Ling-1T', 'ling-1t', 'InclusionAI'),
        _aa_row('MiniCPM5-1B (Reasoning)', 'minicpm5-1b', 'OpenBMB'),
    ]
    assert match_model({
        'creator_id': 'xai',
        'model_id': 'grok-4.1-fast-reasoning',
        'display_name': 'Grok 4.1 Fast (Reasoning)',
    }, rows) is rows[0]
    assert match_model({
        'creator_id': 'bailing',
        'model_id': 'Ling-1T',
        'display_name': 'Ling-1T',
    }, rows) is rows[1]
    assert match_model({
        'creator_id': 'openbmb',
        'model_id': 'minicpm5-1b',
        'display_name': 'MiniCPM5-1B (Reasoning)',
    }, rows) is rows[2]
    # The alias bridge never licenses a cross-creator match.
    assert match_model({
        'creator_id': 'meta',
        'model_id': 'Ling-1T',
        'display_name': 'Ling-1T',
    }, rows) is None


@pytest.mark.parametrize('brand,expected', [
    ('amazon', 'amazon'),
    ('Microsoft', 'microsoft'),
    ('anthropic', 'anthropic'),
    ('bailing', 'bailing'),
    ('inkling', 'thinkingmachines'),
    ('Thinking Machines', 'thinkingmachines'),
    ('oauth', None),
    ('', None),
    (None, None),
])
def test_brand_family(brand, expected):
    assert brand_family(brand) == expected


@pytest.mark.parametrize('provider,family,expected', [
    ('anthropic', 'anthropic', True),
    ('amazon-bedrock', 'anthropic', False),
    ('amazon-bedrock', 'amazon', True),
    ('nova', 'amazon', True),
    ('azure', 'openai', True),
    ('azure', 'microsoft', True),
    ('azure', 'anthropic', False),
    ('google-vertex', 'google', True),
    ('google-vertex', 'anthropic', False),
    ('openai', None, False),
])
def test_is_creator_row(provider, family, expected):
    assert is_creator_row(provider, family) is expected
