"""Effect class of a tool call a server restart cut off, for automatic recovery (pure-Rust backed)."""
from __future__ import annotations

from collections.abc import Mapping
import os

from lib.log import get_logger
from lib.tools import _rust_bridge as _bridge

logger = get_logger(__name__)

SAFE_CLASSES = frozenset({'read_only', 'idempotent', 'verifiable'})
RESTART_CUT_FIELD = '_restartCut'


def _inside(path: str, root: str) -> bool:
    return bool(_bridge.call('path_inside_root', {'path': path, 'root': root}))


def _resolve(base: str, value: str) -> str:
    return str(_bridge.call('resolve_posix_path', {'base': base, 'value': value}))


def _test_run(words) -> bool:
    return bool(_bridge.call('is_test_run', {'words': list(words)}))


def _segment_class(segment: str, cwd: str, worktree: str) -> tuple[str, str]:
    """The class of one pipeline/chain segment and the working directory after it."""
    from lib.project_mod import command_analysis as analysis
    segment = analysis.peeled_command(segment.strip())
    if not segment:
        return 'read_only', cwd
    targets = analysis.command_segment_targets(segment)
    words = list(targets.words)
    while words and analysis._ENV_ASSIGNMENT_GUARD_RE.match(words[0]):
        words.pop(0)
    words = analysis.unwrap_process_wrappers(words)
    if words and os.path.basename(words[0]) == 'env':
        words = words[1:]
        while words and analysis._ENV_ASSIGNMENT_GUARD_RE.match(words[0]):
            words.pop(0)
        if words and words[0].startswith('-'):
            return 'unknown', cwd
    if not words:
        return 'read_only', cwd
    base = os.path.basename(words[0])
    git_subcommand = None
    git_verdict = None
    if base == 'git':
        parts = analysis.git_invocation_parts(words[1:])
        git_subcommand = parts[0] if parts else None
        git_verdict = analysis._classify_git_invocation(words[1:], require_known_options=True)
    res = _bridge.call(
        'classify_segment_decision',
        {
            'words': words,
            'targets': list(targets.targets),
            'complete': bool(targets.complete),
            'cwd': cwd,
            'worktree': worktree,
            'git_subcommand': git_subcommand,
            'git_verdict': git_verdict,
            'is_readonly_cmd': base in analysis._READONLY_COMMANDS,
            'is_destructive_cmd': bool(analysis._is_destructive_command(segment)),
        },
    )
    return str(res['class']), str(res['cwd'])


def _segment_classes(command, cwd: str, worktree: str) -> list[str]:
    from lib.project_mod import command_analysis as analysis
    if not isinstance(command, str) or not command.strip():
        return ['unknown']
    try:
        if analysis._git_guard_classify(command, require_known_segments=True) == 'readonly':
            return ['read_only']
        if analysis.command_segment_executes_substitution(command) or '<<' in command:
            return ['unknown']
        classes = []
        for segment in analysis._split_pipeline(command):
            verdict, cwd = _segment_class(segment, cwd, worktree)
            classes.append(verdict)
    except Exception:
        logger.debug('restart-cut command classification refused by the parser', exc_info=True)
        return ['unknown']
    return classes


def run_command_effect_class(command: str, cwd: str, worktree: str) -> str:
    """The effect class of one shell command run at ``cwd`` in ``worktree``."""
    classes = _segment_classes(command, cwd, worktree)
    return str(_bridge.call('aggregate_segment_classes', {'classes': classes}))


