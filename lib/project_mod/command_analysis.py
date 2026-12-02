"""Pure command-string / command-output analysis.

Single-path Rust vertical cutover backed by the standalone pure-Rust
``tofu-project`` engine (``packages/tofu-project/``). All lexical parsing,
output cleanup, sed/formatter/write-target analysis, Git invocation
classification and read hardening, catastrophic-delete abstract interpretation,
dangerous-command judging, and recursive-scan guards execute in Rust with zero
Python fallback.
"""

import os
import re
from collections import namedtuple

from lib.log import get_logger
from lib.project_mod import _rust_bridge
from lib.project_mod.command_structure import (  # noqa: F401
    Compound,
    ItemRun,
    RewriteText,
    ShellStructureUnknown,
    SimpleCommand,
    Subshell,
    control_structure,
    parse_shell_structure,
)
from lib.project_mod.config import DANGEROUS_PATTERNS  # noqa: F401

logger = get_logger(__name__)

_re = re

_ANSI_ESC_RE = re.compile(r'\x1b\[[0-9;]*[A-Za-z]|\x1b\][^\x07]*\x07|\x1b[()][A-B012]')
_PROGRESS_RE = re.compile(r'^(.*?)\s*\d+%\|[^|]*\|\s*\d+/\d+\s*\[[^\]]*\](.*)$')
_DEVICE_RE = re.compile(r'(?:cuda|gpu|device|rank|worker)[\s:_]*(\d+)', re.IGNORECASE)
_FS_HEAVY_RE = re.compile(r'\b(du|find|locate|tree|wc\s+-|cloc|sloccount|ncdu|fd)\b')
_REDIRECT_TO_DEV_NULL = _re.compile(r'[12]?>+\s*/dev/null\b')
_REDIRECT_PATTERN = _re.compile(r'[12]?>>?(?!&)')
_SED_INPLACE = _re.compile(r'\bsed\b.*\s-i')
_AWK_INPLACE = _re.compile(r'\b\w*awk\b.*?\s(?:-i|--include)[\s=]*\S*inplace')
_DANGEROUS_RE = re.compile('|'.join(f'(?:{p})' for p in DANGEROUS_PATTERNS))
_REDIR_FUSED_RE = re.compile(r'^\d*(?:>>?|<|&>|>&)\S')
_REDIR_BARE_RE = re.compile(r'^\d*(?:>>?|<|&>|>&)$')
_ENV_ASSIGNMENT_GUARD_RE = _re.compile(r'^[A-Za-z_][A-Za-z0-9_]*=')
_SCAN_ENV_REF_RE = re.compile(r'\$\{?([A-Za-z_][A-Za-z0-9_]*)')

_DELETE_COMMANDS = frozenset({'rm', 'rmdir', 'unlink'})
_MIN_DELETE_DEPTH = max(1, int(os.environ.get('TOFU_MIN_DELETE_DEPTH', '2')))
_MAX_WRAPPER_DEPTH = 8

_GIT_READONLY_SUBCOMMANDS = frozenset({
    'status', 'log', 'diff', 'show', 'branch', 'tag',
    'remote', 'describe', 'rev-parse', 'rev-list',
    'ls-files', 'ls-tree', 'ls-remote', 'merge-base', 'cat-file', 'for-each-ref', 'name-rev',
    'check-ignore', 'version', 'cherry',
    'blame', 'shortlog', 'reflog',
    'config', 'stash',
    'count-objects',
})
_GIT_DESTRUCTIVE_SUBCOMMANDS = frozenset({
    'checkout', 'switch', 'reset', 'clean', 'rm', 'mv',
    'stash', 'rebase', 'merge', 'cherry-pick', 'revert',
    'apply', 'am', 'pull', 'fetch', 'push', 'clone', 'init',
    'add', 'commit', 'restore',
})
_WRITE_TARGET_COMMANDS = {
    'rm': 'all_args',
    'rmdir': 'all_args',
    'unlink': 'all_args',
    'touch': 'all_args',
    'chmod': 'all_args',
    'chown': 'all_args',
    'chgrp': 'all_args',
    'cp': 'last_arg',
    'mv': 'last_arg',
    'install': 'last_arg',
    'patch': 'all_args',
    'tar': 'opaque',
    'unzip': 'opaque',
    'gunzip': 'all_args',
    'sed': 'sed_special',
}

