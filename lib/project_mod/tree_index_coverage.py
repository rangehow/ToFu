"""Coverage of the project file index: the files Git considers part of a project.

Bytewise Git ``dir.c`` / ``wildmatch.c`` pattern compilation and evaluation are
backed by ``tofu-project-cli`` (``packages/tofu-project/src/ignore_coverage.rs``).
Entry points: ``root_policy``, ``IgnorePolicy``, ``load_rules``, ``verdict``,
``excluded``, ``eval_dir_batch``, ``IGNORE_RULE_FILES``.
"""

from __future__ import annotations

import base64
import bisect
import os
import stat

from lib.log import get_logger
from lib.project_mod import _rust_bridge
from lib.project_mod.config import IGNORE_DIRS

logger = get_logger(__name__)

# Per-directory ignore files honoured by both rg and fd.
IGNORE_RULE_FILES = ('.gitignore', '.ignore')


def _b64(raw: bytes) -> str:
    return base64.b64encode(raw).decode('ascii')


class RuleList:
    """One ignore file's patterns: Git's last-matching-pattern verdict."""

    __slots__ = ('strip', 'fold', '_data_b64', '_handle', '_gen', '_count')

    def __init__(self, data: bytes, strip: int, fold: bool):
        self.strip = int(strip)
        self.fold = bool(fold)
        self._data_b64 = _b64(data)
        self._handle = 0
        self._gen = -1
        self._count = 0
        self._ensure_handle()

    def _ensure_handle(self) -> int:
        gen = _rust_bridge.daemon_generation()
        if self._handle and self._gen == gen:
            return self._handle
        res = _rust_bridge.call('cov_compile_rules', {
            'data_b64': self._data_b64,
            'strip': self.strip,
            'fold': self.fold,
        })
        self._handle = int(res['handle'])
        self._count = int(res['count'])
        self._gen = _rust_bridge.daemon_generation()
        return self._handle

    @property
    def negated(self) -> int:
        return self._count

    def verdict(self, rel_b: bytes, name_b: bytes, is_dir: bool):
        """True: excluded; False: re-included; None: no pattern matches."""
        return _rust_bridge.call('cov_verdict', {
            'handles': [self._ensure_handle()],
            'rel_b64': _b64(rel_b),
            'name_b64': _b64(name_b),
            'is_dir': bool(is_dir),
        })


def verdict(lists, rel_b: bytes, name_b: bytes, is_dir: bool):
    """The deciding verdict across *lists*, ordered from highest precedence down."""
    if not lists:
        return None
    return _rust_bridge.call('cov_verdict', {
        'handles': [rules._ensure_handle() for rules in lists],
        'rel_b64': _b64(rel_b),
        'name_b64': _b64(name_b),
        'is_dir': bool(is_dir),
    })


def excluded(lists, rel_b: bytes, name_b: bytes, is_dir: bool) -> bool:
    return verdict(lists, rel_b, name_b, is_dir) is True


def eval_dir_batch(gitignore, dot_ignore, tracked_only: bool, items):
    """Batch-evaluate ``[(rel_b, name_b, is_dir), ...]`` -> ``[(dot, pruned), ...]``."""
    if not items:
        return []
    return _rust_bridge.call('cov_eval_dir_batch', {
        'gitignore_handles': [r._ensure_handle() for r in gitignore],
        'dot_ignore_handles': [r._ensure_handle() for r in dot_ignore],
        'ignore_dirs': sorted(IGNORE_DIRS),
        'tracked_only': bool(tracked_only),
        'items': [[_b64(rel_b), _b64(name_b), bool(is_dir)] for rel_b, name_b, is_dir in items],
    })


