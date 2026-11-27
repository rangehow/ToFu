"""Synthetic lifecycle audit of the archived candidate, using real BotSession/outbox entry points.

No monkeypatch of the candidate's start, _run, execute_outbox, execute,
bridge_state, or store interfaces. One stop/start test wraps register_executor,
calling the real function first, to pause at its registration linearization
point. Faults are injected through fake ports. All bridge and store data are
synthetic and resident in this process.
"""
import copy
import hashlib
import os
from collections import Counter
import socket
import sys
import threading
import traceback

import sitecustomize as guard

WAIT = 12.0
OWNER = 27101
CHANNEL = 'wechat'
SYNTHETIC_TERMINAL = ('kicked', 'synthetic terminal condition')
RESULTS = {'pass': 0, 'fail': 0, 'skip': 0}


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def wait(event, label):
    check(event.wait(WAIT), 'timeout waiting for ' + label)


def denied(call, label):
    try:
        call()
    except PermissionError:
        return
    raise AssertionError(label + ' was not denied')


def run_case(name, function):
    try:
        function()
    except BaseException:
        RESULTS['fail'] += 1
        print('FAIL', name, flush=True)
        traceback.print_exc()
        return False
    RESULTS['pass'] += 1
    print('PASS', name, flush=True)
    return True


def bootstrap():
    global lib, outbox, BotSession, SessionEnded, ChannelError, ids
    check(guard.GUARD_ACTIVE and 'lib' not in sys.modules, 'guard was not active before application import')
    scratch = os.environ['AUDIT_SCRATCH']
    for name in ('HOME', 'TMPDIR', 'XDG_CONFIG_HOME', 'XDG_CACHE_HOME', 'XDG_DATA_HOME', 'TOFU_DATA_DIR'):
        check(os.environ[name].startswith(scratch + os.sep), name + ' escaped scratch')
    check(sys.path[1:3] == [scratch + '/guard', scratch + '/candidate'], 'PYTHONPATH order differs')
    canary = os.environ['AUDIT_CANARY']
    denied(lambda: open(canary, encoding='utf-8'), 'external canary open')
    denied(lambda: os.stat(canary), 'external canary stat')
    denied(lambda: os.listdir(os.path.dirname(canary)), 'external canary directory list')
    denied(lambda: open(scratch + '/external-canary-link', encoding='utf-8'), 'symlink escape open')
    denied(lambda: os.stat(scratch + '/external-canary-link'), 'symlink escape stat')
    for name in ('connect', 'connect_ex', 'bind', 'send', 'sendall', 'sendto', 'sendmsg'):
        check(getattr(socket.socket, name) is guard._blocked, 'network wrapper absent: ' + name)
    for family, address in ((socket.AF_INET, ('127.0.0.1', 1)), (socket.AF_INET6, ('::1', 1))):
        try:
            closed = socket.socket(family, socket.SOCK_STREAM)
        except OSError as exc:
            if family == socket.AF_INET6:
                RESULTS['skip'] += 1
                print('SKIP guard IPv6 socket creation:', type(exc).__name__, flush=True)
                continue
            raise
        closed.close()  # Even a broken guard cannot reach a real service with this descriptor.
        denied(lambda: closed.connect(address), 'closed-socket connect')
        denied(lambda: closed.bind(address), 'closed-socket bind')
        denied(lambda: closed.connect_ex(address), 'closed-socket connect_ex')
    for name in ('getaddrinfo', 'gethostbyname', 'gethostbyname_ex', 'gethostbyaddr', 'getnameinfo'):
        func = getattr(socket, name)
        check(func is guard._blocked, 'DNS wrapper absent: ' + name)
        denied(lambda: func('synthetic.invalid'), 'DNS ' + name)
    denied(lambda: sys.audit('socket.connect', None, ('127.0.0.1', 1)), 'socket audit connect')
    denied(lambda: sys.audit('socket.bind', None, ('127.0.0.1', 1)), 'socket audit bind')
    import lib
    from lib.channels import outbox
    from lib.channels.bots import ids
    from lib.channels.bots.platform import SessionEnded
    from lib.channels.bots.session import BotSession
    from lib.channels.model import ChannelError
    check(lib.__file__.startswith(scratch + '/candidate/'), 'wrong lib checkout: ' + lib.__file__)
    check(lib.LLM_MODEL == 'synthetic-audit-canary-model' and lib.DEBUG_MODE is True, 'synthetic config not applied')
    check(guard.SYNTHETIC_READS == {'server_config.json', 'features.json'}, 'synthetic config files not observed')
    print('PYTHON_VERSION:', sys.version.replace('\n', ' '), flush=True)
    print('LIB_FILE:', lib.__file__, flush=True)
    print('OUTBOX_FILE:', outbox.__file__, flush=True)
    print('SESSION_FILE:', sys.modules[BotSession.__module__].__file__, flush=True)
    print('GUARD_CANARY: external open/stat/list and scratch symlink open/stat denied', flush=True)
    print('GUARD_NETWORK: IPv4/IPv6 closed-socket connect/bind/connect_ex and DNS denied; network never attempted', flush=True)
    print('SYNTHETIC_CONFIG_READS:', sorted(guard.SYNTHETIC_READS), flush=True)


