# HOT_PATH
"""Pre/Post Tool Execution Hooks — extensible tool lifecycle."""

from __future__ import annotations

from collections.abc import Callable
from contextlib import contextmanager
from typing import Optional

from lib.log import get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge

logger = get_logger(__name__)

PreToolHook = Callable[[str, dict, dict], Optional['HookResult']]
PostToolHook = Callable[[str, dict, str, dict], str | None]
UserPromptSubmitHook = Callable[[str, dict], Optional[str]]
PreCompactHook = Callable[[list, dict], None]
PostCompactHook = Callable[[dict, dict], None]


class HookResult:
    """Result from a pre-tool hook."""
    __slots__ = ('action', 'message', 'modified_args', 'additional_context')

    def __init__(self, action: str = 'allow', message: str = '',
                 modified_args: dict | None = None,
                 additional_context: str = ''):
        self.action = action
        self.message = message
        self.modified_args = modified_args
        self.additional_context = additional_context


_pre_hooks: list[PreToolHook] = []
_post_hooks: list[PostToolHook] = []
_user_prompt_hooks: list[UserPromptSubmitHook] = []
_pre_compact_hooks: list[PreCompactHook] = []
_post_compact_hooks: list[PostCompactHook] = []


def register_pre_hook(hook: PreToolHook, *, fail_closed: bool = False):
    """Register a pre-tool hook."""
    _pre_hooks.append(hook)
    if fail_closed:
        setattr(hook, '_tofu_fail_closed', True)
    logger.debug('[Hooks] Registered pre-tool hook: %s%s', hook.__name__,
                 ' (required)' if fail_closed else '')


def register_post_hook(hook: PostToolHook):
    _post_hooks.append(hook)
    logger.debug('[Hooks] Registered post-tool hook: %s', hook.__name__)


def register_user_prompt_hook(hook: UserPromptSubmitHook):
    _user_prompt_hooks.append(hook)
    logger.debug('[Hooks] Registered user-prompt hook: %s', hook.__name__)


def register_pre_compact_hook(hook: PreCompactHook):
    _pre_compact_hooks.append(hook)
    logger.debug('[Hooks] Registered pre-compact hook: %s', hook.__name__)


def register_post_compact_hook(hook: PostCompactHook):
    _post_compact_hooks.append(hook)
    logger.debug('[Hooks] Registered post-compact hook: %s', hook.__name__)


@contextmanager
def _observed_tool_hooks(task, tool_name, scope):
    budget = task.get('_executionBudget')
    if budget is None and callable(task.get('_executionToolObserver')):
        from lib.agent_core.execution_budget import model_budget_admission
        model_budget_admission(task)
        budget = task.get('_executionBudget')
    event = None
    try:
        if budget is not None:
            import uuid
            event = budget.begin_tool_attempt(task, 'hooks-' + uuid.uuid4().hex, tool_name, 0, scope=scope)
    except Exception:
        if scope != 'post_hooks':
            raise
        logger.warning('[Hooks] Post-hook observation refused; retaining original result', exc_info=True)
        yield {'admitted': False, 'errors': 0}
        return
    observation = {'admitted': True, 'errors': 0}
    try:
        yield observation
    except Exception:
        if budget is not None:
            budget.finish_tool_attempt(event, phase='executor_exception', hook_errors=observation['errors'])
        raise
    else:
        if budget is not None:
            budget.finish_tool_attempt(event, phase='executor_returned', hook_errors=observation['errors'])


def speculative_pre_hooks_safe(tool_name: str, args: dict, task: dict) -> bool:
    """Whether read-only speculative IO can precede this occurrence's hooks."""
    for hook in tuple(_pre_hooks):
        if hook is _run_command_safety_hook:
            if tool_name == 'run_command':
                return False
        elif hook is _blocked_url_hook:
            try:
                if _blocked_url_hook(tool_name, args, task):
                    return False
            except Exception:
                return False
        else:
            return False
    return True


def _is_fail_closed_pre_hook(hook) -> bool:
    return getattr(hook, '_tofu_fail_closed', False) is True


def _hook_result_from_rust(kind: str, tool_name: str, detail: str = '') -> HookResult:
    res = _bridge.call('lifecycle_and_delivery.tool_hooks_refusal', {
        'kind': kind, 'tool_name': str(tool_name), 'detail': str(detail),
    })
    return HookResult(action=res['action'], message=res['message'],
                      additional_context=res['additional_context'])


def _safety_pre_hook_failure(tool_name: str) -> HookResult:
    """A safe refusal that never echoes the policy error or its arguments."""
    return _hook_result_from_rust('safety_failure', tool_name)


def run_pre_hooks(tool_name: str, args: dict, task: dict) -> HookResult | None:
    """Run all pre-tool hooks."""
    if not _pre_hooks:
        return None
    with _observed_tool_hooks(task, tool_name, 'pre_hooks') as observation:
        for hook in _pre_hooks:
            try:
                result = hook(tool_name, args, task)
            except Exception as e:
                if _is_fail_closed_pre_hook(hook):
                    observation['errors'] += 1
                    from lib.llm.llm_errors import AbortedError
                    if isinstance(e, AbortedError):
                        raise
                    logger.error('[Hooks] Required pre-hook %s could not evaluate %s (%s); refusing the call before execution',
                                 hook.__name__, tool_name, type(e).__name__)
                    return _safety_pre_hook_failure(tool_name)
                observation['errors'] += 1
                logger.warning('[Hooks] Pre-hook %s failed for %s: %s', hook.__name__, tool_name, e, exc_info=True)
                continue
            if not result:
                continue
            if result.action == 'block':
                logger.info('[Hooks] Pre-hook %s BLOCKED %s: %s', hook.__name__, tool_name, result.message)
                return result
            if result.action == 'modify' and isinstance(result.modified_args, dict):
                _orig_keys = set(args.keys())
                args.clear()
                args.update(result.modified_args)
                _new_keys = set(args.keys())
                logger.info('[Hooks] Pre-hook %s MODIFIED %s args (added=%s removed=%s)',
                            hook.__name__, tool_name, sorted(_new_keys - _orig_keys), sorted(_orig_keys - _new_keys))
        return None


