"""Fresh-process, in-memory bridge and watchdog probe; no IPC or networking."""
import os
import socket
import sys
import sitecustomize as guard

assert guard.GUARD_ACTIVE and 'lib' not in sys.modules
for op in (lambda: open(os.environ['AUDIT_CANARY']).read(),
           lambda: os.stat(os.environ['AUDIT_CANARY']),
           lambda: socket.socket.connect(None, ('127.0.0.1', 9)),
           lambda: socket.getaddrinfo('synthetic.invalid', 9)):
    try:
        op()
    except PermissionError:
        pass
    else:
        raise AssertionError('pre-import guard canary unexpectedly succeeded')
import lib
assert lib.__file__.startswith(os.environ['AUDIT_SCRATCH'] + '/candidate/')
assert guard.SYNTHETIC_READS == {'server_config.json', 'features.json'}
from lib.channels import outbox
from lib.channels.model import ChannelError
from lib.router.watchdog.snapshot import channel_health

owner, channel = 9401, 'wechat'
mode = os.environ['AUDIT_VARIANT']
if mode == 'unknown-host':
    wake = lambda: None
    outbox.register_executor(owner, wake, channel=channel)
    assert outbox.bridge_state(owner, channel) == 'running'
    print('HOST process=%s synthetic_registered_bridge=running' % os.getpid())
elif mode == 'unknown-reader':
    assert not outbox.local_executor(owner, channel)
    outbox._hosts_channel_executors = lambda: False
    outbox._resident_channels = lambda _owner: None  # synthetic authority unavailable, no IPC
    state = outbox.bridge_state(owner, channel)
    assert state == 'unknown'
    account = {'enabled': True, 'status': {'state': 'connected'}}  # stale synthetic durable status
    health = channel_health(channel, account, state)
    assert health['bridge'] == 'unknown' and health['can_send'] is False
    assert health['send_refusal']['code'] == 'channel_bridge_unverified'
    try:
        outbox.require_bridge(owner, channel)
    except ChannelError as exc:
        assert exc.code == 'channel_bridge_unverified'
        assert 'send again' not in str(exc).lower()
    else:
        raise AssertionError('unknown bridge was allowed to send')
    print('READER process=%s local_registry=empty synthetic_resident=unavailable '
          'bridge=unknown watchdog_can_send=False refusal=channel_bridge_unverified' % os.getpid())
else:
    raise AssertionError('unexpected synthetic mode')
print('GUARD canary=PASS config=synthetic lib=' + lib.__file__)