class FakeStore:
    """Small in-memory port: no storage client, real configuration, or user data."""
    def __init__(self, owner=OWNER, channel=CHANNEL, *, report='ok', failures=0):
        self.owner = owner
        self.channel = channel
        self.key = str(ids.thread_key(channel, 'uid', 'synthetic-peer'))
        self._account = {'enabled': True, 'identity': {'uid': 'synthetic-peer'},
                         'credential': {'name': 'synthetic-only'}, 'commandChat': self.key}
        self.report = report
        self.failures = failures
        self.report_entered = threading.Event()
        self.report_release = threading.Event()
        self.scan = threading.Event()
        self.sent = threading.Event()
        self.lock = threading.RLock()
        self.items = {}
        self.version = 0
        self.seq = 0
        self.statuses = []
        self.echoes = []

    def account(self, channel):
        check(channel == self.channel, 'unexpected account channel')
        with self.lock:
            return copy.deepcopy(self._account)

    def set_status(self, channel, state, detail='', *, when=None, **kwargs):
        check(channel == self.channel, 'unexpected status channel')
        self.report_entered.set()
        if self.report == 'block':
            wait(self.report_release, 'fake status release')
        if self.report == 'fatal':
            raise FatalReport('synthetic cancellation in fake store')
        if self.failures:
            self.failures -= 1
            raise OSError('synthetic fake-store failure')
        with self.lock:
            current = copy.deepcopy(self._account)
            if when is None or when(current):
                self.statuses.append((state, detail))
                self._account['status'] = {'state': state, 'detail': detail}
            return copy.deepcopy(self._account)

    def thread(self, key):
        return {'botReply': {}}

    def active_outbox(self, *, channel):
        check(channel == self.channel, 'unexpected queue channel')
        self.scan.set()
        with self.lock:
            return [copy.deepcopy(item) for item in self.items.values()
                    if item.state in ('queued', 'sending', 'unknown')]

    def next_queue_seq(self, _key):
        with self.lock:
            self.seq += 1
            return self.seq

    def create_outbox_item(self, item, *, audit=False):
        with self.lock:
            if item.id in self.items:
                return copy.deepcopy(self.items[item.id]), False
            self.items[item.id] = copy.deepcopy(item)
            self.version += 1
            return copy.deepcopy(item), True

    def outbox_item(self, item_id):
        with self.lock:
            item = self.items.get(item_id)
            return copy.deepcopy(item), self.version

    def save_outbox_item(self, item, version):
        with self.lock:
            check(version == self.version, 'fake store version conflict')
            self.items[item.id] = copy.deepcopy(item)
            self.version += 1

    def remember_echo(self, channel, item_id, *, external_id, client_id):
        self.echoes.append((channel, item_id, external_id, client_id))
        self.sent.set()


class FatalReport(BaseException):
    pass


def inject_terminal_store_failures(store, *, fail_retries):
    """Fail the first kicked write, and optionally every later kicked write.

    Only this FakeStore instance is wrapped. Each entry says whether the fake
    was instructed to fail that attempt, not whether a conditional write applied.
    """
    set_status = store.set_status
    attempts = []

    def injected(channel, state, *args, **kwargs):
        if state == SYNTHETIC_TERMINAL[0]:
            should_fail = not attempts or fail_retries
            attempts.append(should_fail)
            if should_fail:
                store.failures += 1
        return set_status(channel, state, *args, **kwargs)

    store.set_status = injected
    return attempts