def cut_call_effect_class(tool_name: str, arguments, *, declared: str, worktree: str | None) -> str:
    """The class of one cut call: ``read_only``, ``idempotent``, ``verifiable`` or ``unknown``."""
    if declared in ('read_only', 'idempotent'):
        return declared
    if tool_name != 'run_command':
        return 'unknown'
    if isinstance(arguments, str):
        import json
        try:
            arguments = json.loads(arguments)
        except ValueError:
            return 'unknown'
    if not isinstance(arguments, Mapping):
        return 'unknown'
    from lib.tools.project import RUN_COMMAND_DIRECTORY_KEYS
    directory = next((arguments[key] for key in RUN_COMMAND_DIRECTORY_KEYS
                      if isinstance(arguments.get(key), str) and arguments[key]), None)
    if not worktree:
        verdict = run_command_effect_class(arguments.get('command'), _resolve('/', directory or '.'), '\0')
        return 'read_only' if verdict == 'read_only' else 'unknown'
    root = str(_bridge.call('posix_normpath', {'path': worktree}))
    cwd = _resolve(root, directory or root)
    if not _inside(cwd, root):
        return 'unknown'
    return run_command_effect_class(arguments.get('command'), cwd, root)


def _run_command_repeatable(arguments, worktree: str | None) -> bool:
    if isinstance(arguments, str):
        import json
        try:
            arguments = json.loads(arguments)
        except ValueError:
            return False
    if not isinstance(arguments, Mapping):
        return False
    from lib.tools.project import RUN_COMMAND_DIRECTORY_KEYS
    directory = next((arguments[key] for key in RUN_COMMAND_DIRECTORY_KEYS
                      if isinstance(arguments.get(key), str) and arguments[key]), None)
    if not worktree:
        return run_command_effect_class(
            arguments.get('command'), _resolve('/', directory or '.'), '\0') == 'read_only'
    root = str(_bridge.call('posix_normpath', {'path': worktree}))
    cwd = _resolve(root, directory or root)
    if not _inside(cwd, root):
        return False
    return set(_segment_classes(arguments.get('command'), cwd, root)) <= {'read_only', 'rerunnable'}


def repeatable_cut_call(row: Mapping, *, worktree: str | None) -> bool:
    """Whether running this recorded call once more is harmless, whatever it already did."""
    effect = row.get('executionEffect')
    effect = effect if isinstance(effect, Mapping) else {}
    if effect.get('state') == 'not_started':
        return True
    name = str(row.get('toolName') or '')
    declared = effect.get('recovery')
    if not isinstance(declared, str) or not declared:
        from lib.tools.registry import declared_effect_recovery
        declared = declared_effect_recovery(name) or 'reconcile'
    if declared in ('read_only', 'idempotent'):
        return True
    return name == 'run_command' and _run_command_repeatable(row.get('toolArgs'), worktree)


def _cut(row: Mapping) -> bool:
    from lib.tool_results.tool_round_replay import UNRECORDED_TOOL_RESULT_FIELD
    return (row.get(RESTART_CUT_FIELD) is True or row.get(UNRECORDED_TOOL_RESULT_FIELD) is True
            or not isinstance(row.get('toolContent'), str))


def repeatable_restart_cut_batch(rows, *, worktree: str | None) -> tuple[int, ...]:
    """Positions of the Turn's last tool batch when a restart cut it and every call is repeatable."""
    from lib.tool_results.tool_round_identity import execution_batch_keys
    rows = list(rows) if isinstance(rows, (list, tuple)) else []
    calls = [index for index, row in enumerate(rows)
             if isinstance(row, Mapping) and isinstance(row.get('toolCallId'), str) and row['toolCallId']]
    if not calls:
        return ()
    keys = execution_batch_keys(rows)
    batch = tuple(index for index in calls if keys[index] == keys[calls[-1]])
    if not any(_cut(rows[index]) for index in batch):
        return ()
    if not all(repeatable_cut_call(rows[index], worktree=worktree) for index in batch):
        return ()
    return batch


def without_positions(rows, positions) -> list:
    dropped = set(positions)
    return [row for index, row in enumerate(rows) if index not in dropped]


__all__ = ['RESTART_CUT_FIELD', 'SAFE_CLASSES', 'cut_call_effect_class', 'repeatable_cut_call',
           'repeatable_restart_cut_batch', 'run_command_effect_class', 'without_positions']
