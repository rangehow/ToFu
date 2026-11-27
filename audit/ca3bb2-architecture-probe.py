#!/usr/bin/env python3
"""Offline, synthetic comparison of fixed Git objects' architecture ratchets.

Run with a cleared environment; this program creates new scratch repositories
from tracked Git objects and never checks out or modifies product source in the
calling worktree.  It requires /usr/bin/python3, git and tar.  Python guards are
not an OS sandbox; see the accompanying audit report.
"""
from __future__ import annotations

import os
from pathlib import Path
import subprocess
import sys
import tempfile

CANDIDATE = 'ca3bb2cc0ad516002d6cb08d1cafd8ab35b45368'
PARENT = '9f88ca2167fcd5dec94e27e1cb4f320a449102f9'
MAIN = '164f69acdda5d5c0c62ae0094561ebc7410bed89'
REPO = Path(__file__).resolve().parents[1]
PYTHON = '/usr/bin/python3'

GUARD = r'''
import os, socket, sys, threading
_allowed = tuple(os.path.abspath(x) for x in os.environ['AUDIT_ALLOWED'].split(os.pathsep))
_write = tuple(os.path.abspath(x) for x in os.environ['AUDIT_WRITABLE'].split(os.pathsep))
_local = threading.local()
def _inside(path, roots):
    return any(path == root or path.startswith(root + os.sep) for root in roots)
def _check(path, writing=False):
    if isinstance(path, int) or path is None or getattr(_local, 'busy', False):
        return
    _local.busy = True
    try:
        path = os.path.realpath(os.path.abspath(os.fsdecode(path)))
        roots = _write if writing else _allowed
        if not _inside(path, roots) and not (not writing and path == '/dev/null'):
            raise PermissionError('synthetic architecture guard: path denied')
    finally:
        _local.busy = False
def _audit(event, args):
    if event == 'open':
        path, mode, flags = args
        writing = ((isinstance(mode, str) and any(c in mode for c in 'wax+')) or
                   (isinstance(flags, int) and flags & (os.O_WRONLY | os.O_RDWR | os.O_CREAT | os.O_TRUNC)))
        _check(path, bool(writing))
    elif event in ('os.listdir', 'os.scandir'):
        _check(args[0])
    elif event.startswith('socket.'):
        raise PermissionError('synthetic architecture guard: sockets denied')
    elif event == 'subprocess.Popen':
        executable, argv, cwd, env = args
        if os.path.basename(os.fsdecode(executable)) != 'git' or 'ls-files' not in argv:
            raise PermissionError('synthetic architecture guard: subprocess denied')
        if cwd is not None:
            _check(cwd)
    elif event == 'os.system':
        raise PermissionError('synthetic architecture guard: shell denied')
sys.addaudithook(_audit)
for _name in ('stat', 'lstat', 'access'):
    _original = getattr(os, _name)
    def _wrap(path, *args, __original=_original, **kwargs):
        _check(path)
        return __original(path, *args, **kwargs)
    setattr(os, _name, _wrap)
sys._synthetic_architecture_guard = True
'''

BOOTSTRAP = "import sitecustomize,runpy,sys; assert sys._synthetic_architecture_guard; sys.argv=sys.argv[1:]; runpy.run_path(sys.argv[0],run_name='__main__')"
TARGET = r'''
import os, socket, sys
from pathlib import Path
assert sys._synthetic_architecture_guard
canary = os.environ['AUDIT_CANARY']
for name, f in [('open', lambda: open(canary)), ('stat', lambda: os.stat(canary)),
                ('socket', lambda: socket.socket())]:
    try: f()
    except PermissionError: print('guard-' + name + '=denied')
    else: raise AssertionError('guard did not deny ' + name)
from scripts import check_architecture as a
root = Path(os.environ['AUDIT_CASE'])
old = Path(os.environ['AUDIT_PARENT'])
rel = Path('lib/storage_authority_sql/operations_pkg/_archives.py')
for label, base in [('parent', old), ('candidate', root)]:
    errors = a.import_direction_violations([base / rel], lib_root=base / 'lib',
        routes_root=base / 'routes', sidecar_root=base / 'lib/storage_authority_sql')
    print(label + '-target=' + repr(errors))
    if label == 'parent':
        assert len(errors) == 1 and 'lib.agent_core' in errors[0]
    else:
        assert errors == []
owner = 'lib.conversation_sync.model_context_limits'
print('owner-in-shared-allowlist=' + repr(owner in a._SIDECAR_SHARED_MODULES))
print('owner-path-in-closure-check=' + repr((root / 'lib/conversation_sync/model_context_limits.py').resolve() in a._SIDECAR_SHARED_PATHS))
'''


