"""Independent synthetic watchdog/bridge probes. No network, credentials or real messages."""
import os
import sys
import sitecustomize as guard
import socket
import _socket
import io


def must_deny(label, function):
    try:
        function()
    except PermissionError:
        print('GUARD_DENY', label, flush=True)
    else:
        raise AssertionError('guard permitted ' + label)


def check_guard():
    assert guard.READY and 'lib' not in sys.modules
    path = os.environ['AUDIT_CANARY']
    link = os.path.join(guard.SCRATCH, 'external-canary-link')
    for name, fn in [('open', lambda: open(path).read()),
                     ('io.open', lambda: io.open(path).read()),
                     ('os.open', lambda: os.open(path, os.O_RDONLY)),
                     ('stat', lambda: os.stat(path)), ('lstat', lambda: os.lstat(path)),
                     ('access', lambda: os.access(path, os.R_OK)),
                     ('listdir', lambda: os.listdir(os.path.dirname(path))),
                     ('symlink-open', lambda: open(link).read()),
                     ('symlink-readlink', lambda: os.readlink(link))]:
        must_deny('external-' + name, fn)
    for family, address in [(socket.AF_INET, ('127.0.0.1', 9)),
                            (socket.AF_INET, ('192.0.2.1', 9)),
                            (socket.AF_INET6, ('::1', 9))]:
        for op in ('connect', 'connect_ex', 'bind', 'sendto'):
            sock = socket.socket(family, socket.SOCK_DGRAM if op == 'sendto' else socket.SOCK_STREAM)
            try:
                fn = (lambda: sock.sendto(b'synthetic', address)) if op == 'sendto' else lambda: getattr(sock, op)(address)
                must_deny(f'{family.name}-{op}-{address[0]}', fn)
            finally:
                sock.close()
    for name, fn in [('getaddrinfo-localhost', lambda: socket.getaddrinfo('localhost', 9)),
                     ('_socket-getaddrinfo', lambda: _socket.getaddrinfo('localhost', 9)),
                     ('gethostbyname', lambda: socket.gethostbyname('proxy.invalid')),
                     ('gethostbyaddr', lambda: socket.gethostbyaddr('127.0.0.1')),
                     ('getnameinfo', lambda: socket.getnameinfo(('127.0.0.1', 9), 0))]:
        must_deny('dns-' + name, fn)
    a, b = socket.socketpair()
    try:
        a.send(b'x')
        assert b.recv(1) == b'x'
    finally:
        a.close(); b.close()
    expected_denials = len(guard.DENIED)
    import lib
    print('GUARD_LIB_IMPORT_EXTRA_DENIALS', [(kind, os.path.basename(value))
          for kind, value in guard.DENIED[expected_denials:]], flush=True)
    print('PYTHON', sys.version.replace('\n', ' '), flush=True)
    print('LIB_FILE', lib.__file__, flush=True)
    assert os.path.realpath(lib.__file__).startswith(os.path.join(guard.SCRATCH, 'candidate') + os.sep)
    assert lib.LLM_MODEL == 'SYNTHETIC_AUDIT_MODEL' and lib.DEBUG_MODE is True
    assert {'server_config.json', 'features.json'}.issubset(guard.CONFIG_OPENS), guard.CONFIG_OPENS
    print('SYNTHETIC_CONFIG_OPENS', sorted(set(guard.CONFIG_OPENS)), flush=True)
    print('GUARD_CANARIES_PASS; OS_SANDBOX=NO; socketpair=allowed', flush=True)


if __name__ == '__main__':
    check_guard()
    # Preserve denied-operation metadata, never open an outside path to diagnose it.
    import atexit
    baseline_denials = len(guard.DENIED)
    baseline_network = len(guard.NETWORK_DENIAL_FRAMES)

    def guard_summary():
        denied = guard.DENIED[baseline_denials:]
        counts = {kind: sum(1 for name, _ in denied if name == kind)
                  for kind in sorted({name for name, _ in denied})}
        names = sorted({os.path.basename(value) for kind, value in denied if kind == 'outside read'})
        print('GUARD_POST_CANARY_DENIAL_COUNTS', counts, flush=True)
        print('GUARD_POST_CANARY_OUTSIDE_BASENAMES', names, flush=True)
        print('GUARD_POST_CANARY_NETWORK_STACKS', guard.NETWORK_DENIAL_FRAMES[baseline_network:], flush=True)

    atexit.register(guard_summary)