_HARMLESS_GIT_CONFIG = frozenset({
    'core.fsmonitor=false',
    'log.showSignature=false',
    'format.pretty=medium',
    'gc.auto=0',
    'maintenance.auto=false',
})

_GIT_GUARD_GLOBAL_VALUE_OPTS = frozenset({
    '-C', '-c', '--git-dir', '--work-tree', '--namespace', '--config-env',
})
_GIT_GUARD_GLOBAL_BARE_FLAGS = frozenset({
    '-p', '-P', '--paginate', '--no-pager', '--bare',
    '--no-replace-objects', '--literal-pathspecs', '--glob-pathspecs',
    '--noglob-pathspecs', '--icase-pathspecs', '--no-optional-locks',
    '--version', '--help',
})

_READONLY_COMMANDS = frozenset({
    'grep', 'egrep', 'fgrep', 'rg', 'ag', 'ack',
    'cat', 'head', 'tail', 'less', 'more', 'bat',
    'ls', 'dir', 'tree', 'stat', 'file', 'du', 'df',
    'find', 'fd', 'fdfind', 'locate', 'which', 'whereis', 'type',
    'wc', 'sort', 'uniq', 'cut', 'tr', 'sed', 'column',
    'awk', 'gawk', 'mawk', 'nawk', 'goawk',
    'diff', 'cmp', 'comm', 'md5sum', 'sha256sum', 'sha1sum',
    'echo', 'printf', 'true', 'false', 'test', '[',
    'env', 'printenv', 'whoami', 'id', 'hostname',
    'date', 'cal', 'uptime', 'uname',
    'pwd', 'basename', 'dirname', 'realpath', 'readlink',
    'ps', 'top', 'htop', 'free', 'vmstat', 'lsof', 'pgrep',
    'ping', 'dig', 'nslookup', 'host', 'traceroute',
    'jq', 'yq',
})

_ShellWord = namedtuple('_ShellWord', ['text', 'start', 'end', 'squote', 'dquote'])
_WordShape = namedtuple('_WordShape', 'computed hidden multiple')
_CommandTargets = namedtuple(
    '_CommandTargets',
    'words targets complete program_text word_indices',
    defaults=((), ()),
)
GitApplyEvidence = namedtuple(
    'GitApplyEvidence', 'risky_options unknown_options report_only')
GitWorktreeLifecycle = namedtuple(
    'GitWorktreeLifecycle', 'operation paths forced')
GitIntegrationEvidence = namedtuple(
    'GitIntegrationEvidence', 'risky_options unknown_options external_options')


def _to_command_targets(raw):
    return _CommandTargets(
        tuple(raw['words']),
        tuple(raw['targets']),
        bool(raw['complete']),
        tuple(raw['program_text']),
        tuple(int(i) for i in raw['word_indices']),
    )


def _serialize_env(mapping):
    if mapping is None:
        return None
    return {str(k): str(v) for k, v in mapping.items()}


# ── Output cleanup ──────────────────────────────────────────────────────

def _mask_quoted_literals(command):
    return _rust_bridge.call('mask_quoted_literals', {'command': command or ''})


def _extract_progress_label(line):
    return _rust_bridge.call('extract_progress_label', {'line': line})


def _extract_progress_pct(line):
    return _rust_bridge.call('extract_progress_pct', {'line': line})


def _extract_device_ids(lines):
    return _rust_bridge.call('extract_device_ids', {'lines': list(lines)})


def _extract_accelerator_ids(lines):
    return _rust_bridge.call('extract_accelerator_ids', {'lines': list(lines)})


def _extract_ordinal_ids(lines):
    return _rust_bridge.call('extract_ordinal_ids', {'lines': list(lines)})


def _format_cuda_device_range(ids):
    return _rust_bridge.call('format_cuda_device_range', {'ids': [int(i) for i in ids]})


def _line_fingerprint(line):
    return _rust_bridge.call('line_fingerprint', {'line': line})


