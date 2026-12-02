"""End-to-end executable specification for prefix-stable tool addition & deletion.

Verifies the Rust-backed lifecycle engine (`packages/tofu-tools`,
`packages/tofu-tasks-runtime`, `packages/tofu-llm`, `packages/tofu-turn-lifecycle`)
across every layer:

  1. Rule normalization, gateway protection, and wildcard matching.
  2. Turn 1 -> Turn 2 tool deletion keeps top-level wire `tools` byte-identical,
     hard-revokes execution at catalog + dispatch + `execute` gateway, surfaces
     `tool_disabled_by_user` in `search_tools`, and emits `<tool_catalog_delta>`
     with `toolCatalogDelta` turn provenance.
  3. Plan Mode mid-conversation toggle preserves wire prefix via soft revocation
     and enforces `plan_mode_blocked` at dispatch.
  4. Mid-conversation tool addition keeps wire prefix byte-identical by routing
     added tools behind `search_tools` + `execute` and announcing them in the
     tail delta.
  5. Steady-state silence (no delta on Turn 1 or unchanged Turn N).
  6. Compaction boundary change and foreign-owner isolation reset the baseline
     for physical GC.
  7. 2026-11-13 MCP search-only invariant: MCP tools never enter wire tools and
     unsearched MCP connect/disconnect never leaks into `<tool_catalog_delta>`.
  8. OpenAI Responses `allowed_tools` masking on verified official routes only.
  9. Private `_toolWireBaseline` isolation from public conversation settings.
"""

from __future__ import annotations

import json
import pytest

from lib.conversation_sync.settings_policy import (
    TOOL_WIRE_BASELINE_SETTING_KEY,
    public_conversation_defaults,
    public_conversation_settings,
)
from lib.llm.responses_outbound import openai_body_to_responses
from lib.llm.tool_wire import project_tool_wire
from lib.tasks_pkg.context_composer._providers import _tool_catalog_delta_block
from lib.tasks_pkg.context_composer import ComposeRequest
from lib.tasks_pkg.handlers.tool_gateway import (
    _annotate_disabled_gateway_error,
    _with_capability_availability,
)
from lib.tasks_pkg.tool_dispatch._parse import _unavailable_tool_rejection
from lib.tools.gateway import (
    build_tool_wire_baseline,
    compute_tool_catalog_delta,
    disabled_tool_search_availability,
    execute_schema,
    is_tool_disabled,
    matching_disabled_rule,
    normalize_disabled_tools,
    reconcile_tool_lifecycle,
    search_tools_schema,
    validate_tool_wire_baseline,
)
from lib.turn_lifecycle import _projection_provenance

pytestmark = pytest.mark.unit


def _tool(name: str, desc: str = 'Test tool.') -> dict:
    return {
        'type': 'function',
        'function': {
            'name': name,
            'description': desc,
            'parameters': {
                'type': 'object',
                'properties': {'path': {'type': 'string'}},
                'required': ['path'],
            },
        },
    }


def _names(tools: list[dict]) -> list[str]:
    return [t['function']['name'] for t in tools]


def _wire_bytes(tools: list[dict]) -> str:
    return json.dumps(tools, ensure_ascii=False, separators=(',', ':'))


def _base_catalog() -> list[dict]:
    return [
        _tool('read_files', 'Read workspace files.'),
        _tool('edit_file', 'Edit a file in place.'),
        _tool('run_command', 'Run a shell command.'),
        search_tools_schema(),
        execute_schema(include_program=False),
    ]


def _namespaces() -> dict[str, str]:
    return {
        'read_files': 'workspace',
        'edit_file': 'workspace',
        'run_command': 'shell',
        'web_search': 'web',
        'mcp__github__list_issues': 'github',
        'mcp__github__create_issue': 'github',
        'mcp__slack__post_message': 'slack',
    }