# Test implementation begins only after the guard preflight above.
import copy
import threading
import unittest
from contextlib import ExitStack
from types import SimpleNamespace
from unittest.mock import patch

from lib.channels import outbox
from lib.channels.bots import ids, supervisor
from lib.channels.bots.platform import SessionEnded
from lib.channels.bots.session import BotSession
from lib.channels.model import ChannelError
from lib.channels.store import ChannelStore
from lib.channels.wechat.transport import WeChatTransport
from lib.router.watchdog import signals
from lib.router.watchdog.snapshot import channel_health
from lib.storage.errors import StorageError

OWNER = 73001  # synthetic owner only
CHANNEL = 'wechat'


def assert_refusal_literal_checks(test_case, message):
    """Check only the original English substrings; do not infer message semantics."""
    lowered = message.lower()
    required = 'earlier attempts'
    test_case.assertIn(required, lowered)
    fields = [f'message_lower_contains_{required.replace(" ", "_")}=1']
    for excluded in ('send again', 'reconnect', 'nothing was sent'):
        test_case.assertNotIn(excluded, lowered)
        fields.append(f'message_lower_excludes_{excluded.replace(" ", "_")}=1')
    return '; '.join(fields)


class RefusalLiteralChecksTests(unittest.TestCase):
    def test_reviewer_counterexample_and_literal_check_boundaries(self):
        # This is synthetic input, not a candidate or real user's prompt.
        counterexample = 'Earlier attempts may exist; please retry now.'
        old_lowered = counterexample.lower()
        self.assertIn('earlier attempts', old_lowered)
        for phrase in ('send again', 'reconnect', 'nothing was sent'):
            self.assertNotIn(phrase, old_lowered)

        expected_fields = ('message_lower_contains_earlier_attempts=1; '
                           'message_lower_excludes_send_again=1; '
                           'message_lower_excludes_reconnect=1; '
                           'message_lower_excludes_nothing_was_sent=1')
        self.assertEqual(assert_refusal_literal_checks(self, counterexample), expected_fields)
        with self.assertRaises(AssertionError):
            assert_refusal_literal_checks(self, 'No required phrase here.')
        for phrase in ('send again', 'reconnect', 'nothing was sent'):
            with self.subTest(excluded=phrase), self.assertRaises(AssertionError):
                assert_refusal_literal_checks(self, 'EARLIER ATTEMPTS; ' + phrase.upper())
        print('TRACE refusal_literal_selfcheck: synthetic_counterexample=' + repr(counterexample) +
              '; old_check_accepts=1; scoped_literal_check_accepts=1; '
              'counterexample_is_not_a_candidate_or_real_prompt=1', flush=True)


class MemoryAuthority:
    """Minimal fake record authority; preserves the production CAS boundary."""
    def __init__(self):
        self.rows = {}
        self.lock = threading.RLock()

    def __call__(self, write=False):
        return self

    def query(self, op, p, **_kw):
        with self.lock:
            if op == 'record.get':
                return copy.deepcopy(self.rows.get((p['namespace'], p['key'])))
            assert op == 'record.list', op
            prefix = p.get('prefix', '')
            keys = sorted(k for ns, k in self.rows if ns == p['namespace'] and k.startswith(prefix)
                          and (not p.get('after_key') or k > p['after_key'])
                          and (not p.get('before_key') or k < p['before_key']))
            if p.get('before_key'):
                keys.reverse()
            return [{'key': k, **copy.deepcopy(self.rows[(p['namespace'], k)])}
                    for k in keys[:p.get('limit', 1000)]]

    def command(self, op, p, command_id, **_kw):
        assert command_id
        key = (p['namespace'], p['key'])
        with self.lock:
            existing = self.rows.get(key)
            old = existing['version'] if existing else 0
            if p.get('expected_version', old) != old:
                raise StorageError('database_conflict', 'synthetic CAS conflict')
            if op == 'record.delete':
                self.rows.pop(key, None)
                return {'deleted': True}
            assert op == 'record.put', op
            self.rows[key] = {'value': copy.deepcopy(p['value']), 'version': old + 1}
            return {'version': old + 1}