def run(args, *, env, cwd=None, stdin=None, stdout=None):
    return subprocess.run(args, env=env, cwd=cwd, stdin=stdin, stdout=stdout, check=True)


def main():
    temp = Path(tempfile.mkdtemp(prefix='ca3bb2-architecture-')).resolve()
    home = temp / 'home'
    guard = temp / 'guard'
    parent = temp / 'parent'
    for path in (home, guard, parent):
        path.mkdir()
    (guard / 'sitecustomize.py').write_text(GUARD, encoding='utf-8')
    canary = temp / 'external-synthetic-canary'
    canary.write_text('synthetic, not private\n', encoding='utf-8')
    env = {
        'PATH': '/usr/bin:/bin', 'HOME': str(home), 'TMPDIR': str(temp),
        'LC_ALL': 'C.UTF-8', 'GIT_CONFIG_NOSYSTEM': '1',
        'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_ATTR_NOSYSTEM': '1',
        'GIT_TERMINAL_PROMPT': '0', 'GIT_NO_LAZY_FETCH': '1',
        'PYTHONDONTWRITEBYTECODE': '1',
    }
    for rev in (CANDIDATE, PARENT, MAIN):
        result = subprocess.run(['git', '-C', str(REPO), 'cat-file', '-t', rev],
                                env=env, text=True, capture_output=True, check=True)
        assert result.stdout.strip() == 'commit', rev
    p = parent / 'lib/storage_authority_sql/operations_pkg/_archives.py'
    p.parent.mkdir(parents=True)
    with p.open('wb') as f:
        run(['git', '-C', str(REPO), 'show', PARENT + ':lib/storage_authority_sql/operations_pkg/_archives.py'], env=env, stdout=f)
    for label, rev in (('candidate', CANDIDATE), ('main', MAIN)):
        case = temp / label
        case.mkdir()
        archive = subprocess.Popen(['git', '-C', str(REPO), 'archive', '--format=tar', rev],
                                   env=env, stdout=subprocess.PIPE)
        extract = subprocess.run(['tar', '-xf', '-', '-C', str(case)], env=env, stdin=archive.stdout)
        archive.stdout.close()
        assert extract.returncode == 0 and archive.wait() == 0, 'archive/extract failed'
        run(['git', 'init', '-q', str(case)], env=env)
        run(['git', '-C', str(case), '-c', 'core.hooksPath=/dev/null', 'add', '--all'], env=env)
        childenv = dict(env, PYTHONPATH=os.pathsep.join((str(guard), str(case))),
                        AUDIT_ALLOWED=os.pathsep.join((str(temp), '/usr/lib')),
                        AUDIT_WRITABLE=str(temp), AUDIT_CASE=str(case),
                        AUDIT_PARENT=str(parent), AUDIT_CANARY=str(canary))
        # Canary lives outside allowed case/guard/home/parent paths, despite
        # being under the launcher scratch tree.
        childenv['AUDIT_ALLOWED'] = os.pathsep.join((str(case), str(guard), str(home), str(parent), '/usr/lib'))
        print('\n###', label, rev, flush=True)
        if label == 'candidate':
            result = subprocess.run([PYTHON, '-S', '-B', '-c', 'import sitecustomize; ' + TARGET],
                                    env=childenv, cwd=case)
            print('target-and-guard-exit=' + str(result.returncode), flush=True)
        for script in ('scripts/check_architecture.py', 'scripts/check_function_sizes.py'):
            result = subprocess.run([PYTHON, '-S', '-B', '-c', BOOTSTRAP, str(case / script)],
                                    env=childenv, cwd=case)
            print(label + ':' + script + ':exit=' + str(result.returncode), flush=True)
    print('\nScratch preserved for inspection inside TMPDIR; no OS namespace or seccomp was used.')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
