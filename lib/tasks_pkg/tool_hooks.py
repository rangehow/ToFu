# HOT_PATH
"""Pre/Post Tool Execution Hooks — extensible tool lifecycle.

Full PreToolUse → execution → PostToolUse lifecycle.

Design scope:
  - Hooks are registered programmatically in-process; there is no
    user-configurable shell-script hook layer (the server has no runtime
    script-registration channel).
  - Blocking a write goes through the approval system
    (request_write_approval in tool_dispatch.py); input modification is
    out of scope for the current dispatch architecture.

What ships:
  1. Pre-tool hooks: logging, context injection, custom validation
  2. Post-tool hooks: result modification, follow-up context injection
  3. Both are registered programmatically (not user-configurable scripts)
  4. A shared execution budget observes registered hook batches; empty
     registries skip the observation port and callbacks keep their semantics.
"""

from __future__ import annotations

from collections.abc import Callable
from contextlib import contextmanager
from typing import Optional

from lib.log import get_logger

logger = get_logger(__name__)


# ═══════════════════════════════════════════════════════════════════════════════
#  Hook Types
# ═══════════════════════════════════════════════════════════════════════════════

# Pre-tool hook: (tool_name, args, task) → HookResult | None
# Return None to allow, or HookResult to block/modify
PreToolHook = Callable[[str, dict, dict], Optional['HookResult']]

# Post-tool hook: (tool_name, args, result_content, task) → str | None
# Return None to keep result unchanged, or str to replace result
PostToolHook = Callable[[str, dict, str, dict], str | None]

# UserPromptSubmit hook: (prompt_text, task) → str | None
# Return None to keep prompt unchanged, or str to replace it.
# Fires once per user turn, BEFORE the prompt enters the agent loop.
# Use cases: PII redaction, prompt rewriting, safety filters, telemetry.
UserPromptSubmitHook = Callable[[str, dict], Optional[str]]

# PreCompact hook: (messages, task) → None
# Fires before compaction modifies `messages` in place.  Hooks may
# inspect / archive the transcript but MUST NOT mutate `messages` —
# compaction is on the hot path and we don't want hook-induced
# transcript corruption.  Use cases: external archival, transcript
# snapshotting, audit trail.
PreCompactHook = Callable[[list, dict], None]

# PostCompact hook: (info, task) → None
# Fires AFTER a successful compaction replaced the transcript.  ``info``
# is a read-only summary dict (layer / trigger / tokens_before /
# tokens_after / messages_before / messages_after / round) — hooks never
# see the mutated message list itself, so a hook cannot corrupt the
# freshly compacted transcript.  Mirrors the post-compact lifecycle hook
# in Codex's compact.rs.  Use cases: analytics, cache-invalidation,
# downstream UI notification.
PostCompactHook = Callable[[dict, dict], None]


class HookResult:
    """Result from a pre-tool hook."""
    __slots__ = ('action', 'message', 'modified_args', 'additional_context')

    def __init__(self, action: str = 'allow', message: str = '',
                 modified_args: dict | None = None,
                 additional_context: str = ''):
        self.action = action          # 'allow', 'block', 'modify'
        self.message = message        # Reason for blocking
        self.modified_args = modified_args  # Modified args (for 'modify')
        self.additional_context = additional_context  # Extra context for model


# ═══════════════════════════════════════════════════════════════════════════════
#  Hook Registry
# ═══════════════════════════════════════════════════════════════════════════════

_pre_hooks: list[PreToolHook] = []
_post_hooks: list[PostToolHook] = []
_user_prompt_hooks: list[UserPromptSubmitHook] = []
_pre_compact_hooks: list[PreCompactHook] = []
_post_compact_hooks: list[PostCompactHook] = []


def register_pre_hook(hook: PreToolHook, *, fail_closed: bool = False):
    """Register a pre-tool hook.

    ``fail_closed`` marks a safety-enforcement hook: if its own policy cannot
    be evaluated, the runner refuses the call instead of treating an exception
    as an optional observer's failure. Ordinary hooks retain their historical
    logged-continue contract.
    """
    _pre_hooks.append(hook)
    if fail_closed:
        setattr(hook, '_tofu_fail_closed', True)
    logger.debug('[Hooks] Registered pre-tool hook: %s%s', hook.__name__,
                 ' (required)' if fail_closed else '')


def register_post_hook(hook: PostToolHook):
    """Register a post-tool execution hook."""
    _post_hooks.append(hook)
    logger.debug('[Hooks] Registered post-tool hook: %s', hook.__name__)