def _reconcile(
    catalog: list[dict],
    *,
    disabled_tools: list[str] = (),
    plan_mode: bool = False,
    plan_mode_banned: list[str] = (),
    baseline: dict | None = None,
    namespaces: dict[str, str] | None = None,
    discovery_policy: dict[str, str] | None = None,
    search_gateway_active: bool = True,
) -> dict:
    return reconcile_tool_lifecycle({
        'authority_catalog': list(catalog),
        'candidate_wire_tools': [t for t in catalog if not t['function']['name'].startswith('mcp__')],
        'namespace_by_name': dict(namespaces or _namespaces()),
        'discovery_policy_by_name': dict(discovery_policy or {
            'read_files': 'eager',
            'edit_file': 'eager',
            'run_command': 'eager',
            'web_search': 'eager',
        }),
        'disabled_tools': list(disabled_tools),
        'plan_mode': bool(plan_mode),
        'plan_mode_banned_names': list(plan_mode_banned),
        'plan_mode_restricted_schemas': [],
        'required_direct_names': [],
        'search_gateway_active': bool(search_gateway_active),
        'previous_wire_names': list(baseline['wireNames']) if isinstance(baseline, dict) else None,
        'previous_wire_has_gateway': bool(baseline.get('hasGateway')) if isinstance(baseline, dict) else False,
    })


def test_normalize_and_match_disabled_tools_protects_gateways():
    rules = normalize_disabled_tools([
        '  edit_file ',
        'search_tools',
        'execute',
        'execute_tools',
        'execute_program',
        'mcp__github__*',
        'namespace:Web',
        'edit_file',
        '',
        None,
    ])
    assert rules == ['edit_file', 'mcp__github__*', 'namespace:web']
    assert not is_tool_disabled('search_tools', 'tools', rules)
    assert not is_tool_disabled('execute', 'tools', rules)
    assert is_tool_disabled('edit_file', 'workspace', rules)
    assert matching_disabled_rule('mcp__github__list_issues', 'github', rules) == 'mcp__github__*'
    assert matching_disabled_rule('web_search', 'web', rules) == 'namespace:web'
    assert matching_disabled_rule('read_files', 'workspace', rules) is None


def test_turn1_to_turn2_tool_deletion_keeps_wire_prefix_byte_identical_and_revokes_execution():
    catalog = _base_catalog()
    ns = _namespaces()

    # Turn 1: fresh baseline
    t1 = _reconcile(catalog)
    assert t1['prefix_preserved'] is False
    assert t1['soft_revoked_wire_names'] == []
    body1 = {
        'model': 'claude-sonnet-4-5',
        '_tool_wire_catalog': list(t1['wire_tools']),
        '_executable_tool_catalog': list(t1['executable_catalog']),
        '_tool_discovery_policy_by_name': dict(t1['discovery_policy_by_name']),
        '_keep_gateway_on_wire': bool(t1['keep_gateway_on_wire']),
        'messages': [{'role': 'user', 'content': 'Turn 1'}],
    }
    project_tool_wire(body1, api_protocol='anthropic')
    t1_wire_bytes = _wire_bytes(body1['tools'])
    t1_wire_names = _names(body1['tools'])
    assert 'edit_file' in t1_wire_names

    baseline = build_tool_wire_baseline(
        owner_user_id=7,
        conversation_id='conv-prefix-1',
        compaction_boundary='',
        wire_names=t1_wire_names,
        executable_names=_names(t1['executable_catalog']),
        disabled_tools=[],
        plan_mode=False,
    )
    assert validate_tool_wire_baseline(
        baseline, owner_user_id=7, conversation_id='conv-prefix-1', compaction_boundary='',
    ) is not None

    # Turn 2: user disables `edit_file`
    t2 = _reconcile(catalog, disabled_tools=['edit_file'], baseline=baseline)
    assert t2['prefix_preserved'] is True
    assert t2['soft_revoked_wire_names'] == ['edit_file']
    exec_names_t2 = _names(t2['executable_catalog'])
    assert 'edit_file' not in exec_names_t2
    assert 'read_files' in exec_names_t2

    body2 = {
        'model': 'claude-sonnet-4-5',
        '_tool_wire_catalog': list(t2['wire_tools']),
        '_executable_tool_catalog': list(t2['executable_catalog']),
        '_tool_discovery_policy_by_name': dict(t2['discovery_policy_by_name']),
        '_soft_revoked_wire_tool_names': list(t2['soft_revoked_wire_names']),
        '_keep_gateway_on_wire': bool(t2['keep_gateway_on_wire']),
        'messages': [{'role': 'user', 'content': 'Turn 2'}],
    }
    project_tool_wire(body2, api_protocol='anthropic')
    # Core KV-cache invariant: top-level tools bytes are 100% identical across deletion!
    assert _wire_bytes(body2['tools']) == t1_wire_bytes
    assert 'tool_choice' not in body2

    # Tail delta block & provenance via Rust context composer helper
    task = {
        'config': {'planMode': False},
        '_toolLifecycleBaseline': baseline,
        '_executable_tool_catalog': list(t2['executable_catalog']),
        '_disabledTools': ['edit_file'],
        '_disabledCatalogToolNames': list(t2['disabled_catalog_names']),
        '_disabledToolRuleByName': dict(t2['disabled_rule_by_name']),
        '_planBlockedToolNames': [],
        '_softRevokedWireToolNames': list(t2['soft_revoked_wire_names']),
        '_toolPrefixPreserved': True,
        '_executableToolNamespaceByName': ns,
    }
    req = ComposeRequest(
        task=task,
        tool_names=frozenset(t1_wire_names),
    )
    content, instance, absence_reason, prov = _tool_catalog_delta_block(
        req, [{'role': 'user', 'content': 'hi'}],
    )
    assert absence_reason == ''
    assert len(instance) == 12
    assert '<tool_catalog_delta>' in content
    assert 'edit_file' in content
    assert prov['removed'] == ['edit_file']
    assert prov['prefixPreserved'] is True

    task['_toolCatalogDelta'] = prov
    provenance = _projection_provenance(task, None)
    assert provenance is not None
    assert provenance['toolCatalogDelta']['removed'] == ['edit_file']

    # Hard dispatch block for direct call
    msg, meta = _unavailable_tool_rejection(
        'edit_file', set(exec_names_t2), set(), task=task,
    )
    assert meta['kind'] == 'tool_unavailable'
    assert meta['reason'] == 'disabled_by_user'
    assert meta['retryable'] is False
    assert 'edit_file' in msg

    # Hard gateway error enrichment for `execute` calls
    gw_err = _annotate_disabled_gateway_error(
        task, {'code': 'unknown_tool', 'attempted': 'edit_file', 'message': 'unknown'},
    )
    assert gw_err['code'] == 'tool_disabled_by_user'
    assert gw_err['retryable'] is False
    assert gw_err['disabled_rule'] == 'edit_file'

    # `search_tools` availability diagnostic instead of hallucination
    search_res = {'status': 'ok', 'items': [], 'missing_name': 'edit_file', 'notice': ''}
    enriched = _with_capability_availability(
        search_res, task, t2['executable_catalog'], {'query': 'edit_file', 'namespace': ''},
    )
    assert 'missing_name' not in enriched
    assert any(
        row.get('reason_code') == 'tool_disabled_by_user' and row.get('tool_name') == 'edit_file'
        for row in enriched.get('capability_availability', [])
    )