def load_rules(path, strip, fold, *, nofollow=False):
    """Compile one ignore file, or None when it is absent, unreadable or empty."""
    if not path:
        return None
    flags = os.O_RDONLY | getattr(os, 'O_NONBLOCK', 0) | getattr(os, 'O_CLOEXEC', 0)
    if nofollow:
        flags |= getattr(os, 'O_NOFOLLOW', 0)
    try:
        fd = os.open(path, flags)
    except OSError as error:
        if not isinstance(error, (FileNotFoundError, NotADirectoryError)):
            logger.debug('[TreeIndex] ignore file %s unreadable: %s', path, error)
        return None
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            return None
        chunks = []
        while True:
            chunk = os.read(fd, 1 << 16)
            if not chunk:
                break
            chunks.append(chunk)
    except OSError as error:
        logger.debug('[TreeIndex] ignore file %s unreadable: %s', path, error)
        return None
    finally:
        os.close(fd)
    rules = RuleList(b''.join(chunks), strip, fold)
    return rules if rules._count else None


class IgnorePolicy:
    """Ignore files and tracked paths behind one index build."""

    __slots__ = ('root', 'fold', 'gitignore', 'dot_ignore', 'tracked', 'nested',
                 'nested_complete', 'partial_dirs')

    def __init__(self, root, fold, gitignore, dot_ignore, tracked):
        self.root, self.fold = root, fold
        self.gitignore, self.dot_ignore = gitignore, dot_ignore
        self.tracked = tracked
        self.nested = {}
        self.nested_complete = False
        self.partial_dirs = []

    def is_tracked(self, rel_b):
        tracked = self.tracked
        if not tracked:
            return False
        i = bisect.bisect_left(tracked, rel_b)
        return i < len(tracked) and tracked[i] == rel_b

    def has_tracked_below(self, rel_dir_b):
        tracked = self.tracked
        if not tracked:
            return False
        prefix = rel_dir_b + b'/'
        i = bisect.bisect_left(tracked, prefix)
        return i < len(tracked) and tracked[i].startswith(prefix)

    def enter(self, rel_dir, entries, tracked_only, gitignore, dot_ignore):
        strip = len(os.fsencode(rel_dir)) + 1
        own_gitignore = own_dot = None
        entry = entries.get('.gitignore')
        if entry is not None and not tracked_only:
            own_gitignore = load_rules(entry.path, strip, self.fold, nofollow=True)
        entry = entries.get('.ignore')
        if entry is not None:
            own_dot = load_rules(entry.path, strip, False)
        if own_gitignore is not None or own_dot is not None:
            self.nested[rel_dir] = (own_gitignore, own_dot)
        return _extend(gitignore, dot_ignore, own_gitignore, own_dot)

    def _lists_below(self, rel_dir, gitignore, dot_ignore):
        if rel_dir in self.nested or self.nested_complete:
            own = self.nested.get(rel_dir, (None, None))
        else:
            base = os.path.join(self.root, rel_dir)
            strip = len(os.fsencode(rel_dir)) + 1
            own = (load_rules(os.path.join(base, '.gitignore'), strip, self.fold, nofollow=True),
                   load_rules(os.path.join(base, '.ignore'), strip, False))
            self.nested[rel_dir] = own
        return _extend(gitignore, dot_ignore, *own)

    def admits_untracked(self, rel):
        parts = rel.split('/')
        gitignore, dot_ignore = self.gitignore, self.dot_ignore
        last = len(parts) - 1
        for depth, part in enumerate(parts):
            is_dir = depth < last
            if part == '.git' or (is_dir and part in IGNORE_DIRS):
                return False
            rel_dir = '/'.join(parts[:depth + 1])
            rel_b, name_b = os.fsencode(rel_dir), os.fsencode(part)
            dot = verdict(dot_ignore, rel_b, name_b, is_dir) if dot_ignore else None
            if dot or (dot is None and excluded(gitignore, rel_b, name_b, is_dir)):
                return False
            if is_dir:
                gitignore, dot_ignore = self._lists_below(rel_dir, gitignore, dot_ignore)
        return True


