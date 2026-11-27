#!/usr/bin/env python3
"""Run the original static driver/core test functions on fixed Git exports.

A tiny pytest marker/fail stub permits these four argument-free static tests
without importing a real product package or pytest. This is not a pytest run.
The underlying tests, manifest and Git-tracked inputs are unmodified. Run with
-S, an empty environment, and a task-owned TMPDIR as described in the report.
"""
from __future__ import annotations

import importlib.util
import os
from pathlib import Path
import subprocess
import tempfile

here = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location('synthetic_arch_probe', here / 'ca3bb2-architecture-probe.py')
arch = importlib.util.module_from_spec(spec)
spec.loader.exec_module(arch)

TARGET = r'''
import importlib.util, runpy, sys, types
from pathlib import Path
assert sys._synthetic_architecture_guard
root = Path.cwd()
class Marks:
    def __getattr__(self, name):
        def decorator(*args, **kwargs):
            if len(args) == 1 and callable(args[0]) and not kwargs:
                return args[0]
            return lambda fn: fn
        return decorator
pytest = types.ModuleType('pytest')
pytest.mark = Marks()
pytest.fixture = Marks().fixture
def fail(message): raise AssertionError(message)
pytest.fail = fail
sys.modules['pytest'] = pytest
# Load only the dependency-free manifest, not lib/__init__.py.
lib = types.ModuleType('lib'); lib.__path__ = [str(root / 'lib')]
loop = types.ModuleType('lib.agent_loop'); loop.__path__ = [str(root / 'lib/agent_loop')]
sys.modules['lib'] = lib; sys.modules['lib.agent_loop'] = loop
p = root / 'lib/agent_loop/agent_core_manifest.py'
spec = importlib.util.spec_from_file_location('lib.agent_loop.agent_core_manifest', p)
manifest = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = manifest
spec.loader.exec_module(manifest)
sql = runpy.run_path(str(root / 'tests/storage_authority_sql/test_storage_process_boundary.py'))
core = runpy.run_path(str(root / 'tests/agent_core/test_agent_core_boundary.py'))
failed = 0
for scope, ns, name in [
    ('sql', sql, 'test_client_and_business_routes_cannot_import_database_drivers'),
    ('sql', sql, 'test_only_offline_tools_import_drivers_outside_sidecar'),
    ('core', core, 'test_core_modules_resolve_to_files'),
    ('core', core, 'test_core_does_not_import_concrete_plugins'),
    ('core', core, 'test_core_does_not_import_host_persistence'),
]:
    try:
        ns[name]()
        print(scope + ':' + name + ':PASS')
    except AssertionError as exc:
        failed += 1
        print(scope + ':' + name + ':FAIL ' + str(exc))
print('static-test-functions-failed=' + str(failed))
raise SystemExit(bool(failed))
'''


def main():
    temp = Path(tempfile.mkdtemp(prefix='ca3bb2-static-gates-')).resolve()
    home, guard = temp / 'home', temp / 'guard'
    home.mkdir(); guard.mkdir()
    (guard / 'sitecustomize.py').write_text(arch.GUARD, encoding='utf-8')
    env = {'PATH': '/usr/bin:/bin', 'HOME': str(home), 'TMPDIR': str(temp),
           'LC_ALL': 'C.UTF-8', 'GIT_CONFIG_NOSYSTEM': '1',
           'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_ATTR_NOSYSTEM': '1',
           'GIT_TERMINAL_PROMPT': '0', 'GIT_NO_LAZY_FETCH': '1',
           'PYTHONDONTWRITEBYTECODE': '1'}
    paths = ['lib', 'routes', 'scripts', 'server.py',
             'tests/storage_authority_sql/test_storage_process_boundary.py',
             'tests/agent_core/test_agent_core_boundary.py']
    for label, rev in [('candidate', arch.CANDIDATE), ('main', arch.MAIN)]:
        case = temp / label
        case.mkdir()
        producer = subprocess.Popen(['git', '-C', str(arch.REPO), 'archive', '--format=tar', rev, *paths],
                                    env=env, stdout=subprocess.PIPE)
        extract = subprocess.run(['tar', '-xf', '-', '-C', str(case)], env=env, stdin=producer.stdout)
        producer.stdout.close()
        assert extract.returncode == 0 and producer.wait() == 0
        arch.run(['git', 'init', '-q', str(case)], env=env)
        arch.run(['git', '-C', str(case), '-c', 'core.hooksPath=/dev/null', 'add', '--all'], env=env)
        childenv = dict(env, PYTHONPATH=os.pathsep.join((str(guard), str(case))),
                        AUDIT_ALLOWED=os.pathsep.join((str(case), str(guard), str(home), '/usr/lib')),
                        AUDIT_WRITABLE=str(temp))
        print('\n### ' + label + ' ' + rev, flush=True)
        result = subprocess.run([arch.PYTHON, '-S', '-B', '-c', 'import sitecustomize; ' + TARGET],
                                env=childenv, cwd=case)
        print(label + ':test-function-process-exit=' + str(result.returncode), flush=True)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