def _project(reconciled: dict, *, api_protocol: str = 'anthropic') -> list[dict]:
    body = {
        'model': 'claude-sonnet-4-5',
        '_tool_wire_catalog': list(reconciled['wire_tools']),
        '_executable_tool_catalog': list(reconciled['executable_catalog']),
        '_tool_discovery_policy_by_name': dict(reconciled['discovery_policy_by_name']),
        '_soft_revoked_wire_tool_names': list(reconciled['soft_revoked_wire_names']),
        '_keep_gateway_on_wire': bool(reconciled['keep_gateway_on_wire']),
        'messages': [{'role': 'user', 'content': 'Turn'}],
    }
    project_tool_wire(body, api_protocol=api_protocol)
    return body['tools']


def test_plan_mode_mid_conversation_toggle_preserves_wire_prefix():
    catalog = _base_catalog()
    plan_banned = ['edit_file', 'run_command']

    t1 = _reconcile(catalog)
    t1_wire = _project(t1)
    baseline_t1 = build_tool_wire_baseline(
        owner_user_id=1, conversation_id='conv-plan', compaction_boundary='',
        wire_names=_names(t1_wire),
        executable_names=_names(t1['executable_catalog']),
        disabled_tools=[], plan_mode=False,
    )
    t1_bytes = _wire_bytes(t1_wire)

    # Turn 2: toggle Plan Mode ON
    t2 = _reconcile(catalog, plan_mode=True, plan_mode_banned=plan_banned, baseline=baseline_t1)
    t2_wire = _project(t2)
    assert _wire_bytes(t2_wire) == t1_bytes
    assert set(t2['soft_revoked_wire_names']) == {'edit_file', 'run_command'}
    exec_names_t2 = set(_names(t2['executable_catalog']))
    assert 'edit_file' not in exec_names_t2
    assert 'run_command' not in exec_names_t2
    assert 'read_files' in exec_names_t2

    task_t2 = {
        'config': {'planMode': True},
        '_toolLifecycleBaseline': baseline_t1,
        '_executable_tool_catalog': list(t2['executable_catalog']),
        '_disabledTools': [],
        '_disabledCatalogToolNames': [],
        '_planBlockedToolNames': list(t2['plan_blocked_names']),
        '_softRevokedWireToolNames': list(t2['soft_revoked_wire_names']),
        '_toolPrefixPreserved': True,
        '_executableToolNamespaceByName': _namespaces(),
    }
    rej_msg, rej_meta = _unavailable_tool_rejection(
        'edit_file', exec_names_t2, set(), task=task_t2,
    )
    assert rej_meta['kind'] == 'plan_mode_blocked'
    assert rej_meta['reason'] == 'plan_mode_read_only'
    assert rej_meta['retryable'] is False
    assert 'Plan Mode' in rej_msg

    req_t2 = ComposeRequest(task=task_t2, tool_names=frozenset(_names(t2_wire)))
    delta_on, _inst, reason_on, prov_on = _tool_catalog_delta_block(req_t2, [])
    assert reason_on == ''
    assert 'Plan Mode' in delta_on
    assert set(prov_on['removed']) == {'edit_file', 'run_command'}

    # Turn 3: toggle Plan Mode OFF (after Turn 2 persisted active names)
    baseline_t2 = build_tool_wire_baseline(
        owner_user_id=1, conversation_id='conv-plan', compaction_boundary='',
        wire_names=_names(t2_wire),
        executable_names=_names(t2['executable_catalog']),
        disabled_tools=[], plan_mode=True,
    )
    t3 = _reconcile(catalog, plan_mode=False, plan_mode_banned=[], baseline=baseline_t2)
    t3_wire = _project(t3)
    assert _wire_bytes(t3_wire) == t1_bytes
    assert t3['soft_revoked_wire_names'] == []
    assert 'edit_file' in _names(t3['executable_catalog'])

    delta_off = compute_tool_catalog_delta({
        'previous_baseline': baseline_t2,
        'current_executable_names': _names(t3['executable_catalog']),
        'current_wire_names': _names(t3_wire),
        'current_disabled_tools': [],
        'current_plan_mode': False,
        'disabled_catalog_names': [],
        'plan_blocked_names': [],
        'disclosed_names': [],
        'soft_revoked_wire_names': [],
        'prefix_preserved': True,
        'gateway': 'execute',
    })
    assert delta_off['has_delta'] is True
    assert set(delta_off['provenance']['added']) == {'edit_file', 'run_command'}