def session_has_unjoined_reservation(session):
    """Inspect the candidate's stop reservations without calling stop or changing state."""
    return (session._starting.is_set() or session._close_scheduling
            or (session._transport is not None and not session._close_started)
            or any(thread.ident is None or thread.is_alive() for thread in session._threads))


def assert_supervisor_terminal_oracle(*, retry_fails, second, old, store, rows, registry, attempts,
                                      registered_wake=None):
    """Check durable-or-owned state and actual admission, not factory construction alone."""
    check(attempts and attempts[0], 'initial terminal write was not fault-injected')
    current = registry.get((OWNER, CHANNEL))
    check(current is None or current is old, 'supervisor registry contains a replacement')
    old_wake = getattr(old, '_executor_wake', None)
    check(registered_wake is None or registered_wake is old_wake,
          'replacement executor is registered')
    for candidate, _candidate_store, _bridge in rows:
        if candidate is old:
            continue
        # Creating an object is harmless; an in-progress start, a reserved or
        # launched run/outbox thread, or its registered callback is admission.
        starting = getattr(candidate, '_starting', None)
        threads = getattr(candidate, '_threads', None)
        wake = getattr(candidate, '_executor_wake', None)
        check(starting is not None and threads is not None and wake is not None,
              'cannot establish replacement start state')
        check(not starting.is_set(), 'replacement start is in progress')
        check(not any(thread.name in (f'{CHANNEL}-run-{OWNER}', f'{CHANNEL}-outbox-{OWNER}')
                      for thread in threads), 'replacement has a run/outbox thread or reservation')
        check(registered_wake is not wake, 'replacement executor is registered')
    if retry_fails:
        check(len(attempts) >= 2 and all(attempts), 'terminal retry did not encounter the fake outage')
        check(registry.get((OWNER, CHANNEL)) is old, 'supervisor no longer owns the pending terminal')
        check(old._unstored_terminal == SYNTHETIC_TERMINAL, 'failed retry lost or changed the pending terminal')
        check(second == 'stopping', 'failed terminal retry did not return stopping')
        check(not any(state == SYNTHETIC_TERMINAL[0] for state, _ in store.statuses),
              'failed terminal retry unexpectedly persisted kicked')
    else:
        check(any(not failed for failed in attempts[1:]), 'terminal retry was never attempted after the outage')
        check(old._unstored_terminal is None, 'successful retry did not clear pending terminal')
        check(SYNTHETIC_TERMINAL in store.statuses, 'terminal retry did not actually write the terminal status')
        current_status = store.account(CHANNEL).get('status') or {}
        check((current_status.get('state'), current_status.get('detail')) == SYNTHETIC_TERMINAL,
              'persisted account does not hold the terminal state and detail')
        # A committed retry may return kicked immediately. Stopping is valid
        # only while the same session still owns an unfinished join.
        if second == 'stopping':
            check(registry.get((OWNER, CHANNEL)) is old, 'stopping no longer owns the old session')
            check(session_has_unjoined_reservation(old), 'stopping returned after the old session joined')
        else:
            check(second == SYNTHETIC_TERMINAL[0], 'successful terminal retry returned the wrong state')


class FakeBridge:
    def __init__(self, ending='normal'):
        self.ending = ending
        self.entered = threading.Event()
        self.release = threading.Event()
        self.closed = threading.Event()
        self.sends = []
        self.close_count = 0

    def run(self, _sink):
        self.entered.set()
        wait(self.release, 'fake bridge release')
        if self.ending == 'terminal':
            raise SessionEnded(*SYNTHETIC_TERMINAL)
        if self.ending == 'error':
            raise RuntimeError('synthetic bridge error')

    def close(self):
        self.close_count += 1
        self.closed.set()

    def send(self, kind, peer, text, *, item_id, reply):
        check((kind, peer, text) == ('uid', 'synthetic-peer', 'synthetic text only'), 'unexpected fake send')
        self.sends.append((kind, peer, text, item_id, reply))
        return {'ok': True, 'externalId': '12345', 'clientId': 'fake-client'}