def register_user_prompt_hook(hook: UserPromptSubmitHook):
    """Register a UserPromptSubmit hook (fires once per user turn)."""
    _user_prompt_hooks.append(hook)
    logger.debug('[Hooks] Registered user-prompt hook: %s', hook.__name__)


def register_pre_compact_hook(hook: PreCompactHook):
    """Register a PreCompact hook (fires before compaction modifies messages)."""
    _pre_compact_hooks.append(hook)
    logger.debug('[Hooks] Registered pre-compact hook: %s', hook.__name__)

def register_post_compact_hook(hook: PostCompactHook):
    """Register a PostCompact hook (fires after a successful compaction)."""
    _post_compact_hooks.append(hook)
    logger.debug('[Hooks] Registered post-compact hook: %s', hook.__name__)


# ═══════════════════════════════════════════════════════════════════════════════
#  Hook execution
# ═══════════════════════════════════════════════════════════════════════════════


@contextmanager
def _observed_tool_hooks(task, tool_name, scope):
    """Observe registered hook batches; empty registries never enter this port."""
    budget=task.get('_executionBudget')
    if budget is None and callable(task.get('_executionToolObserver')):
        from lib.agent_core.execution_budget import model_budget_admission
        model_budget_admission(task)
        budget=task.get('_executionBudget')
    event=None
    try:
        if budget is not None:
            import uuid
            event=budget.begin_tool_attempt(task,'hooks-'+uuid.uuid4().hex,tool_name,0,scope=scope)
    except Exception:
        if scope!='post_hooks':raise
        logger.warning('[Hooks] Post-hook observation refused; retaining original result',exc_info=True)
        yield {"admitted":False,"errors":0}
        return
    observation={"admitted":True,"errors":0}
    try:yield observation
    except Exception:
        if budget is not None:budget.finish_tool_attempt(event,phase='executor_exception',hook_errors=observation['errors'])
        raise
    else:
        if budget is not None:budget.finish_tool_attempt(event,phase='executor_returned',hook_errors=observation['errors'])


def speculative_pre_hooks_safe(tool_name: str, args: dict, task: dict) -> bool:
    """Whether read-only speculative IO can precede this occurrence's hooks.

    Registered extension hooks may block or rewrite arbitrary arguments and
    may have their own side effects. Their decision belongs to the ordinary
    worker, so do not send the original arguments speculatively. The built-in
    command hook cannot apply to streaming reads. The built-in URL guard is a
    pure safety check: a refusal defers the entire occurrence to the worker,
    which executes and presents the registered hooks exactly once.
    """
    for hook in tuple(_pre_hooks):
        if hook is _run_command_safety_hook:
            if tool_name == 'run_command':
                return False
        elif hook is _blocked_url_hook:
            try:
                if _blocked_url_hook(tool_name, args, task):
                    return False
            except Exception:
                # The normal hook owner retains its failure policy; speculation
                # cannot assume an unreadable safety decision is permission.
                return False
        else:
            return False
    return True


def _is_fail_closed_pre_hook(hook) -> bool:
    return getattr(hook, '_tofu_fail_closed', False) is True


def _safety_pre_hook_failure(tool_name: str) -> HookResult:
    """A safe refusal that never echoes the policy error or its arguments."""
    return HookResult(
        action='block',
        message=(f'Tool blocked: the required safety policy for {tool_name} could '
                 'not be evaluated. The tool was not executed.'),
        additional_context=(
            'A safety pre-hook failed closed. Do not retry the identical call '
            'until the policy is readable and can be evaluated; independent '
            'work may continue.'),
    )