class GateTransport:
    def __init__(self):
        self.entered = threading.Event()
        self.release_run = threading.Event()
        self.close_entered = threading.Event()
        self.release_close = threading.Event()
        self.close_count = 0

    def run(self, _sink):
        self.entered.set()
        if not self.release_run.wait(10):
            raise TimeoutError('synthetic run gate')

    def close(self):
        self.close_count += 1
        self.close_entered.set()
        if not self.release_close.wait(10):
            raise TimeoutError('synthetic close gate')

    def release(self):
        self.release_run.set()
        self.release_close.set()


class EndingTransport:
    def __init__(self, state='needs_login'):
        self.entered = threading.Event()
        self.release_run = threading.Event()
        self.state = state

    def run(self, _sink):
        self.entered.set()
        if not self.release_run.wait(10):
            raise TimeoutError('synthetic end gate')
        raise SessionEnded(self.state, 'synthetic terminal')

    def close(self):
        pass

    def release(self):
        self.release_run.set()


class WatchdogProbes(unittest.TestCase):
    def setUp(self):
        supervisor._SESSIONS.clear()
        supervisor._STOPPING.clear()
        supervisor._HOSTING.clear()
        outbox._EXECUTORS.clear()
        self.records = MemoryAuthority()
        self.store = ChannelStore(OWNER, client=self.records)
        self.store.update_account(CHANNEL, lambda a: {
            **a, 'enabled': True, 'appId': 'fake-app',
            'identity': {'uid': 'synthetic-owner'},
            'credential': {'name': 'synthetic-only'},
            'status': {'state': 'disabled', 'detail': '', 'connectedAtMs': None}})
        self.gates = []
        self.controllers = []
        self.stack = ExitStack()
        self.stack.enter_context(patch.object(supervisor, '_credential_present', return_value=True))
        self.stack.enter_context(patch.object(supervisor, 'global_router_binding', return_value={'synthetic': True}))
        self.stack.enter_context(patch.object(outbox, '_hosts_channel_executors', return_value=True))
        self.stack.enter_context(patch.object(outbox, 'kick', return_value=None))

    def tearDown(self):
        for gate in self.gates:
            gate.set() if isinstance(gate, threading.Event) else gate.release()
        for thread in self.controllers:
            thread.join(8)
        supervisor.stop_bot_sessions(8)
        self.stack.close()
        for thread in self.controllers:
            self.assertFalse(thread.is_alive(), 'synthetic controller failed to exit')
        self.assertFalse(supervisor._SESSIONS)

    def gate(self, transport):
        self.gates.append(transport)
        return transport

    def event(self):
        event = threading.Event()
        self.gates.append(event)
        return event

    def spawn(self, name, function):
        def run():
            try:
                function()
            except BaseException as error:
                failures.append(error)
        failures = []
        thread = threading.Thread(name=name, target=run)
        self.controllers.append(thread)
        thread.start()
        thread.failures = failures
        return thread

    def wait(self, event, why):
        self.assertTrue(event.wait(5), why)

    def test_01_drain_during_partial_start_tracks_real_threads(self):
        transport = self.gate(GateTransport())
        start_entered, start_release = threading.Event(), self.event()
        made, results = [], []
        real_start = threading.Thread.start

        def controlled_start(thread):
            if thread.name == f'wechat-outbox-{OWNER}':
                start_entered.set()
                if not start_release.wait(8):
                    raise TimeoutError('synthetic outbox-start gate')
            return real_start(thread)

        def factory(owner, channel, *, store):
            made.append(BotSession(owner, channel, store=store, transport=transport))
            return made[-1]

        with patch.object(threading.Thread, 'start', controlled_start):
            controller = self.spawn('audit-controller', lambda: results.append(
                supervisor.reconcile_owner(OWNER, CHANNEL, store=self.store, session_factory=factory)))
            self.wait(start_entered, 'outbox thread start not reached')
            self.wait(transport.entered, 'actual poller not alive')
            actual_run = next(t for t in made[0]._threads if '-run-' in t.name)
            self.assertTrue(actual_run.is_alive())
            self.assertIs(supervisor._SESSIONS[(OWNER, CHANNEL)], made[0])
            supervisor.begin_stopping_bot_sessions()
            self.wait(transport.close_entered, 'closer not launched')
            self.assertTrue(actual_run.is_alive(), 'must distinguish alive OS thread from stopped session')
            self.assertFalse(made[0].alive())
            self.assertFalse(outbox.local_executor(OWNER, CHANNEL))
            self.assertFalse(made[0].stop(0))
            print('TRACE partial-start: registered=1; poller_thread_alive=1; session_alive=0; '
                  'bridge=withdrawn; stop_before_joins=False', flush=True)
            start_release.set()
            controller.join(5)
            self.assertFalse(controller.is_alive())
            self.assertEqual(controller.failures, [])
            self.assertEqual(results, ['stopping'])
            self.assertFalse(supervisor.stop_bot_sessions(0))
            with self.assertRaises(RuntimeError):
                supervisor.start_bot_sessions()
            transport.release()
            self.assertTrue(supervisor.stop_bot_sessions(5))
            self.assertFalse(actual_run.is_alive())
            self.assertEqual(transport.close_count, 1)
            print('TRACE partial-start: drain_fenced=1; all_threads_joined=1; close_count=1', flush=True)

    def test_02_terminal_failure_retried_before_signal_and_replacement(self):
        transport = self.gate(EndingTransport())
        original_status = self.store.set_status
        failures_left = [2]
        made, wakes = [], []

        def status(channel, state, *args, **kwargs):
            if state == 'needs_login' and failures_left[0]:
                failures_left[0] -= 1
                raise ConnectionError('synthetic persistent store fault')
            return original_status(channel, state, *args, **kwargs)

        def factory(owner, channel, *, store):
            made.append(BotSession(owner, channel, store=store, transport=transport))
            return made[-1]

        def fake_wake(*_args, **_kwargs):
            signal_rows = [v['value'] for (namespace, _), v in self.records.rows.items()
                           if namespace == signals.SIGNALS]
            wakes.append((self.store.account(CHANNEL)['status']['state'], signal_rows))
            return 'started'

        with patch.object(self.store, 'set_status', side_effect=status), \
             patch.object(supervisor, 'ChannelStore', return_value=self.store), \
             patch('lib.storage.get_storage_client', self.records), \
             patch.object(signals, '_available_watchdog', return_value={'conversationId': 'synthetic-watchdog'}), \
             patch.object(signals, 'wake_watchdog', side_effect=fake_wake):
            self.assertEqual(supervisor.reconcile_owner(OWNER, CHANNEL, store=self.store, session_factory=factory), 'started')
            self.wait(transport.entered, 'poller not started')
            transport.release_run.set()
            made[0]._threads[0].join(5)
            self.assertFalse(made[0]._threads[0].is_alive())
            self.assertFalse(outbox.local_executor(OWNER, CHANNEL))
            self.assertEqual(self.store.account(CHANNEL)['status']['state'], 'starting')
            self.assertEqual(supervisor.reconcile_owner(OWNER, CHANNEL, store=self.store, session_factory=factory), 'stopping')
            self.assertEqual(failures_left[0], 0)
            self.assertEqual(len(made), 1)
            self.assertEqual(supervisor.reconcile_owner(OWNER, CHANNEL, store=self.store, session_factory=factory), 'needs_login')
            supervisor.reconcile_bot_sessions(SimpleNamespace(owner_user_id=OWNER))
            self.assertEqual(len(made), 1)
            self.assertEqual(len(wakes), 1)
            self.assertEqual(wakes[0][0], 'needs_login')
            self.assertEqual(len(wakes[0][1]), 1)
            self.assertEqual((wakes[0][1][0]['source'], wakes[0][1][0]['error']['kind']),
                             ('channel', 'channel_needs_login'))
            print('TRACE terminal: initial_write_failed=1; retry_failed=1; retry_committed=needs_login; '
                  'then_watchdog_record=channel_needs_login; then_wake=1; replacement_count=0', flush=True)

    def test_03_other_owner_and_global_stop_block_during_retry_write(self):
        transport = self.gate(EndingTransport())
        retry_entered, retry_release = threading.Event(), self.event()
        original_status = self.store.set_status
        attempts = [0]
        other_store = ChannelStore(OWNER + 1, client=self.records)
        other_done, stop_done = threading.Event(), threading.Event()
        other_started, stop_started = threading.Event(), threading.Event()
        results = {}

        def status(channel, state, *args, **kwargs):
            if state == 'needs_login':
                attempts[0] += 1
                if attempts[0] == 1:
                    raise ConnectionError('synthetic first terminal write fails')
                if attempts[0] == 2:
                    retry_entered.set()
                    if not retry_release.wait(8):
                        raise TimeoutError('synthetic retry gate')
            return original_status(channel, state, *args, **kwargs)

        factory = lambda owner, channel, *, store: BotSession(owner, channel, store=store, transport=transport)
        with patch.object(self.store, 'set_status', side_effect=status):
            self.assertEqual(supervisor.reconcile_owner(OWNER, CHANNEL, store=self.store, session_factory=factory), 'started')
            self.wait(transport.entered, 'poller not started')
            transport.release_run.set()
            old = supervisor._SESSIONS[(OWNER, CHANNEL)]
            old._threads[0].join(5)
            self.assertFalse(old._threads[0].is_alive())
            retry = self.spawn('audit-retry', lambda: results.update(retry=supervisor.reconcile_owner(
                OWNER, CHANNEL, store=self.store, session_factory=factory)))
            self.wait(retry_entered, 'retry did not enter status write')

            def other_call():
                other_started.set()
                results['other'] = supervisor.reconcile_owner(OWNER + 1, CHANNEL, store=other_store)
                other_done.set()

            def stop_call():
                stop_started.set()
                results['stop'] = supervisor.stop_bot_sessions(0)
                stop_done.set()

            other = self.spawn('audit-other-owner', other_call)
            stop = self.spawn('audit-global-stop', stop_call)
            self.wait(other_started, 'other owner controller did not start')
            self.wait(stop_started, 'stop controller did not start')
            self.assertFalse(other_done.wait(.25))
            self.assertFalse(stop_done.wait(.25))
            print('TRACE retry-lock: retry_write_blocked=1; other_owner_done=0; global_stop_done=0 '
                  'after_250ms; no claim of deadlock', flush=True)
            retry_release.set()
            for thread in (retry, other, stop):
                thread.join(5)
                self.assertFalse(thread.is_alive())
                self.assertEqual(thread.failures, [])
            self.assertTrue(other_done.is_set() and stop_done.is_set())
            print('TRACE retry-lock: after_release results=' + repr(results), flush=True)

    def test_04_stop_racing_terminal_report_preserves_terminal_across_lifecycle(self):
        transport = self.gate(EndingTransport())
        status_entered, status_release = threading.Event(), self.event()
        original_status = self.store.set_status
        made = []
        replacement = self.gate(GateTransport())

        def blocked_status(channel, state, *args, **kwargs):
            if state == 'needs_login':
                status_entered.set()
                if not status_release.wait(8):
                    raise TimeoutError('synthetic initial status gate')
            return original_status(channel, state, *args, **kwargs)

        def factory(owner, channel, *, store):
            t = transport if not made else replacement
            made.append(BotSession(owner, channel, store=store, transport=t))
            return made[-1]

        with patch.object(self.store, 'set_status', side_effect=blocked_status):
            self.assertEqual(supervisor.reconcile_owner(OWNER, CHANNEL, store=self.store, session_factory=factory), 'started')
            self.wait(transport.entered, 'poller not entered')
            transport.release_run.set()
            self.wait(status_entered, 'terminal report not entered')
            old = made[0]
            self.assertTrue(old._threads[0].is_alive())
            self.assertTrue(old.end_report_pending())
            self.assertFalse(outbox.local_executor(OWNER, CHANNEL))
            supervisor.begin_stopping_bot_sessions()
            self.assertFalse(supervisor.stop_bot_sessions(0))
            status_release.set()
            self.assertTrue(supervisor.stop_bot_sessions(5))
            old_state = self.store.account(CHANNEL)['status']['state']
            pending = old._unstored_terminal
            supervisor.start_bot_sessions()
            action = supervisor.reconcile_owner(OWNER, CHANNEL, store=self.store, session_factory=factory)
            latest_account = self.store.account(CHANNEL)
            latest_state = latest_account['status']['state']
            with patch.object(signals, '_report', return_value={'synthetic': True}) as report:
                report_result = signals.report_channel_status(OWNER, CHANNEL, latest_account)
                if latest_state == 'needs_login':
                    report.assert_called_once()
                    self.assertEqual(report_result, {'synthetic': True})
                    report_boundary = 'invoked_for_needs_login'
                elif latest_state == 'starting':
                    self.assertIsNone(report_result)
                    report.assert_not_called()
                    report_boundary = 'not_invoked_for_starting'
                else:
                    self.fail('unexpected synthetic state after lifecycle reconcile: ' + str(latest_state))
            print('TRACE stop-terminal-race: no_owner_change=1; status_after_join=' + str(old_state) +
                  '; unstored_terminal=' + repr(pending) + '; next_lifecycle_action=' + action +
                  '; watchdog_report_boundary=' + report_boundary + '; total_instances=' + str(len(made)), flush=True)
            self.assertEqual(old_state, 'needs_login',
                             'terminal observed before drain must survive same-binding shutdown')
            self.assertEqual(action, 'needs_login', 'same binding must not restart a terminal session')

    def test_04a_channel_status_signal_boundary_for_starting_and_needs_login(self):
        """A synthetic healthy/nonterminal state is not a terminal fault signal."""
        starting = self.store.account(CHANNEL)
        starting['status'] = {'state': 'starting', 'detail': 'synthetic'}
        terminal = copy.deepcopy(starting)
        terminal['status'] = {'state': 'needs_login', 'detail': 'synthetic terminal'}
        with patch.object(signals, '_report', return_value={'synthetic': True}) as report:
            self.assertIsNone(signals.report_channel_status(OWNER, CHANNEL, starting))
            report.assert_not_called()
            self.assertEqual(signals.report_channel_status(OWNER, CHANNEL, terminal), {'synthetic': True})
            report.assert_called_once()
            args, _kwargs = report.call_args
            self.assertEqual(args[:2], (OWNER, 'channel'))
            _ident, subject, error = args[2](OWNER, {'conversationId': 'synthetic-watchdog'})
            self.assertEqual(subject['channel'], CHANNEL)
            self.assertEqual(error['kind'], 'channel_needs_login')
        print('TRACE channel_report_boundary: starting=not_invoked; '
              'enabled_needs_login=invoked; fake_report_only=1', flush=True)

    def test_05_unknown_preserved_refusal_literals_and_snapshot(self):
        thread = str(ids.thread_key(CHANNEL, 'uid', 'synthetic-peer'))
        self.store.update_account(CHANNEL, lambda a: {**a, 'commandChat': thread,
            'status': {'state': 'connected', 'detail': '', 'connectedAtMs': 123}})
        report_facts = []

        def fake_report(owner, source, build, **_kw):
            ident, subject, error = build(owner, {'conversationId': 'synthetic-watchdog'})
            stored, _ = self.store.outbox_item(subject['outboxItemId'])
            report_facts.append((source, stored.state, error['kind']))
            return {'synthetic': True}

        class Sender:
            def __init__(self):
                self.sends = 0
                self.history_fails = True
            def send(self, _thread, _text, *, marker, reply_to_external_id):
                self.sends += 1
                if self.sends == 1:
                    return {'ok': False, 'error': {'code': 'unknown', 'message': 'synthetic lost response'}}
                return {'ok': True, 'externalId': 'synthetic-accepted'}
            def history_since(self, _thread, _since):
                if self.history_fails:
                    raise ConnectionError('synthetic history unavailable')
                return []

        sender = Sender()
        with patch.object(signals, '_report', side_effect=fake_report):
            item = outbox.enqueue(OWNER, thread, 'synthetic text', idempotency_key='synthetic-key',
                                  origin={'kind': 'tool'}, store=self.store)
            self.assertEqual(outbox.execute(OWNER, sender, channel=CHANNEL, store=self.store), 0)
            unknown, _ = self.store.outbox_item(item.id)
            self.assertEqual(unknown.state, 'unknown')
            self.assertEqual(unknown.view()['deliveryEvidence'], 'delivery_unconfirmed')
            self.assertEqual(report_facts, [('outbox', 'unknown', 'outbox_unknown')])
            self.assertEqual(outbox.execute(OWNER, sender, channel=CHANNEL, store=self.store), 0)
            self.assertEqual(self.store.outbox_item(item.id)[0].state, 'unknown')
            self.assertEqual(sender.sends, 1)
            before = copy.deepcopy(self.records.rows)
            for state in ('unknown', 'not_hosted'):
                with patch.object(outbox, 'bridge_state', return_value=state):
                    with self.assertRaises(ChannelError) as caught:
                        outbox.enqueue(OWNER, thread, 'synthetic text', idempotency_key='synthetic-key',
                                       origin={'kind': 'tool'}, store=self.store, require_hosted=True)
                    literal_fields = assert_refusal_literal_checks(self, str(caught.exception))
                    health = channel_health(CHANNEL, self.store.account(CHANNEL), state)
                    self.assertFalse(health['can_send'])
                    self.assertEqual(health['bridge'], state)
                    print(f'TRACE refusal_literals: bridge_state={state}; {literal_fields}', flush=True)
            self.assertEqual(self.records.rows, before)
            # Real bridge_state boundary, not a patched returned value: resident unavailable.
            with patch.object(outbox, '_hosts_channel_executors', return_value=False), \
                 patch.object(outbox, '_resident_channels', return_value=None):
                self.assertEqual(outbox.bridge_state(OWNER, CHANNEL), 'unknown')
            sender.history_fails = False
            self.assertEqual(outbox.execute(OWNER, sender, channel=CHANNEL, store=self.store), 1)
            final, _ = self.store.outbox_item(item.id)
            self.assertEqual(final.state, 'sent')
            self.assertEqual(final.view()['deliveryEvidence'], 'acceptance_unverified')
            self.assertEqual(sender.sends, 2)
            print('TRACE unknown: persisted_before_signal=1; history_failure_preserved=1; '
                  'bridge_unknown_and_not_hosted_preserved_same_row=1; '
                  'after_successful_history_auto_retry=sent/acceptance_unverified', flush=True)

    def test_06_real_wechat_poll_no_connected_before_provider_success(self):
        request_entered, request_release = threading.Event(), self.event()
        made = []

        def fake_http(method, url, **_kwargs):
            self.assertEqual(method, 'POST')
            self.assertTrue(url.endswith('/ilink/bot/getupdates'))
            request_entered.set()
            if not request_release.wait(8):
                raise TimeoutError('synthetic HTTP response gate')
            return 403, {'ret': -14}

        def factory(owner, channel, *, store):
            made.append(BotSession(owner, channel, store=store,
                        transport=WeChatTransport(lambda: 'synthetic-token', http=fake_http)))
            return made[-1]

        self.assertEqual(supervisor.reconcile_owner(OWNER, CHANNEL, store=self.store, session_factory=factory), 'started')
        self.wait(request_entered, 'fake request not reached')
        self.assertEqual(self.store.account(CHANNEL)['status']['state'], 'starting')
        self.assertFalse(channel_health(CHANNEL, self.store.account(CHANNEL), 'running')['can_send'])
        request_release.set()
        made[0]._threads[0].join(5)
        self.assertFalse(made[0]._threads[0].is_alive())
        self.assertEqual(self.store.account(CHANNEL)['status']['state'], 'needs_login')
        self.assertEqual(supervisor.reconcile_owner(OWNER, CHANNEL, store=self.store, session_factory=factory), 'needs_login')
        self.assertEqual(len(made), 1)
        print('TRACE fake-HTTP: while_poll_pending=starting/not_sendable; 403=needs_login; connected_never_claimed', flush=True)

    def test_07_partial_thread_start_exception_keeps_ownership_until_join(self):
        first = self.gate(GateTransport())
        second = self.gate(GateTransport())
        made, fail_once = [], [True]
        original_start = threading.Thread.start

        def fault_after_launch(thread):
            original_start(thread)
            if thread.name == f'wechat-outbox-{OWNER}' and fail_once[0]:
                fail_once[0] = False
                self.wait(first.entered, 'poller not running before failed start')
                raise RuntimeError('synthetic thread start acknowledgement loss')

        def factory(owner, channel, *, store):
            made.append(BotSession(owner, channel, store=store, transport=first if not made else second))
            return made[-1]

        with patch.object(threading.Thread, 'start', fault_after_launch):
            result = supervisor.reconcile_owner(OWNER, CHANNEL, store=self.store,
                                                session_factory=factory, stop_timeout=0)
            self.assertEqual(result, 'stopping')
            self.wait(first.close_entered, 'closer was not spawned')
            old = made[0]
            poller = next(t for t in old._threads if '-run-' in t.name)
            self.assertTrue(poller.is_alive())
            self.assertIs(supervisor._SESSIONS[(OWNER, CHANNEL)], old)
            self.assertFalse(outbox.local_executor(OWNER, CHANNEL))
            self.assertEqual(supervisor.reconcile_owner(OWNER, CHANNEL, store=self.store,
                             session_factory=factory, stop_timeout=0), 'stopping')
            self.assertEqual(len(made), 1)
            first.release()
            self.assertTrue(old.stop(5))
            self.assertFalse(poller.is_alive())
            self.assertEqual(supervisor.reconcile_owner(OWNER, CHANNEL, store=self.store,
                             session_factory=factory), 'started')
            self.assertEqual(len(made), 2)
            print('TRACE start-exception-after-spawn: old_poller_retained=1; '
                  'replacement_only_after_join=1; bridge_withdrawn=1', flush=True)

    def test_08_terminal_storage_failure_plus_partial_start_failure_is_not_lost(self):
        first = self.gate(EndingTransport())
        second = self.gate(GateTransport())
        original_status = self.store.set_status
        original_start = threading.Thread.start
        made = []

        def status(channel, state, *args, **kwargs):
            if state == 'needs_login':
                raise ConnectionError('synthetic first terminal write failure')
            return original_status(channel, state, *args, **kwargs)

        def fail_second_start(thread):
            if thread.name == f'wechat-outbox-{OWNER}' and len(made) == 1:
                first.release_run.set()
                self.wait(first.entered, 'poller did not begin')
                made[0]._threads[0].join(5)
                self.assertFalse(made[0]._threads[0].is_alive())
                self.assertEqual(made[0]._unstored_terminal, ('needs_login', 'synthetic terminal'))
                raise RuntimeError('synthetic second-thread start failure')
            return original_start(thread)

        def factory(owner, channel, *, store):
            made.append(BotSession(owner, channel, store=store, transport=first if not made else second))
            return made[-1]

        with patch.object(self.store, 'set_status', side_effect=status), \
             patch.object(threading.Thread, 'start', fail_second_start):
            result = supervisor.reconcile_owner(OWNER, CHANNEL, store=self.store,
                                                session_factory=factory, stop_timeout=5)
            pending = made[0]._unstored_terminal
            owned = (OWNER, CHANNEL) in supervisor._SESSIONS
            stored = self.store.account(CHANNEL)['status']['state']
            next_action = supervisor.reconcile_owner(OWNER, CHANNEL, store=self.store,
                                                      session_factory=factory, stop_timeout=5)
            print('TRACE terminal-and-start-failure: first_status_failed=1; start_result=' + result +
                  '; pending=' + repr(pending) + '; original_still_owned=' + str(owned) +
                  '; stored=' + stored + '; next_action=' + next_action +
                  '; total_instances=' + str(len(made)), flush=True)
            self.assertTrue(owned, 'cannot drop session with uncommitted terminal state')
            self.assertNotEqual(next_action, 'started', 'must commit terminal before replacement')


if __name__ == '__main__':
    unittest.main(verbosity=2)