def make_session(owner=OWNER, channel=CHANNEL, *, report='ok', ending='normal', failures=0):
    store = FakeStore(owner, channel, report=report, failures=failures)
    bridge = FakeBridge(ending)
    return BotSession(owner, channel, store=store, transport=bridge), store, bridge


def start(session, bridge):
    session.start()
    wait(bridge.entered, 'real session transport.run')


def callback_is(session):
    with outbox._EXECUTORS_GUARD:
        return outbox._EXECUTORS.get((session.owner, session.channel)) is session._executor_wake


def stop_all(triples):
    for _session, store, bridge in triples:
        store.report_release.set()
        bridge.release.set()
    for session, _store, _bridge in triples:
        check(session.stop(WAIT), 'session did not join in cleanup')


def empty_registry():
    with outbox._EXECUTORS_GUARD:
        check(not outbox._EXECUTORS, 'unexpected leftover executor registration')


def enqueue(store, suffix):
    return outbox.enqueue(store.owner, store.key, 'synthetic text only', idempotency_key='fake-' + suffix,
                          origin={'kind': 'tool', 'conversationId': '', 'turnId': ''},
                          store=store, require_hosted=True)


def test_real_delivery_and_blocked_report():
    empty_registry()
    session, store, bridge = make_session(report='block')
    try:
        start(session, bridge)
        check(callback_is(session) and outbox.require_bridge(OWNER, CHANNEL) == 'running', 'live bridge not registered')
        item = enqueue(store, 'before-retire')
        wait(store.sent, 'real outbox.execute synthetic delivery')
        actual, _ = store.outbox_item(item.id)
        check(actual.state == 'sent' and len(bridge.sends) == 1 and len(store.echoes) == 1,
              'real outbox did not send once through fake bridge')
        bridge.release.set()
        wait(store.report_entered, 'blocked _report_end')
        check(session.end_report_pending() and session._threads[0].is_alive(), 'report did not block run thread')
        check(not outbox.local_executor(OWNER, CHANNEL), 'old executor was not withdrawn before report')
        check(not outbox.wake_local_executors(OWNER, CHANNEL), 'retired executor still wakes')
        check(outbox.bridge_state(OWNER, CHANNEL) == 'not_hosted', 'hosted bridge still advertised')
        before = len(store.items)
        try:
            enqueue(store, 'after-retire')
        except ChannelError as error:
            check(error.code == 'channel_bridge_not_hosted', 'wrong refusal code: ' + error.code)
        else:
            raise AssertionError('require_hosted enqueue accepted without a bridge')
        check(len(store.items) == before and len(bridge.sends) == 1, 'refusal created an item or sent')
    finally:
        stop_all([(session, store, bridge)])
    empty_registry()


def test_blocked_outcome(ending):
    empty_registry()
    session, store, bridge = make_session(report='block', ending=ending)
    try:
        start(session, bridge)
        bridge.release.set()
        wait(store.report_entered, 'blocked report for ' + ending)
        check(session.end_report_pending() and not outbox.local_executor(OWNER, CHANNEL), 'late deregistration')
        check(session._threads[0].is_alive(), 'report was not actually blocked')
        store.report_release.set()
        session._threads[0].join(WAIT)
        check(not session._threads[0].is_alive() and not session.end_report_pending(), 'report never finished')
        expected = {'normal': 'disconnected', 'terminal': 'kicked', 'error': 'error'}[ending]
        check(store.statuses[0][0] == expected, 'unexpected terminal report state')
        if ending == 'error':
            check(isinstance(session.outcome(), RuntimeError), 'bridge error not retained')
    finally:
        stop_all([(session, store, bridge)])
    empty_registry()