def _extend(gitignore, dot_ignore, own_gitignore, own_dot):
    if own_gitignore is not None:
        gitignore = (own_gitignore,) + gitignore
    if own_dot is not None:
        dot_ignore = (own_dot,) + dot_ignore
    return gitignore, dot_ignore


def _git_view(root, *, tracked):
    """``(top_level, info_exclude, excludes_file, fold, tracked_paths)`` or None."""
    from lib.git_checkpoint_policy import git_policy_environment
    from lib.git_runtime import (
        GIT_METADATA_CWD, GIT_STALL_SECONDS, GitExecutableUnavailable, git_executable)
    from lib.project_mod.activity_supervised_process import run_activity_supervised

    try:
        git = git_executable()
    except GitExecutableUnavailable as error:
        logger.debug('[TreeIndex] no Git for %s: %s', root, error)
        return None
    environment = git_policy_environment()
    environment['GIT_OPTIONAL_LOCKS'] = '0'

    def run(*args):
        return run_activity_supervised(
            [git, '-c', 'core.fsmonitor=false', '-C', root, *args],
            cwd=GIT_METADATA_CWD, env=environment, stall_seconds=GIT_STALL_SECONDS,
            binary=True)

    located = run('rev-parse', '--is-inside-work-tree', '--show-prefix',
                  '--git-path', 'info/exclude')
    lines = located.stdout.split(b'\n')
    if located.returncode != 0 or len(lines) != 4 or lines[0] != b'true' or lines[3]:
        return None
    top_level = lines[1] == b''
    info_exclude = os.path.join(root, os.fsdecode(lines[2]))
    fold, excludes_file = False, _default_excludes_file()
    configured = run('config', '-z', '--get-regexp', r'^core\.(excludesfile|ignorecase)$')
    if configured.returncode == 0:
        for record in configured.stdout.split(b'\0'):
            key, assigned, value = record.partition(b'\n')
            if key == b'core.ignorecase':
                fold = _git_bool(value) if assigned else True
            elif key == b'core.excludesfile':
                excludes_file = os.path.join(
                    root, os.path.expanduser(os.fsdecode(value))) if value else None
    tracked_paths = []
    if tracked:
        listed = run('ls-files', '-z')
        if listed.returncode != 0:
            detail = os.fsdecode(listed.stderr or b'').strip()[:300]
            raise RuntimeError(f'git ls-files failed for {root}: {detail}')
        tracked_paths = sorted(path for path in listed.stdout.split(b'\0') if path)
    return top_level, info_exclude, excludes_file, fold, tracked_paths


def _default_excludes_file():
    """Git's ``core.excludesFile`` default: ``$XDG_CONFIG_HOME/git/ignore``."""
    config_home = os.environ.get('XDG_CONFIG_HOME')
    if not config_home:
        home = os.environ.get('HOME')
        if not home:
            return None
        config_home = os.path.join(home, '.config')
    return os.path.join(config_home, 'git', 'ignore')


def _git_bool(value: bytes) -> bool:
    return bool(_rust_bridge.call('cov_git_bool', {'value_b64': _b64(value)}))


def root_policy(root, *, tracked=True):
    """Collect the coverage inputs of *root* for one build (or the write hook)."""
    view = _git_view(root, tracked=tracked)
    if view is None:
        fold, tracked_paths = False, []
        sources = (os.path.join(root, '.git', 'info', 'exclude'),)
    else:
        top_level, info_exclude, excludes_file, fold, tracked_paths = view
        sources = (info_exclude, excludes_file) if top_level else (excludes_file,)
    gitignore = [load_rules(os.path.join(root, '.gitignore'), 0, fold, nofollow=True)]
    gitignore += [load_rules(source, 0, fold) for source in sources]
    dot_ignore = load_rules(os.path.join(root, '.ignore'), 0, False)
    return IgnorePolicy(
        root, fold, tuple(rules for rules in gitignore if rules is not None),
        () if dot_ignore is None else (dot_ignore,), tracked_paths)
