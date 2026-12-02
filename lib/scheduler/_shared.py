"""Shared scheduler predicates, task configuration, and decision parsing.

All pure reconciliation, regex validation, predicate classification, fencing,
prompt assembly, decision parsing, and config-merging logic executes in Rust
(`tofu-scheduler-cli`). Conversation writes stay in
:mod:`lib.scheduler.conversation_dispatch`.
"""

from __future__ import annotations

import os as _os
import subprocess
from collections.abc import Mapping
from dataclasses import dataclass
from typing import Any

from lib.log import get_logger
from lib.turn_projection_patch import build_turn_ctx_snapshot as build_turn_ctx_snapshot

from ._rust_bridge import call as _rust_call

logger = get_logger(__name__)

PREDICATE_UNKNOWN = None
DEFAULT_PROMOTION_STREAK = 3
DEFAULT_FALLBACK_STREAK = 3

CONTINUATION_TOOL_CHOICES = (
    'projectPath', 'searchMode', 'fetchEnabled', 'codeExecEnabled',
    'browserEnabled', 'browserClientId', 'imageGenEnabled',
    'memoryEnabled', 'autoTranslate', 'uiLang',
)

CONTINUATION_POLICY_KEYS = (
    'model', 'preset', 'modelRef', 'preferredProviderId', 'routing',
    'thinkingDepth', 'thinkingEnabled', 'maxTokens', 'temperature',
    'systemPrompt', 'systemPromptMode', 'systemPromptBlocks',
    'chatMode', 'delegateMode', 'schedulerEnabled',
    'projectPaths', 'readOnlyPaths',
    'tools', 'cache', 'responses', 'compaction',
)


def predicate_audit_fields(record: Mapping[str, Any]) -> dict[str, Any]:
    """An audit record names a predicate command by size and digest, never its text."""
    from lib.project_mod.command_log import command_identity
    size, digest = command_identity(record.get('condition_command') or '')
    return {'predicate_bytes': size, 'predicate_sha256': digest}


def promotion_streak_threshold() -> int:
    """Consecutive predicate↔LLM agreements needed to promote hybrid→code."""
    try:
        return max(1, int(_os.environ.get('TOFU_PREDICATE_PROMOTION_STREAK',
                                          str(DEFAULT_PROMOTION_STREAK))))
    except (TypeError, ValueError) as e:
        logger.debug('[Predicate] TOFU_PREDICATE_PROMOTION_STREAK parse failed: %s', e)
        return DEFAULT_PROMOTION_STREAK


def fallback_streak_threshold() -> int:
    """Consecutive ambiguous `code`-tier polls needed to demote code→hybrid."""
    try:
        return max(1, int(_os.environ.get('TOFU_PREDICATE_FALLBACK_STREAK',
                                          str(DEFAULT_FALLBACK_STREAK))))
    except (TypeError, ValueError) as e:
        logger.debug('[Predicate] TOFU_PREDICATE_FALLBACK_STREAK parse failed: %s', e)
        return DEFAULT_FALLBACK_STREAK


@dataclass
class PredicateResult:
    """Outcome of running a shell predicate."""
    matched: bool | None
    output: str = ''
    exit_code: int = -1
    errored: bool = False
    error_note: str = ''


def run_readiness_command(command: str, *, timeout: int = 30,
                          log_id: str = '', owner_user_id: int | None = None,
                          project_path: str = ''):
    """Drain bounded evidence and terminate its process tree at the deadline."""
    from lib.compat import get_shell_args
    from lib.identity import PrincipalContext
    from lib.scheduler.process_runner import run_bounded_process

    principal = PrincipalContext(
        kind='system', subject_id=f'readiness:{log_id or "predicate"}',
        owner_user_id=owner_user_id, tenant_id=None,
        scopes=frozenset({'scheduler:check'}))
    return run_bounded_process(
        get_shell_args(command), max_runtime=timeout, job_id=log_id,
        job_type='readiness', principal=principal,
        cwd=project_path or None)


def evaluate_predicate(command: str, regex: str = '', timeout: int = 30,
                       log_id: str = '', *, owner_user_id: int | None = None,
                       project_path: str = '') -> PredicateResult:
    """Run a shell predicate and classify its result in Rust."""
    if not (command or '').strip():
        return PredicateResult(matched=PREDICATE_UNKNOWN, errored=False,
                               error_note='no predicate command')
    try:
        result = run_readiness_command(
            command, timeout=timeout, log_id=log_id,
            owner_user_id=owner_user_id, project_path=project_path)
    except subprocess.TimeoutExpired:
        from lib.project_mod.command_log import command_log_fields
        logger.warning('[Predicate:%s] Command timed out after %ss %s',
                       log_id or '?', timeout, command_log_fields(command))
        return PredicateResult(matched=PREDICATE_UNKNOWN, errored=True,
                               error_note=f'timed out after {timeout}s')
    except Exception as e:
        logger.warning('[Predicate:%s] Command failed to spawn: %s', log_id or '?', e)
        return PredicateResult(matched=PREDICATE_UNKNOWN, errored=True,
                               error_note=f'spawn error: {e}')

    classified = _rust_call('proactive.classify_predicate', {
        'stdout': result.stdout or '',
        'stderr': result.stderr or '',
        'returncode': result.returncode,
        'error': result.error or '',
        'timed_out': bool(result.timed_out),
        'cancelled': bool(result.cancelled),
        'regex': regex or '',
    })
    warning = classified.get('warning')
    if warning == 'ambiguous_exit':
        from lib.project_mod.command_log import command_log_fields
        logger.warning('[Predicate:%s] Ambiguous exit code %d — treating as NOT ready %s',
                       log_id or '?', classified['exit_code'], command_log_fields(command))
    elif isinstance(warning, str) and warning.startswith('invalid_regex:'):
        logger.warning('[Predicate:%s] Invalid regex %r: %s',
                       log_id or '?', regex, warning.split(':', 1)[1])
    return PredicateResult(
        matched=classified['matched'],
        output=classified['output'],
        exit_code=classified['exit_code'],
        errored=classified['errored'],
        error_note=classified['error_note'],
    )