def test_report_store_exception(ending):
    empty_registry()
    session, store, bridge = make_session(ending=ending, failures=1)
    try:
        start(session, bridge)
        bridge.release.set()
        wait(store.report_entered, 'failing status write')
        session._threads[0].join(WAIT)
        check(not session._threads[0].is_alive(), 'failed report left poller alive')
        check(not session.end_report_pending() and not outbox.local_executor(OWNER, CHANNEL), 'failed report kept bridge')
        if ending == 'terminal':
            check(session._unstored_terminal == ('kicked', 'synthetic terminal condition'), 'terminal retry was lost')
            check(session.retry_unstored_terminal(), 'terminal retry failed after fake outage')
            check(store.statuses[-1][0] == 'kicked', 'terminal retry did not store')
    finally:
        stop_all([(session, store, bridge)])
    empty_registry()


def test_escaping_report_exception():
    empty_registry()
    session, store, bridge = make_session(report='fatal')
    original_hook = threading.excepthook
    caught = []
    def hook(args):
        caught.append(args.exc_value)
    threading.excepthook = hook
    try:
        start(session, bridge)
        bridge.release.set()
        wait(store.report_entered, 'fatal status write')
        session._threads[0].join(WAIT)
        check(len(caught) == 1 and isinstance(caught[0], FatalReport), 'escaping BaseException was not observed')
        check(not session.end_report_pending() and not outbox.local_executor(OWNER, CHANNEL), 'escaping error retained bridge')
    finally:
        threading.excepthook = original_hook
        stop_all([(session, store, bridge)])
    empty_registry()


def test_two_replacements_and_key_identity():
    empty_registry()
    triples = [make_session(report='block'), make_session(), make_session(),
               make_session(owner=OWNER + 1), make_session(channel='qq')]
    old, second, newest, other_owner, other_channel = [row[0] for row in triples]
    try:
        for session, _store, bridge in triples:
            start(session, bridge)
        check(callback_is(newest) and callback_is(other_owner) and callback_is(other_channel),
              'wrong owner/channel callback after two replacements')
        check(not outbox.unregister_executor(OWNER, newest.tick, channel=CHANNEL),
              'fresh bound method incorrectly matched callback identity')
        check(not outbox.unregister_executor(OWNER + 1, newest._executor_wake, channel=CHANNEL),
              'callback removed different owner')
        check(not outbox.unregister_executor(OWNER, newest._executor_wake, channel='qq'),
              'callback removed different channel')
        triples[0][2].release.set()
        wait(triples[0][1].report_entered, 'old report after two replacements')
        check(callback_is(newest), 'old first finally removed newer callback')
        check(callback_is(other_owner) and callback_is(other_channel), 'other key lost during retirement')
        check(outbox.wake_local_executors(OWNER, CHANNEL), 'newest callback not wakeable')
        wait(triples[2][1].scan, 'newest real executor queue scan')
        check(not second.stop(0), 'stop joined a fake bridge still blocked in run')
        check(callback_is(newest), 'middle replacement stop removed newest callback')
        triples[1][2].release.set()
        check(second.stop(WAIT), 'middle replacement failed to join')
        check(callback_is(newest), 'middle replacement final cleanup removed newest callback')
        triples[0][1].report_release.set()
        old._threads[0].join(WAIT)
        check(not old._threads[0].is_alive() and callback_is(newest), 'old second finally removed newest callback')
        check(callback_is(other_owner) and callback_is(other_channel), 'neighbor owner/channel callback lost')
    finally:
        stop_all(triples)
    empty_registry()


def test_stop_during_blocked_report():
    empty_registry()
    old_row, new_row = make_session(report='block'), make_session()
    old, store, bridge = old_row
    new, _, new_bridge = new_row
    try:
        start(old, bridge)
        bridge.release.set()
        wait(store.report_entered, 'blocked report before stop')
        check(not old.stop(0), 'stop claimed joined while status write was blocked')
        wait(bridge.closed, 'old fake transport close')
        start(new, new_bridge)
        check(callback_is(new), 'replacement was not registered')
        check(not old.stop(0), 'second stop joined while report was blocked')
        check(callback_is(new), 'old stop removed replacement')
        store.report_release.set()
        check(old.stop(WAIT), 'old did not join once report finished')
        check(callback_is(new), 'old final cleanup removed replacement after stop')
    finally:
        stop_all([old_row, new_row])
    empty_registry()


