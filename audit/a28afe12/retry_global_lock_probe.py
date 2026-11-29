"""Candidate-only synthetic probe: a blocked terminal-status retry holds the supervisor lock.

Run only through an env -i, pre-import filesystem/socket guard with a candidate
archive on PYTHONPATH; see the independent audit report. No real storage,
credential, channel transport, proxy, network, or user input is used.
"""
from __future__ import annotations

import copy
import os
import socket
import sys
import threading

# This must run after the launcher installed the guard and before any lib import.
guard = sys.modules.get('sitecustomize')
if guard is None or not getattr(guard, 'GUARD_ACTIVE', False):
    raise RuntimeError('refuse to import the application without the pre-import audit guard')
canary = os.environ['AUDIT_CANARY']
for operation in (lambda: open(canary).read(), lambda: os.stat(canary),
                  lambda: socket.socket.connect(None, ('127.0.0.1', 9)),
                  lambda: socket.getaddrinfo('synthetic.invalid', 9)):
    try:
        operation()
    except PermissionError:
        pass
    else:
        raise AssertionError('guard canary unexpectedly allowed access')
print('GUARD PASS: external synthetic canary open/stat and fake loopback/DNS denied')

import lib
assert os.path.realpath(lib.__file__).startswith(os.path.realpath(os.environ['AUDIT_SCRATCH']) + os.sep)
assert guard.SYNTHETIC_READS == {'server_config.json', 'features.json'}, guard.SYNTHETIC_READS
print('GUARD PASS: synthetic configuration read before application imports:', sorted(guard.SYNTHETIC_READS))
print('CANDIDATE LIB:', lib.__file__)

from lib.channels import outbox
from lib.channels.bots import supervisor
from lib.channels.bots.platform import SessionEnded
from lib.channels.bots.session import BotSession


class FakeStore:
    def __init__(self, owner, retry_entered=None, release_retry=None):
        self.owner = owner
        self.value = {'enabled': True, 'appId': 'synthetic',
                      'credential': {'name': 'synthetic'},
                      'apiBaseUrl': 'synthetic', 'status': {'state': 'disabled'}}
        self.attempts = 0
        self.retry_entered = retry_entered
        self.release_retry = release_retry

    def account(self, channel):
        return copy.deepcopy(self.value)

    def set_status(self, channel, state, detail='', **kwargs):
        if state == 'kicked' and self.retry_entered is not None:
            self.attempts += 1
            if self.attempts == 1:
                raise OSError('synthetic first write failure')
            if self.attempts == 2:
                self.retry_entered.set()
                if not self.release_retry.wait(10):
                    raise TimeoutError('synthetic retry gate not released')
        when = kwargs.get('when')
        if when is None or when(self.value):
            self.value['status'] = {'state': state, 'detail': detail}
        return self.account(channel)


class EndedTransport:
    def run(self, sink):
        raise SessionEnded('kicked', 'synthetic terminal state')

    def close(self):
        pass


class WaitingTransport:
    def __init__(self):
        self.done = threading.Event()

    def run(self, sink):
        self.done.wait(10)

    def close(self):
        self.done.set()


def main():
    supervisor._credential_present = lambda account: True
    supervisor.global_router_binding = lambda owner, create: {'synthetic': True}
    retry_entered, release_retry = threading.Event(), threading.Event()
    store_a, store_b = FakeStore(9101, retry_entered, release_retry), FakeStore(9102)
    made = []

    def factory(owner, channel, *, store):
        transport = EndedTransport() if owner == 9101 else WaitingTransport()
        session = BotSession(owner, channel, store=store, transport=transport)
        made.append(session)
        return session

    assert supervisor.reconcile_owner(9101, 'wechat', store=store_a, session_factory=factory) == 'started'
    old = made[0]
    run = next(thread for thread in old._threads if '-run-' in thread.name)
    run.join(5)
    assert not run.is_alive() and store_a.attempts == 1
    assert not outbox.local_executor(9101, 'wechat')
    assert old._unstored_terminal == ('kicked', 'synthetic terminal state')

    attempts = {'retry': threading.Event(), 'other': threading.Event(), 'stop': threading.Event()}
    completed = {name: threading.Event() for name in attempts}
    result, errors = {}, []

    def invoke(name, fn):
        attempts[name].set()
        try:
            result[name] = fn()
        except BaseException as error:
            errors.append((name, type(error).__name__, str(error)))
        finally:
            completed[name].set()

    retry = threading.Thread(target=invoke, args=('retry', lambda: supervisor.reconcile_owner(
        9101, 'wechat', store=store_a, session_factory=factory, stop_timeout=0)))
    other = threading.Thread(target=invoke, args=('other', lambda: supervisor.reconcile_owner(
        9102, 'wechat', store=store_b, session_factory=factory, stop_timeout=0)))
    stop = threading.Thread(target=invoke, args=('stop', lambda: supervisor.stop_bot_sessions(timeout=0)))
    try:
        retry.start()
        assert retry_entered.wait(5), 'the actual retry did not enter the fake store'
        acquired = supervisor._LOCK.acquire(blocking=False)
        if acquired:
            supervisor._LOCK.release()
        assert not acquired, 'the supervisor lock was not held during the blocked retry'
        other.start()
        stop.start()
        assert attempts['other'].wait(5) and attempts['stop'].wait(5)
        other_blocked = not completed['other'].wait(.25)
        stop_blocked = not completed['stop'].wait(.25)
        assert other_blocked and stop_blocked
        print('OBSERVED first terminal write failed; second write entered fake store')
        print('OBSERVED supervisor global lock held during blocked retry')
        print('OBSERVED different-owner reconcile and stop_bot_sessions did not finish before release')
    finally:
        release_retry.set()
        for thread in (retry, other, stop):
            if thread.ident is not None:
                thread.join(5)
        supervisor.stop_bot_sessions(timeout=5)
    assert all(not thread.is_alive() for thread in (retry, other, stop))
    assert not errors, errors
    assert store_a.value['status']['state'] == 'kicked'
    print('OBSERVED releasing fake store allowed retry and control threads to finish')
    print('RESULT PASS: synthetic cross-owner global-lock stall reproduced; '
          'this does not prove a production deadlock')


if __name__ == '__main__':
    main()
