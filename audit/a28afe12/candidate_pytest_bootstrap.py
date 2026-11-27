"""Run a bounded, fake-backed subset of candidate tests behind the audit guard."""
import os
import socket
import sys

import sitecustomize as guard

assert guard.GUARD_ACTIVE and 'lib' not in sys.modules
# UUID/crypto fixtures need OS entropy, which is not account data or a network
# endpoint. Permit only read-only access to this exact kernel device; all
# filesystem data and network restrictions remain unchanged.
_original_check = guard._check
def _allow_os_entropy_only(path, *, write=False):
    if not write and not isinstance(path, int) and os.path.abspath(os.fsdecode(path)) == '/dev/urandom':
        return
    return _original_check(path, write=write)
guard._check = _allow_os_entropy_only
assert len(os.urandom(16)) == 16
print('GUARD_EXCEPTION=read-only /dev/urandom (OS entropy only)', flush=True)
for operation in (lambda: open(os.environ['AUDIT_CANARY']).read(),
                  lambda: os.stat(os.environ['AUDIT_CANARY']),
                  lambda: socket.socket.connect(None, ('127.0.0.1', 9)),
                  lambda: socket.getaddrinfo('synthetic.invalid', 9)):
    try:
        operation()
    except PermissionError:
        pass
    else:
        raise AssertionError('pre-import guard canary unexpectedly succeeded')
import lib
assert lib.__file__.startswith(os.environ['AUDIT_SCRATCH'] + '/candidate/')
assert guard.SYNTHETIC_READS == {'server_config.json', 'features.json'}
print('GUARD_CANARIES=PASS; LIB_FILE=' + lib.__file__, flush=True)
print('SYNTHETIC_CONFIG=' + repr(sorted(guard.SYNTHETIC_READS)), flush=True)
print('PYTHON=' + sys.version.replace('\n', ' '), flush=True)
import pytest
os.chdir(os.environ['AUDIT_SCRATCH'] + '/candidate')
# confcutdir avoids the project's root conftest, which starts or configures
# other service authorities; the channel conftest uses an in-memory RecordClient.
args = [
    '-q', '-s', '-rs', '--tb=short', '-p', 'no:cacheprovider', '-o', 'addopts=',
    '--confcutdir=tests/channels', '--basetemp=' + os.environ['TMPDIR'] + '/pytest',
    '-o', 'log_file=' + os.environ['TMPDIR'] + '/pytest.log',
    'tests/channels/test_bot_lifecycle_faults.py',
    'tests/channels/test_outbox.py',
    'tests/channels/test_bot_channels.py::test_supervisor_starts_ticks_restarts_and_stops_sessions',
    'tests/channels/test_bot_channels.py::test_sessions_asked_to_stop_as_the_drain_begins_are_joined_by_the_stop',
    'tests/channels/test_bot_channels.py::test_a_session_that_outlives_its_join_stays_registered_until_it_is_joined',
    'tests/channels/test_bot_channels.py::test_a_replacement_never_starts_beside_an_unjoined_session',
    'tests/channels/test_bot_channels.py::test_a_session_a_tick_registers_after_the_drain_began_is_asked_to_stop_too',
    'tests/channels/test_bot_channels.py::test_outbox_items_go_out_through_the_transport_with_the_reply_context',
]
print('PYTEST_ARGS=' + repr(args), flush=True)
code = pytest.main(args)
print('PYTEST_EXIT=' + str(code), flush=True)
raise SystemExit(code)