def test_mid_conversation_tool_addition_stays_behind_gateway_preserving_wire_prefix():
    catalog_t1 = _base_catalog()
    t1 = _reconcile(catalog_t1)
    t1_wire = _project(t1)
    baseline_t1 = build_tool_wire_baseline(
        owner_user_id=1, conversation_id='conv-add', compaction_boundary='',
        wire_names=_names(t1_wire),
        executable_names=_names(t1['executable_catalog']),
        disabled_tools=[], plan_mode=False,
    )
    t1_bytes = _wire_bytes(t1_wire)

    # Turn 2: add `web_search` mid-conversation
    catalog_t2 = [*catalog_t1, _tool('web_search', 'Search the public web.')]
    t2 = _reconcile(catalog_t2, baseline=baseline_t1)
    t2_wire = _project(t2)
    # Top-level wire tools MUST NOT change; `web_search` is deferred to gateway!
    assert _wire_bytes(t2_wire) == t1_bytes
    assert 'web_search' not in _names(t2_wire)
    assert 'web_search' in _names(t2['executable_catalog'])
    assert t2['deferred_added_names'] == ['web_search']
    assert t2['discovery_policy_by_name']['web_search'] == 'searchable'
    assert t2['keep_gateway_on_wire'] is True

    delta = compute_tool_catalog_delta({
        'previous_baseline': baseline_t1,
        'current_executable_names': _names(t2['executable_catalog']),
        'current_wire_names': _names(t2_wire),
        'current_disabled_tools': [],
        'current_plan_mode': False,
        'disabled_catalog_names': [],
        'plan_blocked_names': [],
        'disclosed_names': [],
        'soft_revoked_wire_names': [],
        'prefix_preserved': True,
        'gateway': 'execute',
    })
    assert delta['has_delta'] is True
    assert delta['provenance']['added'] == ['web_search']
    assert 'search_tools' in delta['content']


