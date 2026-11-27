"""Preflight synthetic-only assessment, then run pytest in this process.

The shell launcher has already used env -i and installed sitecustomize before
this file executes. No lib/server import may precede the isolation self-test.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import runpy
import stat
import sys
import tempfile

import sitecustomize


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


require('lib' not in sys.modules and 'server' not in sys.modules,
        'application imported before assessment guard preflight')
proof = sitecustomize.assert_active()
sitecustomize.self_test()
# A descriptor above the current soft limit may still be open. Refuse socket
# stdio and close every other inherited fd via the kernel's actual fd table.
for fd in range(3):
    try:
        require(not stat.S_ISSOCK(os.fstat(fd).st_mode), 'socket standard stream is forbidden')
    except OSError:
        pass
for entry in os.listdir('/proc/self/fd'):
    if entry.isdecimal() and int(entry) >= 3:
        try:
            os.close(int(entry))
        except OSError:
            pass  # the directory enumeration fd already closed
for entry in os.listdir('/proc/self/fd'):
    if entry.isdecimal() and int(entry) >= 3:
        try:
            os.fstat(int(entry))
        except OSError:
            continue
        raise RuntimeError('inherited file descriptor remained open')
# Reopen the guard event descriptor after closing inherited descriptors.
sitecustomize._FD = os.open(sitecustomize._EVENTS, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
proof['inherited_fd_policy'] = 'stdio checked for sockets; all descriptors above 2 closed'
import netfilter
proof['seccomp'] = netfilter.install()
root = Path(os.environ['OWNER_EVAL_ROOT']).resolve()
repo = Path(os.environ['OWNER_EVAL_REPO']).resolve()
require(Path.cwd().resolve() == repo, 'launcher must run from the assessment checkout')
require(Path(os.environ['HOME']).resolve().is_relative_to(root), 'HOME is not synthetic')
require(Path(os.environ['TMPDIR']).resolve().is_relative_to(root), 'TMPDIR is not synthetic')

# The repository-wide pytest conftest normally pins temporary directories to a
# host-wide scratch mount. For this isolated evaluation, keep its paths inside
# our private scratch instead; the product code and storage policy are unchanged.
from serverctl_pkg import local_placement
local_placement.pin_temporary_directory = lambda environ=None: None
tempfile.tempdir = os.environ['TMPDIR']

import lib
lib_file = Path(lib.__file__).resolve()
require(lib_file.is_relative_to(repo), f'lib imported outside assessment checkout: {lib_file}')
require(Path(lib._SERVER_CONFIG_PATH).resolve().is_relative_to(root), 'server config not synthetic')
require(Path(lib._FEATURES_CONFIG_PATH).resolve().is_relative_to(root), 'feature config not synthetic')
require(lib._SAVED_CONFIG.get('__owner_eval_canary__') == 'synthetic-server', 'server canary missing')
require(lib._SAVED_FEATURES.get('__owner_eval_canary__') == 'synthetic-features', 'feature canary missing')
proof.update({'lib_file': str(lib_file), 'sys_path': sys.path,
              'server_config': str(Path(lib._SERVER_CONFIG_PATH).resolve()),
              'features_config': str(Path(lib._FEATURES_CONFIG_PATH).resolve()),
              'synthetic_config_canaries': True, 'outside_open_stat_and_network_canaries_denied': True,
              'pytest_temp_pin_override': True})
print('ISOLATION_PREFLIGHT=' + json.dumps(proof, sort_keys=True), flush=True)
if sys.argv[1:] == ['--probe']:
    raise SystemExit(0)
require(bool(sys.argv[1:]), 'provide pytest arguments or --probe')
sys.argv = ['pytest', *sys.argv[1:]]
runpy.run_module('pytest', run_name='__main__')
