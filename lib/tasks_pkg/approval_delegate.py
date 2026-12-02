"""Approval delegation — an agent-registered policy adjudicated by a sub-agent.

Pure policy registration, validation, prompt construction, and verdict parsing
run single-path in Rust (`tofu-tasks-core::policy_and_modes`).
"""

from __future__ import annotations

import json
import time
from typing import Any

from lib.log import get_logger, task_log_tag
from lib.tasks_pkg import _core_rust_bridge as _bridge

logger = get_logger(__name__)

__all__ = [
    'DELEGATE_CONFIG_KEY',
    'SET_APPROVAL_DELEGATE_TOOL',
    'adjudicate_tool_call',
    'approval_delegate_for',
    'parse_adjudicator_verdict',
    'register_approval_delegate',
]

DELEGATE_CONFIG_KEY = '_approvalDelegate'

_POLICY_MAX_CHARS = 4_000
_TOOLS_MAX_ITEMS = 32
_TOOL_NAME_MAX_CHARS = 128
_DEFAULT_TIMEOUT_SECONDS = 30
_MAX_TIMEOUT_SECONDS = 120
_MIN_TIMEOUT_SECONDS = 5
_REASON_MAX_CHARS = 500
_ARGS_PREVIEW_CHARS = 6_000

SET_APPROVAL_DELEGATE_TOOL = {
    "type": "function",
    "function": {
        "name": "set_approval_delegate",
        "description": (
            "Delegate tool-call approval decisions to a bounded adjudicator "
            "sub-agent governed by a natural-language policy you write. While "
            "a policy is active, a gated tool call (e.g. a destructive "
            "run_command) is judged against the policy FIRST: a clear approve "
            "executes without prompting the human, a clear deny rejects the "
            "call with the reason returned to you, and anything uncertain "
            "falls back to the human approval gate. Use this to keep working "
            "autonomously through batches of predictable approvals. The "
            "policy is task-scoped, never widens what the gate allows, and "
            "never applies to sub-agents. Requires an attended session."
        ),
        "parameters": {
            "type": "object",
            "properties": {
                "enabled": {"type": "boolean", "description": "false clears the active policy; default true."},
                "policy": {
                    "type": "string",
                    "description": (
                        "Natural-language approval rules the adjudicator "
                        "applies verbatim, e.g. 'Allow read-only build and "
                        "test commands; deny anything touching git remotes, "
                        "package managers, or files outside the project.' "
                        "Required when enabling."
                    ),
                },
                "tools": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": (
                        "Tool names this policy covers (default "
                        "['run_command']). Explicit names only — no "
                        "wildcards."
                    ),
                },
                "timeout_seconds": {
                    "type": "integer",
                    "description": (
                        "Adjudicator wall-clock budget per decision "
                        "(default 30, range 5..120). On timeout the call "
                        "falls back to the human gate."
                    ),
                },
                "model_tier": {
                    "type": "string",
                    "enum": ["light", "standard"],
                    "description": (
                        "Adjudicator model tier (default 'light'). Choose "
                        "'standard' for subtle policies."
                    ),
                },
            },
        },
    },
}


def register_approval_delegate(task: dict, fn_args: dict) -> str:
    """Handle one ``set_approval_delegate`` call; returns JSON for the model."""
    cfg = task.setdefault('config', {})
    existed = DELEGATE_CONFIG_KEY in cfg
    decision = _bridge.call(
        'policy_and_modes.register_approval_delegate_decision',
        {
            'fn_args': dict(fn_args or {}),
            'existed': existed,
            'now_ts': time.time(),
        },
        sanitize=True,
    )
    action = decision.get('action')
    if action == 'clear':
        cfg.pop(DELEGATE_CONFIG_KEY, None)
    elif action == 'register':
        entry = decision['policy_entry']
        cfg[DELEGATE_CONFIG_KEY] = entry
        logger.info('[ApprovalDelegate] registered for task %s: tools=%s '
                    'timeout=%ds tier=%s', task_log_tag(task.get('id')),
                    entry['tools'], entry['timeout_seconds'], entry['model_tier'])
    return json.dumps(decision['response'], ensure_ascii=False)