def test_turn1_and_steady_state_emit_no_delta_and_compaction_resets_gc():
    catalog = _base_catalog()

    # Turn 1 with edit_file already disabled: physically omitted, no delta emitted
    t1 = _reconcile(catalog, disabled_tools=['edit_file'])
    assert 'edit_file' not in _names(t1['wire_tools'])
    req_t1 = ComposeRequest(task={'_executable_tool_catalog': t1['executable_catalog']})
    content, _inst, reason, _prov = _tool_catalog_delta_block(req_t1, [])
    assert content == '' and reason == 'initial_turn'

    # Steady-state Turn 2 -> Turn 3 unchanged: no delta emitted
    baseline = build_tool_wire_baseline(
        owner_user_id=2, conversation_id='conv-gc', compaction_boundary='sum-1',
        wire_names=_names(catalog), executable_names=_names(catalog),
        disabled_tools=[], plan_mode=False,
    )
    steady = compute_tool_catalog_delta({
        'previous_baseline': baseline,
        'current_executable_names': _names(catalog),
        'current_wire_names': _names(catalog),
        'current_disabled_tools': [],
        'current_plan_mode': False,
        'disabled_catalog_names': [],
        'plan_blocked_names': [],
        'disclosed_names': [],
        'soft_revoked_wire_names': [],
        'prefix_preserved': True,
        'gateway': 'execute',
    })
    assert steady['has_delta'] is False

    # Foreign user or conversation cannot reuse baseline
    assert validate_tool_wire_baseline(
        baseline, owner_user_id=999, conversation_id='conv-gc', compaction_boundary='sum-1',
    ) is None
    assert validate_tool_wire_baseline(
        baseline, owner_user_id=2, conversation_id='other-conv', compaction_boundary='sum-1',
    ) is None

    # Compaction boundary change invalidates baseline -> physical GC on next turn
    assert validate_tool_wire_baseline(
        baseline, owner_user_id=2, conversation_id='conv-gc', compaction_boundary='sum-2',
    ) is None
    t_after_gc = _reconcile(catalog, disabled_tools=['edit_file'], baseline=None)
    assert t_after_gc['prefix_preserved'] is False
    assert t_after_gc['soft_revoked_wire_names'] == []
    assert 'edit_file' not in _names(t_after_gc['wire_tools'])


def test_mcp_search_only_invariant_and_server_wildcard_revocation():
    mcp_gh_list = _tool('mcp__github__list_issues', 'List GitHub issues.')
    mcp_gh_create = _tool('mcp__github__create_issue', 'Create a GitHub issue.')
    mcp_slack = _tool('mcp__slack__post_message', 'Post to Slack.')
    ns = _namespaces()

    catalog_t1 = [*_base_catalog(), mcp_gh_list, mcp_gh_create]
    t1 = _reconcile(catalog_t1)
    # 2026-11-13 invariant: ZERO MCP schemas on wire
    assert all(not name.startswith('mcp__') for name in _names(t1['wire_tools']))
    assert 'mcp__github__list_issues' in _names(t1['executable_catalog'])

    baseline = build_tool_wire_baseline(
        owner_user_id=1, conversation_id='conv-mcp', compaction_boundary='',
        wire_names=_names(t1['wire_tools']),
        executable_names=_names(t1['executable_catalog']),
        disabled_tools=[], plan_mode=False,
    )

    # Unsearched Slack MCP connects mid-conversation -> ZERO delta & ZERO 'slack'/'mcp' leak!
    catalog_t2_added = [*catalog_t1, mcp_slack]
    t2_added = _reconcile(catalog_t2_added, baseline=baseline)
    assert all(not name.startswith('mcp__') for name in _names(t2_added['wire_tools']))
    delta_unsearched = compute_tool_catalog_delta({
        'previous_baseline': baseline,
        'current_executable_names': _names(t2_added['executable_catalog']),
        'current_wire_names': _names(t2_added['wire_tools']),
        'current_disabled_tools': [],
        'current_plan_mode': False,
        'disabled_catalog_names': [],
        'plan_blocked_names': [],
        'disclosed_names': [],
        'soft_revoked_wire_names': [],
        'prefix_preserved': True,
        'gateway': 'execute',
    })
    assert delta_unsearched['has_delta'] is False

    # Disabling `mcp__github__*`: hard-filters both GitHub tools, does NOT touch Slack,
    # and emits delta ONLY for the already-disclosed GitHub tool (never undisclosed ones!).
    t2_revoked = _reconcile(
        catalog_t2_added, disabled_tools=['mcp__github__*'], baseline=baseline,
    )
    exec_names = set(_names(t2_revoked['executable_catalog']))
    assert 'mcp__github__list_issues' not in exec_names
    assert 'mcp__github__create_issue' not in exec_names
    assert 'mcp__slack__post_message' in exec_names

    delta_disclosed = compute_tool_catalog_delta({
        'previous_baseline': baseline,
        'current_executable_names': _names(t2_revoked['executable_catalog']),
        'current_wire_names': _names(t2_revoked['wire_tools']),
        'current_disabled_tools': ['mcp__github__*'],
        'current_plan_mode': False,
        'disabled_catalog_names': list(t2_revoked['disabled_catalog_names']),
        'plan_blocked_names': [],
        'disclosed_names': ['mcp__github__list_issues'],
        'soft_revoked_wire_names': [],
        'prefix_preserved': True,
        'gateway': 'execute',
    })
    assert delta_disclosed['has_delta'] is True
    assert delta_disclosed['provenance']['removed'] == ['mcp__github__list_issues']
    assert 'mcp__github__create_issue' not in delta_disclosed['content']
    assert 'slack' not in delta_disclosed['content'].lower()

    # Search availability reports disabled MCP tool clearly
    avail = disabled_tool_search_availability(
        'github', 'github', ['mcp__github__*'],
        t2_revoked['disabled_catalog_names'], ns,
    )
    assert avail and all(r['reason_code'] == 'tool_disabled_by_user' for r in avail)