def run_pre_hooks(tool_name: str, args: dict, task: dict) -> HookResult | None:
    """Run all pre-tool hooks.

    Returns the first blocking result encountered (action='block').  For
    'modify' results, the args dict is mutated IN PLACE so every downstream
    consumer (dispatch worker, executor) sees the rewrite.
    Returns None if no hook blocks.
    """
    if not _pre_hooks:return None
    with _observed_tool_hooks(task,tool_name,'pre_hooks') as observation:
        for hook in _pre_hooks:
            try:
                result = hook(tool_name, args, task)
            except Exception as e:
                if _is_fail_closed_pre_hook(hook):
                    observation['errors'] += 1
                    from lib.llm.llm_errors import AbortedError
                    if isinstance(e, AbortedError):
                        # Stop/cancellation is not an unreadable policy outcome.
                        raise
                    # Do not log the exception text or traceback: a policy
                    # parser may include an operator/user URL in it.
                    logger.error(
                        '[Hooks] Required pre-hook %s could not evaluate %s '
                        '(%s); refusing the call before execution',
                        hook.__name__, tool_name, type(e).__name__)
                    return _safety_pre_hook_failure(tool_name)
                observation['errors']+=1
                logger.warning('[Hooks] Pre-hook %s failed for %s: %s',
                               hook.__name__, tool_name, e, exc_info=True)
                continue
            if not result:
                continue
            if result.action == 'block':
                logger.info('[Hooks] Pre-hook %s BLOCKED %s: %s',
                            hook.__name__, tool_name, result.message)
                return result
            if result.action == 'modify' and isinstance(result.modified_args, dict):
                # In-place mutation so every downstream tuple-bound reference
                # sees the rewrite without us having to thread a new dict.
                _orig_keys = set(args.keys())
                args.clear()
                args.update(result.modified_args)
                _new_keys = set(args.keys())
                logger.info('[Hooks] Pre-hook %s MODIFIED %s args (added=%s removed=%s)',
                            hook.__name__, tool_name,
                            sorted(_new_keys - _orig_keys),
                            sorted(_orig_keys - _new_keys))
                # Don't return — let later hooks see the modified args.
        return None


def run_post_hooks(tool_name: str, args: dict, result_content: str,
                   task: dict) -> str:
    """Run all post-tool hooks.  Returns (possibly modified) result content."""
    if not _post_hooks:return result_content
    with _observed_tool_hooks(task,tool_name,'post_hooks') as observation:
        if not observation['admitted']:return result_content
        for hook in _post_hooks:
            try:
                modified = hook(tool_name, args, result_content, task)
                if modified is not None:
                    logger.debug('[Hooks] Post-hook %s modified result for %s (%d → %d chars)',
                                 hook.__name__, tool_name, len(result_content), len(modified))
                    result_content = modified
            except Exception as e:
                observation['errors']+=1
                logger.warning('[Hooks] Post-hook %s failed for %s: %s',
                               hook.__name__, tool_name, e, exc_info=True)
        return result_content


def run_user_prompt_hooks(prompt: str, task: dict) -> str:
    """Run all UserPromptSubmit hooks.  Returns the (possibly rewritten) prompt.

    Hooks run sequentially; each sees the previous hook's output.  A hook
    that returns None passes the prompt through unchanged.  Exceptions are
    logged and swallowed so a buggy hook never breaks the agent loop.
    """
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
            logger.warning('[Hooks] UserPromptSubmit %s failed: %s',
                           hook.__name__, e, exc_info=True)
    return current


def run_pre_compact_hooks(messages: list, task: dict) -> None:
    """Run all PreCompact hooks BEFORE compaction modifies messages.

    Hooks should treat ``messages`` as read-only.  If a hook needs to keep
    a snapshot, it should ``copy.deepcopy()`` the list.  This entry point
    exists so external systems (audit log, archival, exporters) can capture
    the full transcript before lossy compaction destroys it.
    """
    if not _pre_compact_hooks:
        return
    for hook in _pre_compact_hooks:
        try:
            from lib.tasks_pkg.observer_snapshot import observer_snapshot
            detached_messages, detached_task = observer_snapshot([messages, task])
            hook(detached_messages, detached_task)
        except Exception as e:
            logger.warning('[Hooks] PreCompact %s failed: %s',
                           hook.__name__, e, exc_info=True)


def run_post_compact_hooks(info: dict, task: dict) -> None:
    """Run all PostCompact hooks AFTER compaction replaced the transcript.

    ``info`` is the compaction summary dict built by the pipeline.  Hooks
    must treat it as read-only.  Exceptions are logged and swallowed so a
    buggy observer can never break the agent loop mid-turn.
    """
    if not _post_compact_hooks:
        return
    for hook in _post_compact_hooks:
        try:
            from lib.tasks_pkg.observer_snapshot import observer_snapshot
            detached_info, detached_task = observer_snapshot([info, task])
            hook(detached_info, detached_task)
        except Exception as e:
            logger.warning('[Hooks] PostCompact %s failed: %s',
                           hook.__name__, e, exc_info=True)


# ═══════════════════════════════════════════════════════════════════════════════
#  Built-in hooks
# ═══════════════════════════════════════════════════════════════════════════════