def test_stop_between_registration_and_start():
    empty_registry()
    old_row, new_row = make_session(), make_session()
    old, _, old_bridge = old_row
    new, _, new_bridge = new_row
    registered, release = threading.Event(), threading.Event()
    errors = []
    real_register = outbox.register_executor
    def intercept(owner, wake, *, channel):
        real_register(owner, wake, channel=channel)  # Real registration happens before the barrier.
        if wake is old._executor_wake:
            registered.set()
            wait(release, 'registration barrier')
    def start_old():
        try:
            old.start()
        except BaseException as exc:
            errors.append(exc)
    outbox.register_executor = intercept
    worker = threading.Thread(target=start_old, daemon=True)
    try:
        worker.start()
        wait(registered, 'real registration before stop')
        check(callback_is(old) and old._starting.is_set(), 'barrier did not capture registration')
        check(not old.stop(0), 'stop succeeded while start was incomplete')
        check(not outbox.local_executor(OWNER, CHANNEL), 'stop did not withdraw registered callback')
        start(new, new_bridge)
        check(callback_is(new), 'replacement not registered during paused old start')
        release.set()
        worker.join(WAIT)
        check(not worker.is_alive() and not errors, 'old start did not return cleanly')
        check(not old_bridge.entered.is_set(), 'old transport run started after stop')
        check(callback_is(new), 'old post-registration cleanup removed replacement')
        check(old.stop(WAIT), 'old partial start did not join')
    finally:
        release.set()
        worker.join(WAIT)
        outbox.register_executor = real_register
        stop_all([old_row, new_row])
    empty_registry()


def test_stop_then_retry_terminal_observation():
    """Direct API observation, not a claim that supervisor takes this exact path."""
    empty_registry()
    session, store, bridge = make_session(ending='terminal', failures=1)
    try:
        start(session, bridge)
        bridge.release.set()
        session._threads[0].join(WAIT)
        check(not session._threads[0].is_alive() and session._unstored_terminal is not None,
              'synthetic failed terminal report not prepared')
        check(session.stop(WAIT), 'failed terminal session did not stop')
        result = session.retry_unstored_terminal()
        print('OBSERVED stop_then_direct_retry: returned=%s pending=%s persisted_kicked=%s' % (
            result, session._unstored_terminal is not None,
            any(state == 'kicked' for state, _ in store.statuses)), flush=True)
        check(result is True and session._unstored_terminal is None and not store.statuses,
              'direct retry behavior changed; reassess this observation')
    finally:
        stop_all([(session, store, bridge)])
    empty_registry()


def test_supervisor_terminal_write_failure_and_second_thread_start_failure(*, retry_fails=False):
    """Run the real supervisor; inject only fake ports and one Thread.start failure."""
    from lib.channels.bots import supervisor
    empty_registry()
    check(not supervisor._SESSIONS and not supervisor._STOPPING.is_set(), 'supervisor not clean')
    store = FakeStore()
    attempts = inject_terminal_store_failures(store, fail_retries=retry_fails)
    rows = []
    original_start = threading.Thread.start
    original_credential = supervisor._credential_present
    original_router = supervisor.global_router_binding
    start_failure = []

    def factory(owner, channel, *, store):
        bridge = FakeBridge('terminal' if not rows else 'normal')
        session = BotSession(owner, channel, store=store, transport=bridge)
        rows.append((session, store, bridge))
        return session

    def fail_outbox_start(thread):
        if thread.name == f'{CHANNEL}-outbox-{OWNER}' and not start_failure:
            start_failure.append(True)
            old, _, bridge = rows[0]
            bridge.release.set()
            old._threads[0].join(WAIT)
            check(not old._threads[0].is_alive(), 'terminal report did not finish before outbox start fault')
            check(old._unstored_terminal == SYNTHETIC_TERMINAL,
                  'terminal failure was not retained before start fault')
            raise RuntimeError('synthetic second Thread.start failure')
        return original_start(thread)

    # These injected ports avoid reading any credential vault or starting a real router.
    supervisor._credential_present = lambda _account: True
    supervisor.global_router_binding = lambda *_args, **_kwargs: object()
    threading.Thread.start = fail_outbox_start
    try:
        first = supervisor.reconcile_owner(OWNER, CHANNEL, store=store, session_factory=factory)
        threading.Thread.start = original_start
        old = rows[0][0]
        retained_before = supervisor._SESSIONS.get((OWNER, CHANNEL)) is old
        pending_before = old._unstored_terminal is not None
        check(start_failure and attempts and attempts[0], 'fault schedule did not execute')
        second = supervisor.reconcile_owner(OWNER, CHANNEL, store=store, session_factory=factory)
        with outbox._EXECUTORS_GUARD:
            registered_wake = outbox._EXECUTORS.get((OWNER, CHANNEL))
        print('OBSERVED supervisor_partial_start: retry_fails=%s first=%s old_pending_before=%s '
              'old_owned_before=%s second=%s old_pending_after=%s old_owned_after=%s '
              'sessions_created=%s terminal_attempts_fail=%s' % (
                  retry_fails, first, pending_before, retained_before, second,
                  old._unstored_terminal is not None,
                  supervisor._SESSIONS.get((OWNER, CHANNEL)) is old, len(rows), attempts), flush=True)
        assert_supervisor_terminal_oracle(
            retry_fails=retry_fails, second=second, old=old, store=store, rows=rows,
            registry=supervisor._SESSIONS, attempts=attempts, registered_wake=registered_wake)
    finally:
        threading.Thread.start = original_start
        for _session, fake_store, bridge in rows:
            fake_store.report_release.set()
            bridge.release.set()
        if rows:
            check(supervisor.stop_bot_sessions(WAIT), 'supervisor cleanup did not join')
            for session, _store, _bridge in rows:
                check(session.stop(WAIT), 'orphan session cleanup did not join')
        supervisor.start_bot_sessions()
        supervisor._credential_present = original_credential
        supervisor.global_router_binding = original_router
    empty_registry()