def run_post_hooks(tool_name: str, args: dict, result_content: str, task: dict) -> str:
    """Run all post-tool hooks."""
    if not _post_hooks:
        return result_content
    with _observed_tool_hooks(task, tool_name, 'post_hooks') as observation:
        if not observation['admitted']:
            return result_content
        for hook in _post_hooks:
            try:
                modified = hook(tool_name, args, result_content, task)
                if modified is not None:
                    logger.debug('[Hooks] Post-hook %s modified result for %s (%d → %d chars)',
                                 hook.__name__, tool_name, len(result_content), len(modified))
                    result_content = modified
            except Exception as e:
                observation['errors'] += 1
                logger.warning('[Hooks] Post-hook %s failed for %s: %s', hook.__name__, tool_name, e, exc_info=True)
        return result_content


def run_user_prompt_hooks(prompt: str, task: dict) -> str:
    """Run all UserPromptSubmit hooks."""
    if not _user_prompt_hooks:
        return prompt
    current = prompt
    for hook in _user_prompt_hooks:
        try:
            rewritten = hook(current, task)
            if rewritten is not None and rewritten != current:
                logger.info('[Hooks] UserPromptSubmit %s rewrote prompt (%d → %d chars)',
                            hook.__name__, len(current), len(rewritten))
                current = rewritten
        except Exception as e:
            logger.warning('[Hooks] UserPromptSubmit %s failed: %s', hook.__name__, e, exc_info=True)
    return current


def run_pre_compact_hooks(messages: list, task: dict) -> None:
    if not _pre_compact_hooks:
        return
    for hook in _pre_compact_hooks:
        try:
            from lib.tasks_pkg.observer_snapshot import observer_snapshot
            detached_messages, detached_task = observer_snapshot([messages, task])
            hook(detached_messages, detached_task)
        except Exception as e:
            logger.warning('[Hooks] PreCompact %s failed: %s', hook.__name__, e, exc_info=True)


def run_post_compact_hooks(info: dict, task: dict) -> None:
    if not _post_compact_hooks:
        return
    for hook in _post_compact_hooks:
        try:
            from lib.tasks_pkg.observer_snapshot import observer_snapshot
            detached_info, detached_task = observer_snapshot([info, task])
            hook(detached_info, detached_task)
        except Exception as e:
            logger.warning('[Hooks] PostCompact %s failed: %s', hook.__name__, e, exc_info=True)


def _empty_result_marker_hook(tool_name: str, args: dict, result: str, task: dict) -> str | None:
    """Replace empty tool results with a marker."""
    return _bridge.call('lifecycle_and_delivery.tool_hooks_refusal', {
        'kind': 'empty_result', 'tool_name': str(tool_name), 'result': result or '',
    })


def _run_command_safety_hook(tool_name: str, args: dict, task: dict) -> HookResult | None:
    """Safety check for dangerous run_command invocations."""
    if tool_name != 'run_command':
        return None
    command = args.get('command', '')
    if not command:
        return None
    try:
        from lib.project_mod.command_analysis import _catastrophic_delete_detail, delete_refusal_message
        _bad = _catastrophic_delete_detail(command, environment=None)
    except Exception as e:
        from lib.project_mod.command_log import command_log_fields
        logger.debug('[Hooks] catastrophic-delete parse failed %s: %s', command_log_fields(command, task=task), e)
        _bad = None
    if _bad:
        return _hook_result_from_rust('catastrophic_delete', tool_name, delete_refusal_message(_bad))
    from lib.project_mod.command_analysis import dangerous_command_rule
    rule = dangerous_command_rule(command)
    if rule:
        return _hook_result_from_rust('dangerous_command', tool_name, rule)
    return None


def _blocked_url_hook(tool_name: str, args: dict, task: dict) -> HookResult | None:
    """Refuse tool calls transferring a search.skip_domains-blocked URL."""
    try:
        from lib.search.url_access import url_argument_blocklist_hook
        return url_argument_blocklist_hook(tool_name, args, task)
    except Exception as error:
        from lib.llm.llm_errors import AbortedError
        if isinstance(error, AbortedError):
            raise
        logger.error('[Hooks] URL safety policy could not evaluate %s (%s); refusing the call before execution',
                     tool_name, type(error).__name__)
        return _safety_pre_hook_failure(tool_name)


register_post_hook(_empty_result_marker_hook)
register_pre_hook(_run_command_safety_hook)
register_pre_hook(_blocked_url_hook, fail_closed=True)

__all__ = [
    'HookResult', 'PreToolHook', 'PostToolHook',
    'UserPromptSubmitHook', 'PreCompactHook', 'PostCompactHook',
    'register_pre_hook', 'register_post_hook',
    'register_user_prompt_hook', 'register_pre_compact_hook', 'register_post_compact_hook',
    'run_pre_hooks', 'run_post_hooks',
    'run_user_prompt_hooks', 'run_pre_compact_hooks', 'run_post_compact_hooks',
]