def _clean_command_output(output):
    if not output:
        return output or ''
    return _rust_bridge.call('clean_command_output', {'output': output})


# ── Shell lexing, pipeline splitting, wrappers, bindings ────────────────

def _shell_words(s, *, strict=False, redirects=False):
    raw = _rust_bridge.call('shell_words', {
        'source': s or '',
        'strict': bool(strict),
        'redirects': bool(redirects),
    })
    return [
        _ShellWord(w['text'], int(w['start']), int(w['end']),
                   bool(w['squote']), bool(w['dquote']))
        for w in raw
    ]


def _split_pipeline(cmd):
    return _rust_bridge.call('split_pipeline', {'command': cmd or ''})


def _split_pipeline_spans(cmd, *, keep_substitutions=False):
    raw = _rust_bridge.call('split_pipeline_spans', {
        'command': cmd or '',
        'keep_substitutions': bool(keep_substitutions),
    })
    return [(int(s), int(e)) for s, e in raw]


def pipeline_span_separator(raw):
    sep, has_sub, has_ctrl = _rust_bridge.call('pipeline_span_separator', {'raw': raw or ''})
    return sep, bool(has_sub), bool(has_ctrl)


def _literal_heredoc_body_view(command):
    if not command:
        return command or ''
    return _rust_bridge.call('literal_heredoc_body_view', {'command': command})


def command_rewrite_text(command):
    if not command:
        return RewriteText('', ())
    raw = _rust_bridge.call('command_rewrite_text', {'command': command})
    if raw is None:
        return None
    return RewriteText(raw['view'], tuple((int(s), int(e)) for s, e in raw['ranges']))


def shell_source_has_expansion(source, *, pathname=True):
    return bool(_rust_bridge.call('shell_source_has_expansion', {
        'source': source or '',
        'pathname': bool(pathname),
    }))


def command_segment_words(source):
    return _rust_bridge.call('command_segment_words', {'source': source or ''})


def command_segment_word_shapes(source):
    raw = _rust_bridge.call('command_segment_word_shapes', {'source': source or ''})
    return [_WordShape(bool(w['computed']), bool(w['hidden']), bool(w['multiple'])) for w in raw]


def control_flow_view(segment):
    return _rust_bridge.call('control_flow_view', {'segment': segment or ''})


def peeled_command(segment):
    return _rust_bridge.call('peeled_command', {'segment': segment or ''})


def command_segment_wrapper_view(source):
    return _rust_bridge.call('command_segment_wrapper_view', {'source': source or ''})


def command_segment_dynamic_kinds(source):
    return frozenset(_rust_bridge.call('command_segment_dynamic_kinds', {'source': source or ''}))


def shell_arithmetic_is_flat(interpreter='/bin/sh'):
    return bool(_rust_bridge.call('shell_arithmetic_is_flat', {'interpreter': interpreter}))


def command_substitution_bodies(source, *, quoted_only=False):
    raw = _rust_bridge.call('command_substitution_bodies', {
        'source': source or '',
        'quoted_only': bool(quoted_only),
    })
    if raw is None:
        return None
    return [(int(s), int(e), b) for s, e, b in raw]


def command_segment_executes_substitution(source):
    return bool(_rust_bridge.call('command_segment_executes_substitution', {'source': source or ''}))


def command_segment_output_targets(source):
    return _to_command_targets(
        _rust_bridge.call('command_segment_output_targets', {'source': source or ''}))


def command_segment_discardable_redirect_split(source):
    raw = _rust_bridge.call('command_segment_discardable_redirect_split', {'source': source or ''})
    return None if raw is None else (raw[0], raw[1])


def _substitute_shell_bindings(source, bindings):
    return _rust_bridge.call('substitute_shell_bindings', {
        'source': source or '',
        'bindings': dict(bindings) if bindings else {},
    })


def _shell_bindings_after(source, bindings):
    return _rust_bridge.call('shell_bindings_after', {
        'source': source or '',
        'bindings': dict(bindings) if bindings else {},
    })


def _has_unquoted_shell_metachars(cmd):
    return bool(_rust_bridge.call('has_unquoted_shell_metachars', {'command': cmd or ''}))


