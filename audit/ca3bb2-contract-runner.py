#!/usr/bin/env python3
"""Create a synthetic Git export and run the guarded continuation probe.

Linux x86-64 with Landlock and seccomp is required. The guarded child fails
closed when the OS controls are unavailable. The Git/tar launcher itself is
not an OS sandbox. Run with env -i and python3 -S as in the audit report.
"""
from __future__ import annotations

import os
from pathlib import Path
import shutil
import subprocess
import tempfile

REPO = Path(__file__).resolve().parents[1]
CANDIDATE = 'ca3bb2cc0ad516002d6cb08d1cafd8ab35b45368'


def main():
    base = Path(tempfile.mkdtemp(prefix='ca3bb2-contract-')).resolve()
    scratch = base / 'scratch'
    source = scratch / 'source'
    guard = scratch / 'guard'
    for path in (source, guard, scratch / 'data/config', scratch / 'home',
                 scratch / 'tmp', scratch / 'project'):
        path.mkdir(parents=True, exist_ok=True)
    canary = base / 'synthetic-external-canary'
    canary.write_text('synthetic test data only\n', encoding='utf-8')
    os.symlink(canary, scratch / 'canary-link')
    (scratch / 'data/config/server_config.json').write_text('{"presets":{"opus":"synthetic-model"}}\n', encoding='utf-8')
    (scratch / 'data/config/features.json').write_text('{}\n', encoding='utf-8')
    shutil.copyfile(REPO / 'audit/ca3bb2-contract-guard.py', guard / 'sitecustomize.py')
    shutil.copyfile(REPO / 'audit/ca3bb2-contract-probe.py', scratch / 'probe.py')
    env = {'PATH': '/usr/bin:/bin', 'HOME': str(scratch / 'home'),
           'TMPDIR': str(scratch / 'tmp'), 'XDG_CONFIG_HOME': str(scratch / 'xdg-config'),
           'XDG_CACHE_HOME': str(scratch / 'xdg-cache'), 'XDG_DATA_HOME': str(scratch / 'xdg-data'),
           'UV_CACHE_DIR': str(scratch / 'uv-cache'), 'TOFU_DATA_DIR': str(scratch / 'data'),
           'TOFU_PROJECT_PATH': str(scratch / 'project'), 'LC_ALL': 'C.UTF-8',
           'GIT_CONFIG_NOSYSTEM': '1', 'GIT_CONFIG_GLOBAL': '/dev/null',
           'GIT_ATTR_NOSYSTEM': '1', 'GIT_TERMINAL_PROMPT': '0',
           'GIT_NO_LAZY_FETCH': '1', 'PYTHONDONTWRITEBYTECODE': '1'}
    archive = subprocess.Popen(['git', '-C', str(REPO), 'archive', '--format=tar', CANDIDATE, 'lib', 'runtime_path_policy.py'],
                               env=env, stdout=subprocess.PIPE, close_fds=True)
    extract = subprocess.run(['tar', '-xf', '-', '-C', str(source)],
                             env=env, stdin=archive.stdout, close_fds=True)
    archive.stdout.close()
    assert extract.returncode == 0 and archive.wait() == 0, 'archive/extract failed'
    env.update(PROBE_SCRATCH=str(scratch), PROBE_SOURCE=str(source), PROBE_CANARY=str(canary),
               PYTHONPATH=str(guard) + ':' + str(source))
    bootstrap = "import sitecustomize,runpy; runpy.run_path('probe.py',run_name='__main__')"
    result = subprocess.run(['/usr/bin/python3', '-S', '-B', '-c', bootstrap],
                            env=env, cwd=scratch, close_fds=True)
    print('guarded-contract-process-exit=' + str(result.returncode), flush=True)
    return result.returncode


if __name__ == '__main__':
    raise SystemExit(main())