def main():
    print('OS_LEVEL_ISOLATION: none; Python-level guard has native-code limitations', flush=True)
    if not run_case('guard_before_app_import_and_synthetic_config', bootstrap):
        print('SUMMARY pass=0 fail=1 skip=14 (remaining lifecycle cases not run)', flush=True)
        return 1
    cases = [
        ('real_enqueue_execute_fake_send_blocked_end_refuses', test_real_delivery_and_blocked_report),
        *[('blocked_report_' + ending, lambda ending=ending: test_blocked_outcome(ending))
          for ending in ('normal', 'terminal', 'error')],
        *[('caught_report_store_exception_' + ending, lambda ending=ending: test_report_store_exception(ending))
          for ending in ('normal', 'terminal', 'error')],
        ('escaping_report_baseexception', test_escaping_report_exception),
        ('two_replacements_and_owner_channel_callback_identity', test_two_replacements_and_key_identity),
        ('stop_during_blocked_report_preserves_replacement', test_stop_during_blocked_report),
        ('stop_after_registration_before_start_preserves_replacement', test_stop_between_registration_and_start),
        ('stop_then_direct_terminal_retry_observation', test_stop_then_retry_terminal_observation),
        ('supervisor_terminal_failure_plus_second_start_retry_success',
         lambda: test_supervisor_terminal_write_failure_and_second_thread_start_failure(retry_fails=False)),
        ('supervisor_terminal_failure_plus_second_start_retry_fails',
         lambda: test_supervisor_terminal_write_failure_and_second_thread_start_failure(retry_fails=True)),
    ]
    for name, function in cases:
        run_case(name, function)
    print('GUARD_DENIED_PATH_COUNT:', len(guard.DENIALS), '(five deliberate canary probes; extras mean blocked attempts)', flush=True)
    for (operation, path), count in sorted(Counter(guard.DENIALS).items()):
        if path == os.environ['AUDIT_CANARY']:
            label = 'deliberate-external-canary'
        elif path == '/mnt/rangehow/miniconda3/lib/python312.zip':
            label = 'optional-conda-python312.zip-import-probe'
        else:
            # A digest identifies repeated blocked paths without exposing path names.
            label = 'other-path-sha256:' + hashlib.sha256(path.encode()).hexdigest()[:16]
        print('GUARD_DENIAL_GROUP:', operation, label, 'count=' + str(count), flush=True)
    print('SUMMARY pass={pass} fail={fail} skip={skip}'.format(**RESULTS), flush=True)
    return 1 if RESULTS['fail'] else 0


if __name__ == '__main__':
    sys.exit(main())
