"""Resolve Git effects once for approval, the Git guard, the workspace-isolation
guard, and read preparation.

Single-path Rust cutover backed by `packages/tofu-project/src/git_scope.rs`.
"""

from dataclasses import dataclass
import os

from lib.project_mod import _rust_bridge
from .workspace_lease import _checkout_identity

UNRESOLVED_CWD = '/dev/null/tofu-unresolved-cwd'


@dataclass(frozen=True)
class CwdChange:
    """A command that moves the shell's cwd; *target* None when decided at run time."""
    target: str | None
    certain: bool


@dataclass(frozen=True)
class GitCommandScope:
    start: int
    end: int
    classification: str | None
    paths: tuple[str, ...]
    future_paths: tuple[str, ...] = ()
    creates_checkout: bool = False
    execution_cwds: tuple[str, ...] = ()
    subcommand: str = ''
    presence_paths: tuple[str, ...] | None = None
    directory_steps: tuple[str, ...] = ()
    target_unresolved: bool = False

    def presence_roots(self):
        if self.presence_paths is not None:
            return self.presence_paths
        roots = set()
        for path in self.paths:
            identity = None if path in self.future_paths else _checkout_identity(path)
            roots.add(identity[0] if identity else path)
        return tuple(sorted(roots))


def shell_cwd_change(segment):
    """How one simple command, reserved words already peeled, moves the shell's cwd."""
    raw = _rust_bridge.call('shell_cwd_change', {'segment': segment or ''})
    return None if raw is None else CwdChange(raw['target'], bool(raw['certain']))


def leading_cd_directory(command, base):
    """Where *command*'s leading literal ``cd`` steps leave the shell, else *base*."""
    return _rust_bridge.call('leading_cd_directory', {
        'command': command or '',
        'base': os.fspath(base) if base is not None else '',
    })


def cwd_change_targets(cwds, change, cdpath=''):
    """The directories *change* may enter from each of *cwds*."""
    raw = _rust_bridge.call('cwd_change_targets', {
        'cwds': [os.fspath(c) for c in cwds],
        'change': {'target': change.target, 'certain': bool(change.certain)},
        'cdpath': cdpath or '',
    })
    return set(raw)


def literal_loop_body_openers(source, spans):
    """``{span index: (frame, command)}`` for each first command of a literal loop body."""
    raw = _rust_bridge.call('literal_loop_body_openers', {
        'source': source or '',
        'spans': [[int(s), int(e)] for s, e in spans],
    })
    return {
        int(k): ((frame[0], tuple(frame[1])), cmd)
        for k, (frame, cmd) in raw.items()
    }


def loop_body_cd_targets(opener):
    """Directories a literal loop body's opening ``cd /abs/$NAME`` enters, else None."""
    if opener is None:
        return None
    (variable, values), command = opener
    raw = _rust_bridge.call('loop_body_cd_targets', {
        'opener': [[variable, list(values)], command],
    })
    return None if raw is None else set(raw)


def repeated_cwd_changes(source, spans):
    """``{span index: directories}`` that repeated bodies may enter from that span on."""
    raw = _rust_bridge.call('repeated_cwd_changes', {
        'source': source or '',
        'spans': [[int(s), int(e)] for s, e in spans],
    })
    return {int(k): set(v) for k, v in raw.items()}


def leading_cd_enters(command, start, path, targets):
    """Whether the literal ``cd PATH`` segment at offset *start* surely enters *targets*."""
    return bool(_rust_bridge.call('leading_cd_enters', {
        'command': command or '',
        'start': int(start),
        'path': path or '',
        'targets': [os.fspath(t) for t in targets],
    }))


def git_metadata_mutation_mode(subcommand, args):
    """Proven native metadata effects, not risk/authorization downgrades."""
    return _rust_bridge.call('git_metadata_mutation_mode', {
        'subcommand': subcommand or '',
        'args': list(args),
    })


def git_command_scopes(command, base, *, environment, strict=True, certain_leading_cd=False):
    """Return per-Git-segment effects through literal cwd/control flow."""
    resolved_base = os.fspath(base) if base else os.getcwd()
    raw = _rust_bridge.call('git_command_scopes', {
        'command': command or '',
        'base': resolved_base,
        'environment': {str(k): str(v) for k, v in environment.items()},
        'strict': bool(strict),
        'certain_leading_cd': bool(certain_leading_cd),
    })
    return tuple(
        GitCommandScope(
            start=int(entry['start']),
            end=int(entry['end']),
            classification=entry['classification'],
            paths=tuple(entry['paths']),
            future_paths=tuple(entry['future_paths']),
            creates_checkout=bool(entry['creates_checkout']),
            execution_cwds=tuple(entry['execution_cwds']),
            subcommand=entry['subcommand'],
            presence_paths=(None if entry['presence_paths'] is None
                            else tuple(entry['presence_paths'])),
            directory_steps=tuple(entry['directory_steps']),
            target_unresolved=bool(entry['target_unresolved']),
        )
        for entry in raw
    )