def test_openai_responses_allowed_tools_masking_on_official_route_only():
    catalog = _base_catalog()
    body_official = {
        'model': 'gpt-5.2',
        '_tool_wire_catalog': list(catalog),
        '_executable_tool_catalog': [t for t in catalog if t['function']['name'] != 'edit_file'],
        '_soft_revoked_wire_tool_names': ['edit_file'],
        '_keep_gateway_on_wire': True,
        'messages': [{'role': 'user', 'content': 'hi'}],
    }
    project_tool_wire(body_official, api_protocol='responses', responses_profile='official')
    # Frozen wire array stays intact, while tool_choice masks out `edit_file`
    assert 'edit_file' in _names(body_official['tools'])
    choice = body_official.get('tool_choice')
    assert isinstance(choice, dict) and choice['type'] == 'allowed_tools'
    assert choice['mode'] == 'auto'
    allowed_names = [entry['name'] for entry in choice['tools']]
    assert 'edit_file' not in allowed_names
    assert 'read_files' in allowed_names

    # Outbound Rust Responses serializer accepts `allowed_tools` cleanly
    responses_req, _reverse = openai_body_to_responses(body_official, profile='default')
    assert responses_req['tool_choice']['type'] == 'allowed_tools'
    assert responses_req['tool_choice']['mode'] == 'auto'
    assert 'edit_file' not in [t['name'] for t in responses_req['tool_choice']['tools']]

    # Compatible (non-official) Responses route does NOT emit allowed_tools
    body_compat = {
        'model': 'gpt-5.2',
        '_tool_wire_catalog': list(catalog),
        '_executable_tool_catalog': [t for t in catalog if t['function']['name'] != 'edit_file'],
        '_soft_revoked_wire_tool_names': ['edit_file'],
        '_keep_gateway_on_wire': True,
        'messages': [{'role': 'user', 'content': 'hi'}],
    }
    project_tool_wire(body_compat, api_protocol='responses', responses_profile='compatible')
    assert 'tool_choice' not in body_compat


def test_private_tool_wire_baseline_is_redacted_from_public_settings():
    raw = {
        'disabledTools': ['edit_file', 'mcp__github__*'],
        TOOL_WIRE_BASELINE_SETTING_KEY: {'v': 1, 'wireNames': ['read_files', 'edit_file']},
        'pinned': True,
    }
    pub = public_conversation_settings(raw)
    assert TOOL_WIRE_BASELINE_SETTING_KEY not in pub
    assert pub['disabledTools'] == ['edit_file', 'mcp__github__*']
    assert pub['pinned'] is True

    defaults = public_conversation_defaults({'title': 'T', 'settings': raw})
    assert TOOL_WIRE_BASELINE_SETTING_KEY not in defaults['settings']
    assert defaults['settings']['disabledTools'] == ['edit_file', 'mcp__github__*']