def _unwrap_command_parts(parts):
    return _rust_bridge.call('unwrap_command_parts', {'parts': list(parts)})


def process_wrapper_operand(words, index=0):
    return _rust_bridge.call('process_wrapper_operand', {
        'words': list(words),
        'index': int(index),
    })


def unwrap_process_wrappers(words):
    return _rust_bridge.call('unwrap_process_wrappers', {'words': list(words)})


# ── Write targets, sed/formatter, readonly & destructive verdicts ───────

def literal_sed_effects(arguments, *, shapes=()):
    raw = _rust_bridge.call('literal_sed_effects', {
        'arguments': list(arguments),
        'shapes': [
            {'computed': bool(s.computed), 'hidden': bool(s.hidden), 'multiple': bool(s.multiple)}
            for s in shapes
        ],
    })
    return None if raw is None else (bool(raw[0]), tuple(raw[1]))


def command_segment_formatter_writes(source):
    raw = _rust_bridge.call('command_segment_formatter_writes', {'source': source or ''})
    if raw is None:
        return None
    return (bool(raw[0]), tuple(raw[1]), bool(raw[2]), bool(raw[3]))


def command_segment_targets(source):
    return _to_command_targets(
        _rust_bridge.call('command_segment_targets', {'source': source or ''}))


def command_segment_literal_targets(source, *, shell_outputs_only=False):
    return tuple(_rust_bridge.call('command_segment_literal_targets', {
        'source': source or '',
        'shell_outputs_only': bool(shell_outputs_only),
    }))


def _extract_write_targets(command, cwd=''):
    raw = _rust_bridge.call('extract_write_targets', {
        'command': command or '',
        'cwd': cwd or '',
    })
    return None if raw is None else set(raw)


def _filter_changes_by_targets(changes, write_targets, cwd):
    return _rust_bridge.call('filter_changes_by_targets', {
        'changes': list(changes),
        'write_targets': None if write_targets is None else list(write_targets),
    })


def _command_checkout_mutation(command, cwd=''):
    return bool(_rust_bridge.call('command_checkout_mutation', {
        'command': command or '',
        'cwd': cwd or '',
    }))


def readonly_command_verdict(command):
    return _rust_bridge.call('readonly_command_verdict', {'command': command or ''})


def run_command_requires_approval(command):
    return bool(_rust_bridge.call('run_command_requires_approval', {'command': command or ''}))


def _is_destructive_command(command):
    return bool(_rust_bridge.call('is_destructive_command', {'command': command or ''}))


# ── Git invocation & guard classification ───────────────────────────────

def git_command_words(words):
    return _rust_bridge.call('git_command_words', {'words': list(words)})


def git_invocation_parts(args):
    raw = _rust_bridge.call('git_invocation_parts', {'args': list(args)})
    return None if raw is None else (raw[0], list(raw[1]))


def git_apply_option_evidence(args):
    raw = _rust_bridge.call('git_apply_option_evidence', {'args': list(args)})
    return GitApplyEvidence(
        tuple(raw['risky_options']),
        tuple(raw['unknown_options']),
        bool(raw['report_only']),
    )


def _git_worktree_add_destination(args):
    return _rust_bridge.call('git_worktree_add_destination', {'args': list(args)})


def git_worktree_lifecycle(args):
    raw = _rust_bridge.call('git_worktree_lifecycle', {'args': list(args)})
    if raw is None:
        return None
    return GitWorktreeLifecycle(raw['operation'], tuple(raw['paths']), bool(raw['forced']))


def git_integration_option_evidence(subcommand, args):
    raw = _rust_bridge.call('git_integration_option_evidence', {
        'subcommand': subcommand,
        'args': list(args),
    })
    return GitIntegrationEvidence(
        tuple(raw['risky_options']),
        tuple(raw['unknown_options']),
        tuple(raw['external_options']),
    )


def _classify_git_invocation(args, *, require_known_options=False):
    return _rust_bridge.call('classify_git_invocation', {
        'args': list(args),
        'require_known_options': bool(require_known_options),
    })