def _empty_result_marker_hook(tool_name: str, args: dict, result: str,
                               task: dict) -> str | None:
    """Replace empty tool results with a marker.

    Prevents model stop-sequence issues when a tool returns nothing.
    """
    if not result or not result.strip():
        return f'({tool_name} completed with no output)'
    return None


def _run_command_safety_hook(tool_name: str, args: dict,
                              task: dict) -> HookResult | None:
    """Safety check for dangerous run_command invocations.

    Blocks obvious destructive commands when running in project mode.
    """
    if tool_name != 'run_command':
        return None

    command = args.get('command', '')
    if not command:
        return None

    # ── Catastrophic delete: parse the actual rm/rmdir/unlink targets ──
    # A bare substring test ('rm -rf /' in cmd) false-positives on every
    # legitimate scoped delete whose absolute target merely STARTS with a
    # slash — e.g. ``rm -rf /tmp/tofu-ci-export`` contains the substring
    # ``rm -rf /``. That wrongly blocked a routine ``export.py`` step (conv
    # mrltpk1t43e0mw). Delegate to the argument-parsing depth/workspace guard
    # that run_command itself uses, so only a genuine root-ish delete (``/``,
    # ``/mnt``, ``~``, ``/*``) is refused while ``/tmp/scoped/path`` passes.
    # The hook knows neither the command's cwd nor the environment its shell
    # starts with: the anchor/containment rules that need a cwd, and every
    # operand that reads a variable the command does not bind, defer to the
    # executor's pass (run_command.py), which judges with both.
    try:
        from lib.project_mod.command_analysis import (
            _catastrophic_delete_detail, delete_refusal_message)
        _bad = _catastrophic_delete_detail(command, environment=None)
    except Exception as e:
        from lib.project_mod.command_log import command_log_fields
        logger.debug('[Hooks] catastrophic-delete parse failed %s: %s',
                     command_log_fields(command, task=task), e)
        _bad = None
    if _bad:
        return HookResult(
            action='block',
            message='Blocked catastrophic delete: ' + delete_refusal_message(_bad),
            additional_context=(
                'Re-issue run_command with a literal scoped path (a build/'
                'output folder under the project, or a path under /tmp). '
                'Do not retry the identical command.'
            ),
        )

    # ── Other dangerous commands (non-delete) ──
    # The same structural judge as run_command and the desktop agent: program
    # words of what a shell would run, never quoted text or heredoc data.
    from lib.project_mod.command_analysis import dangerous_command_rule
    rule = dangerous_command_rule(command)
    if rule:
        return HookResult(
            action='block',
            message=f'Blocked dangerous command pattern: {rule}',
            additional_context=(
                'This command is refused for safety. If you need the '
                'underlying result, find a non-destructive alternative that '
                'does not match this pattern, and do not retry the identical '
                'command.'
            ),
        )

    return None


def _blocked_url_hook(tool_name: str, args: dict, task: dict) -> HookResult | None:
    """Refuse tool calls transferring a search.skip_domains-blocked URL.

    The URL policy is a safety-enforcement boundary. If its settings or
    matcher cannot be read, refuse instead of letting the helper's exception
    become permission; a Stop is still propagated as cancellation.
    """
    try:
        from lib.search.url_access import url_argument_blocklist_hook
        return url_argument_blocklist_hook(tool_name, args, task)
    except Exception as error:
        from lib.llm.llm_errors import AbortedError
        if isinstance(error, AbortedError):
            raise
        # Never include the exception text: a parser/configuration failure
        # may contain an operator or user URL.
        logger.error(
            '[Hooks] URL safety policy could not evaluate %s (%s); '
            'refusing the call before execution',
            tool_name, type(error).__name__)
        return _safety_pre_hook_failure(tool_name)


# Register built-in hooks
register_post_hook(_empty_result_marker_hook)
register_pre_hook(_run_command_safety_hook)
register_pre_hook(_blocked_url_hook, fail_closed=True)


__all__ = [
    'HookResult',
    'PreToolHook', 'PostToolHook',
    'UserPromptSubmitHook', 'PreCompactHook', 'PostCompactHook',
    'register_pre_hook', 'register_post_hook',
    'register_user_prompt_hook', 'register_pre_compact_hook',
    'register_post_compact_hook',
    'run_pre_hooks', 'run_post_hooks',
    'run_user_prompt_hooks', 'run_pre_compact_hooks',
    'run_post_compact_hooks',
]