def approval_delegate_for(task: dict, fn_name: str) -> dict | None:
    """Return the active policy when it covers ``fn_name``, else None."""
    cfg = task.get('config') or {}
    policy = cfg.get(DELEGATE_CONFIG_KEY)
    if not isinstance(policy, dict):
        return None
    if _bridge.call(
        'policy_and_modes.approval_delegate_covers',
        {'policy': policy, 'fn_name': str(fn_name)},
        sanitize=True,
    ):
        return policy
    return None


def adjudicate_tool_call(task: dict, *, fn_name: str, fn_args: dict,
                         policy: dict, model: str,
                         approval_meta: dict | None = None) -> dict | None:
    """Judge one gated tool call against the registered policy."""
    try:
        content = _run_adjudicator(
            task, fn_name=fn_name, fn_args=fn_args, policy=policy,
            model=model, approval_meta=approval_meta)
    except Exception:
        logger.warning('[ApprovalDelegate] adjudicator invocation failed',
                       exc_info=True)
        return None
    verdict = parse_adjudicator_verdict(content)
    if verdict is None:
        logger.info('[ApprovalDelegate] no parseable verdict for %s — '
                    'falling back to human gate', fn_name)
    return verdict


def _run_adjudicator(task: dict, *, fn_name: str, fn_args: dict,
                     policy: dict, model: str,
                     approval_meta: dict | None = None) -> str:
    """Run the bounded adjudicator child and return its raw content."""
    from lib.swarm.registry import resolve_model_for_tier
    from lib.tasks_pkg.child_invocation import (
        create_child_invocation, run_child_invocation)
    from lib.tasks_pkg.manager import task_user_id

    tier = str(policy.get('model_tier') or 'light')
    owner_user_id = task_user_id(task)
    adjudicator_model = resolve_model_for_tier(
        tier, model, role='approval_adjudicator',
        provider_id=(task.get('_pinned_provider_id') or ''),
        owner_user_id=owner_user_id,
        tenant_id=task.get('_tenant_id')) or model

    meta = approval_meta if isinstance(approval_meta, dict) else \
        _risk_meta_for(fn_name, fn_args)
    try:
        args_text = json.dumps(fn_args, ensure_ascii=False, default=str)
    except (TypeError, ValueError):
        args_text = str(fn_args)
    try:
        meta_text = json.dumps(meta, ensure_ascii=False, default=str)
    except (TypeError, ValueError):
        meta_text = str(meta)

    objective = str(_bridge.call(
        'policy_and_modes.build_adjudicator_objective',
        {
            'policy_text': str(policy['policy']),
            'fn_name': str(fn_name),
            'args_text': args_text,
            'meta_text': meta_text,
        },
    ))

    child = create_child_invocation(
        task, model=adjudicator_model,
        tools=[],
        objective=objective,
        role_policy=(
            'You are an approval adjudicator. You have no tools and must '
            'not attempt any tool call. Judge conservatively against the '
            'supplied policy and nothing else.'),
        project_path=str((task.get('config') or {}).get('projectPath') or ''),
        thinking_enabled=False,
        event_sink=lambda _event: None,
        abort_check=lambda: bool(task.get('aborted')),
        timeout_seconds=float(policy.get('timeout_seconds')
                              or _DEFAULT_TIMEOUT_SECONDS),
        max_429_attempts=1)
    run_child_invocation(child)
    if child.get('_invocationStopReason') == 'deadline':
        logger.info('[ApprovalDelegate] adjudicator deadline for %s', fn_name)
        return ''
    return str(child.get('content') or '')


def _risk_meta_for(fn_name: str, fn_args: dict) -> dict:
    """Reuse the human-gate enrichers so the adjudicator sees the same risk."""
    meta: dict[str, Any] = {
        'toolName': fn_name,
        'path': fn_args.get('path', ''),
        'description': fn_args.get('description', ''),
    }
    try:
        from lib.tasks_pkg.tool_dispatch._approval import _APPROVAL_META_ENRICHERS
        enricher = _APPROVAL_META_ENRICHERS.get(fn_name)
        if enricher is not None:
            enricher(meta, fn_args)
    except Exception as exc:
        logger.debug('[ApprovalDelegate] risk enricher skipped: %s', exc)
    return meta


def parse_adjudicator_verdict(content: str) -> dict | None:
    """Extract the final JSON verdict; conservative on any ambiguity."""
    return _bridge.call(
        'policy_and_modes.parse_adjudicator_verdict',
        {'content': str(content or '')},
    )