def _lease_free_git_segment(command):
    return _rust_bridge.call('lease_free_git_segment', {'command': command or ''})


def git_read_expansion_inert(source):
    return bool(_rust_bridge.call('git_read_expansion_inert', {'source': source or ''}))


def _lease_free_git_command(command):
    return _rust_bridge.call('lease_free_git_command', {'command': command or ''})


def command_requires_workspace_runtime(command):
    return bool(_rust_bridge.call('command_requires_workspace_runtime', {'command': command or ''}))


def harden_git_inspections(command):
    if not command:
        return command or ''
    return _rust_bridge.call('harden_git_inspections', {'command': command})


def _git_guard_classify(command, *, require_known_segments=False):
    return _rust_bridge.call('git_guard_classify', {
        'command': command or '',
        'require_known_segments': bool(require_known_segments),
    })


# ── Catastrophic delete guard & dangerous command judge ─────────────────

def _catastrophic_delete_detail(command, cwd=None, *, environment=os.environ):
    if not command:
        return None
    ws_real = None
    try:
        from lib.project_mod.abs_path_guard import is_restricted
        if cwd and is_restricted():
            ws_real = os.path.realpath(cwd)
    except Exception as error:
        logger.debug('[RunCommand] workspace containment resolve failed: %s', error)
        ws_real = None
    raw = _rust_bridge.call('catastrophic_delete_detail', {
        'command': command,
        'cwd': cwd,
        'environment': _serialize_env(environment),
        'home': os.path.expanduser('~'),
        'min_delete_depth': int(_MIN_DELETE_DEPTH),
        'ws_real': ws_real,
    })
    return None if raw is None else (raw[0], raw[1], raw[2])


def resolve_delete_targets(command, cwd=None, *, environment=os.environ):
    if not command or not command.strip():
        return []
    raw = _rust_bridge.call('resolve_delete_targets', {
        'command': command,
        'cwd': cwd,
        'environment': _serialize_env(environment),
        'home': os.path.expanduser('~'),
    })
    return [
        (entry['operand'], entry['candidates'], set(entry['unproven']))
        for entry in raw
    ]


def delete_refusal_message(detail):
    target, reason, why = detail
    return _rust_bridge.call('delete_refusal_message', {
        'target': target,
        'reason': reason,
        'why': why,
    })


def _is_catastrophic_delete(command, cwd=None, *, environment=os.environ):
    detail = _catastrophic_delete_detail(command, cwd=cwd, environment=environment)
    return detail[0] if detail else None


def dangerous_command_rule(command):
    if not command or not command.strip():
        return None
    return _rust_bridge.call('dangerous_command_rule', {'command': command})


def _is_dangerous_command(command):
    return bool(_rust_bridge.call('is_dangerous_command', {'command': command or ''}))


# ── Bounded / unbounded recursive scan & grep filesystem guards ─────────

def _bound_scan_segments(command, timeout_binary, seconds, timeout_args=None):
    raw = _rust_bridge.call('bound_scan_segments', {
        'command': command or '',
        'timeout_binary': timeout_binary or '',
        'seconds': int(seconds),
        'timeout_args': None if timeout_args is None else list(timeout_args),
    })
    return raw[0], int(raw[1])


def _unbounded_recursive_scan_target(command, cwd=None):
    if not command or not command.strip():
        return None
    env = {'HOME': os.path.expanduser('~')}
    for name in _SCAN_ENV_REF_RE.findall(command):
        val = os.environ.get(name)
        if val is not None:
            env[name] = val
    return _rust_bridge.call('unbounded_recursive_scan_target', {
        'command': command,
        'cwd': cwd,
        'env': env,
    })


def _strip_redirection_tokens(tokens):
    return _rust_bridge.call('strip_redirection_tokens', {'tokens': list(tokens)})


def _grep_segment_reads_filesystem(parts):
    texts = [part.text if isinstance(part, _ShellWord) else part for part in parts]
    return bool(_rust_bridge.call('grep_segment_reads_filesystem', {'parts': texts}))


def _grep_filesystem_segment(command):
    return _rust_bridge.call('grep_filesystem_segment', {'command': command or ''})