@dataclass
class ReconcileOutcome:
    """The decision of ``reconcile_and_decide`` — pure, no side effects."""
    authoritative_ready: bool
    tier: str
    new_kind: str
    new_streak: int
    new_fallback_streak: int
    predicate_matched: int
    llm_agreed: int
    fallback_to_llm: bool = False
    promoted: bool = False
    demoted: bool = False
    note: str = ''


def reconcile_and_decide(kind, predicate, llm_ready, llm_available,
                         current_streak, fallback_streak=0,
                         promotion_threshold=None, fallback_threshold=None,
                         allow_promotion=True, allow_demotion=True) -> ReconcileOutcome:
    """Decide authoritative ready verdict + promotion/demotion via Rust."""
    promotion = (promotion_threshold if promotion_threshold is not None
                 else promotion_streak_threshold())
    fallback = (fallback_threshold if fallback_threshold is not None
                else fallback_streak_threshold())
    pred_payload = None if predicate is None else {
        'matched': None if predicate.matched is None else bool(predicate.matched),
        'exit_code': int(getattr(predicate, 'exit_code', -1)),
        'error_note': str(getattr(predicate, 'error_note', '') or ''),
    }
    res = _rust_call('proactive.reconcile', {
        'kind': str(kind),
        'predicate': pred_payload,
        'llm_ready': None if llm_ready is None else bool(llm_ready),
        'llm_available': bool(llm_available),
        'current_streak': int(current_streak),
        'fallback_streak': int(fallback_streak),
        'promotion_threshold': int(promotion),
        'fallback_threshold': int(fallback),
        'allow_promotion': bool(allow_promotion),
        'allow_demotion': bool(allow_demotion),
    })
    return ReconcileOutcome(**res)


def validate_condition_regex(condition_command: str, condition_regex: str) -> None:
    """Refuse a readiness regex without a predicate or that fails to compile."""
    _rust_call('proactive.validate_condition_regex', {
        'condition_command': str(condition_command or ''),
        'condition_regex': str(condition_regex or ''),
    })


def derive_condition_kind(check_instruction: str, condition_command: str) -> str:
    """Infer condition_kind for a timer from instruction + predicate command."""
    return str(_rust_call('proactive.derive_condition_kind', {
        'check_instruction': str(check_instruction or ''),
        'condition_command': str(condition_command or ''),
    }))


def derive_scheduled_condition_kind(task_type: str, condition_command: str) -> str:
    """Infer a ``schedule_create`` task's condition_kind (creation or type change)."""
    return str(_rust_call('proactive.derive_scheduled_condition_kind', {
        'task_type': str(task_type or ''),
        'condition_command': str(condition_command or ''),
    }))


def _policy_subset(mapping: Mapping[str, Any]) -> dict[str, Any]:
    return {
        key: (dict(mapping[key]) if isinstance(mapping[key], Mapping) else mapping[key])
        for key in CONTINUATION_POLICY_KEYS
        if key in mapping
    }


def capture_continuation_policy(config: Mapping[str, Any]) -> dict:
    """Snapshot the creating task's policy that its deferred continuation replays."""
    return _rust_call('config.capture_continuation_policy', {'config': _policy_subset(config)})


def continuation_policy(tools_config: Mapping[str, Any]) -> dict:
    """Return a timer's captured creating-turn policy as one config override."""
    return _rust_call('config.continuation_policy', {'tools_config': _policy_subset(tools_config)})


def build_task_config(tools_config: dict, conv_settings: dict, *, owner: int) -> dict:
    """Build an agentic task config by merging tools_config with conversation settings."""
    from lib.conv_config import resolve_conv_config

    defaults = None
    if not (conv_settings.get('model') or conv_settings.get('modelRef')):
        from lib.project_dispatch.delegation import owner_default_model
        defaults = {'serverModel': owner_default_model(owner)}
    conversation = resolve_conv_config(conv_settings, server_defaults=defaults, is_active=False)
    tool_keys = set(CONTINUATION_TOOL_CHOICES)
    return _rust_call('config.assemble_task_config', {
        'tools_config': {k: v for k, v in (tools_config or {}).items() if k in tool_keys},
        'conv_settings': {k: v for k, v in (conv_settings or {}).items() if k in tool_keys},
        'conversation': conversation,
    })


def fence_untrusted(text: str, label: str = 'DATA') -> str:
    """Wrap untrusted text in a backtick fence sized longer than any run inside."""
    return str(_rust_call('proactive.fence_untrusted', {
        'text': text or '',
        'label': label,
    }))


def build_poll_system_prompt(decision_key: str, tools_available: bool,
                             extra_rules: str = '') -> str:
    """Build a poll-decision system prompt."""
    return str(_rust_call('proactive.build_poll_system_prompt', {
        'decision_key': decision_key,
        'tools_available': bool(tools_available),
        'extra_rules': extra_rules,
    }))


def parse_json_decision(content: str | None, key: str = 'ready') -> tuple[bool, str]:
    """Parse a JSON boolean decision from LLM content via Rust."""
    if content is not None and not isinstance(content, str):
        raise TypeError('content must be a string')
    flag, reason = _rust_call('proactive.parse_json_decision', {
        'content': content,
        'key': key,
    })
    return bool(flag), str(reason)
