"""Shared provider identity facts: endpoint host → brand/name and managed names.

The Settings surfaces render the localized label from
``frontend/src/core/provider-identity.ts``; the backend discovery map remains
the authority for the canonical brand/name persisted on a new Provider row.
"""

from __future__ import annotations

import pytest

from lib.llm_dispatch.discovery import _detect_brand

pytestmark = pytest.mark.unit


def test_alibaba_bailian_token_plan_host_is_a_bailian_brand():
    assert _detect_brand(
        'https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1',
    ) == ('bailian', 'Alibaba Bailian Token Plan')


@pytest.mark.parametrize('base_url,expected', [
    ('https://dashscope.aliyuncs.com/compatible-mode/v1', ('qwen', 'Qwen (DashScope)')),
    ('https://api.openai.com/v1', ('openai', 'OpenAI')),
    ('https://api.anthropic.com/v1', ('claude', 'Anthropic')),
    ('https://api.deepseek.com/v1', ('deepseek', 'DeepSeek')),
    ('https://opencode.ai/inference/go/openai/v1', ('generic', 'Opencode')),
])
def test_other_provider_hosts_keep_their_existing_brand_and_name(base_url, expected):
    assert _detect_brand(base_url) == expected


def test_managed_codex_subscription_uses_the_current_name():
    from lib.oauth.outbound import _MANAGED_SPECS

    assert _MANAGED_SPECS['codex']['name'] == 'Codex subscription'