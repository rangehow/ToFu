"""Pure-memory self-tests of the session audit oracle, not a candidate or production fix.

Run only in an env -i scratch process with the session sitecustomize guard
installed before importing this module. No lib module or real service is used.
The fake supervisor below demonstrates oracle outcomes; it is not the candidate.
"""
import sitecustomize as guard

import os
import socket
import sys
import unittest
from types import SimpleNamespace

import probe


class FakeIds:
    @staticmethod
    def thread_key(channel, kind, peer):
        return ':'.join((channel, kind, peer))


class FakeSupervisor:
    """Test double implementing only the three synthetic outcomes under review."""
    def __init__(self, store):
        self.store = store
        self.old = SimpleNamespace(_unstored_terminal=probe.SYNTHETIC_TERMINAL,
                                   _starting=probe.threading.Event(), _close_scheduling=False,
                                   _transport=None, _close_started=False, _threads=[],
                                   _executor_wake=object())
        self.rows = [(self.old, store, None)]
        self.registry = {(probe.OWNER, probe.CHANNEL): self.old}

    def retry(self):
        try:
            self.store.set_status(probe.CHANNEL, *self.old._unstored_terminal,
                                  when=lambda account: bool(account.get('enabled')))
        except OSError:
            return 'stopping'
        self.old._unstored_terminal = None
        self.registry.pop((probe.OWNER, probe.CHANNEL))
        return (self.store.account(probe.CHANNEL)['status']['state'])

    def lose_and_replace(self):
        replacement = SimpleNamespace(_unstored_terminal=None)
        self.registry[(probe.OWNER, probe.CHANNEL)] = replacement
        self.rows.append((replacement, self.store, None))
        self.store.set_status(probe.CHANNEL, 'starting')
        return 'started'

    def assert_oracle(self, *, retry_fails, second, attempts, registered_wake=None):
        probe.assert_supervisor_terminal_oracle(
            retry_fails=retry_fails, second=second, old=self.old, store=self.store,
            rows=self.rows, registry=self.registry, attempts=attempts, registered_wake=registered_wake)


def inert_replacement():
    """An allocated fake object that has never been registered or started."""
    return SimpleNamespace(_starting=probe.threading.Event(), _threads=[], _executor_wake=object())


class TerminalRetryOracleTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not guard.GUARD_ACTIVE or 'lib' in sys.modules:
            raise RuntimeError('guard must precede the synthetic test and any application import')
        probe.ids = FakeIds  # FakeStore needs only a synthetic thread-key value.

    @classmethod
    def tearDownClass(cls):
        if 'lib' in sys.modules:
            raise AssertionError('pure-memory oracle test unexpectedly imported application code')

    def make_fixture(self, *, retry_fails):
        store = probe.FakeStore()
        attempts = probe.inject_terminal_store_failures(store, fail_retries=retry_fails)
        store.set_status(probe.CHANNEL, 'starting')
        with self.assertRaises(OSError):
            store.set_status(probe.CHANNEL, *probe.SYNTHETIC_TERMINAL)
        store.set_status(probe.CHANNEL, 'error')
        return FakeSupervisor(store), attempts

    def test_guard_is_active_without_candidate_import(self):
        self.assertTrue(guard.GUARD_ACTIVE)
        self.assertNotIn('lib', sys.modules)
        self.assertIs(socket.socket.connect, guard._blocked)
        self.assertIs(socket.socket.bind, guard._blocked)
        self.assertIs(socket.getaddrinfo, guard._blocked)
        with self.assertRaises(PermissionError):
            open(os.environ['AUDIT_CANARY'], encoding='utf-8')
        with self.assertRaises(PermissionError):
            os.stat(os.environ['AUDIT_CANARY'])

    def test_retained_and_failed_retry_stays_stopping(self):
        fake, attempts = self.make_fixture(retry_fails=True)
        second = fake.retry()
        self.assertEqual(attempts, [True, True])
        self.assertEqual(second, 'stopping')
        self.assertIs(fake.registry[(probe.OWNER, probe.CHANNEL)], fake.old)
        self.assertEqual(fake.old._unstored_terminal, probe.SYNTHETIC_TERMINAL)
        fake.assert_oracle(retry_fails=True, second=second, attempts=attempts)

    def test_retained_and_successful_retry_can_return_kicked(self):
        fake, attempts = self.make_fixture(retry_fails=False)
        second = fake.retry()
        self.assertEqual(attempts, [True, False])
        self.assertEqual(second, 'kicked')
        self.assertEqual(fake.store.statuses[-1], probe.SYNTHETIC_TERMINAL)
        self.assertEqual(fake.store.account(probe.CHANNEL)['status']['state'], 'kicked')
        self.assertIsNone(fake.old._unstored_terminal)
        self.assertEqual(fake.registry, {})
        fake.assert_oracle(retry_fails=False, second=second, attempts=attempts)

    def test_success_rejects_error_and_stopping_after_join(self):
        fake, attempts = self.make_fixture(retry_fails=False)
        self.assertEqual(fake.retry(), 'kicked')
        with self.assertRaisesRegex(AssertionError, 'wrong state'):
            fake.assert_oracle(retry_fails=False, second='error', attempts=attempts)
        with self.assertRaisesRegex(AssertionError, 'no longer owns'):
            fake.assert_oracle(retry_fails=False, second='stopping', attempts=attempts)
        fake.registry[(probe.OWNER, probe.CHANNEL)] = fake.old
        with self.assertRaisesRegex(AssertionError, 'after the old session joined'):
            fake.assert_oracle(retry_fails=False, second='stopping', attempts=attempts)
        fake.old._starting.set()  # A real outstanding reservation permits stopping.
        fake.assert_oracle(retry_fails=False, second='stopping', attempts=attempts)

    def test_failed_retry_rejects_stopping_without_the_owned_pending(self):
        fake, attempts = self.make_fixture(retry_fails=True)
        self.assertEqual(fake.retry(), 'stopping')
        fake.old._unstored_terminal = None
        with self.assertRaisesRegex(AssertionError, 'lost or changed the pending'):
            fake.assert_oracle(retry_fails=True, second='stopping', attempts=attempts)
        fake.old._unstored_terminal = probe.SYNTHETIC_TERMINAL
        fake.registry[(probe.OWNER, probe.CHANNEL)] = SimpleNamespace(
            _unstored_terminal=probe.SYNTHETIC_TERMINAL)
        with self.assertRaisesRegex(AssertionError, 'registry contains a replacement'):
            fake.assert_oracle(retry_fails=True, second='stopping', attempts=attempts)

    def test_lost_pending_and_replacement_fails_both_schedules(self):
        for retry_fails in (False, True):
            with self.subTest(retry_fails=retry_fails):
                fake, attempts = self.make_fixture(retry_fails=retry_fails)
                second = fake.lose_and_replace()
                self.assertEqual(second, 'started')
                self.assertEqual(fake.old._unstored_terminal, probe.SYNTHETIC_TERMINAL)
                with self.assertRaisesRegex(AssertionError, 'registry contains a replacement'):
                    fake.assert_oracle(retry_fails=retry_fails, second=second, attempts=attempts)

    def test_success_requires_commit_cleared_pending_and_no_replacement(self):
        for defect in ('no_write', 'wrong_account_state', 'wrong_account_detail',
                       'pending_not_cleared', 'replacement'):
            with self.subTest(defect=defect):
                fake, attempts = self.make_fixture(retry_fails=False)
                second = fake.retry()
                if defect == 'no_write':
                    fake.store.statuses = [item for item in fake.store.statuses if item != probe.SYNTHETIC_TERMINAL]
                elif defect == 'wrong_account_state':
                    fake.store._account['status'] = {'state': 'error'}
                elif defect == 'wrong_account_detail':
                    fake.store._account['status']['detail'] = 'different synthetic detail'
                elif defect == 'pending_not_cleared':
                    fake.old._unstored_terminal = probe.SYNTHETIC_TERMINAL
                else:
                    fake.rows.append((object(), fake.store, None))
                with self.assertRaises(AssertionError):
                    fake.assert_oracle(retry_fails=False, second=second, attempts=attempts)

    def test_success_allows_a_created_but_unadmitted_object(self):
        fake, attempts = self.make_fixture(retry_fails=False)
        second = fake.retry()
        unused = inert_replacement()
        fake.rows.append((unused, fake.store, None))
        # A mere constructor call with no registration, start or worker
        # reservation is not evidence of an admitted replacement.
        fake.assert_oracle(retry_fails=False, second=second, attempts=attempts)

    def test_success_rejects_registry_or_executor_replacement_even_if_rows_unchanged(self):
        fake, attempts = self.make_fixture(retry_fails=False)
        second = fake.retry()
        replacement = inert_replacement()
        fake.registry[(probe.OWNER, probe.CHANNEL)] = replacement
        with self.assertRaisesRegex(AssertionError, 'registry contains a replacement'):
            fake.assert_oracle(retry_fails=False, second=second, attempts=attempts)
        fake.registry.clear()
        with self.assertRaisesRegex(AssertionError, 'replacement executor is registered'):
            fake.assert_oracle(retry_fails=False, second=second, attempts=attempts,
                               registered_wake=replacement._executor_wake)
        fake.rows.append((replacement, fake.store, None))
        replacement._starting.set()
        with self.assertRaisesRegex(AssertionError, 'replacement start is in progress'):
            fake.assert_oracle(retry_fails=False, second=second, attempts=attempts)
        replacement._starting.clear()
        replacement._threads.append(SimpleNamespace(name=f'{probe.CHANNEL}-run-{probe.OWNER}'))
        with self.assertRaisesRegex(AssertionError, 'replacement has a run/outbox thread'):
            fake.assert_oracle(retry_fails=False, second=second, attempts=attempts)

    def test_failure_requires_an_actual_failed_retry_ownership_and_stopping(self):
        for defect in ('no_retry', 'lost_ownership', 'lost_pending', 'wrong_return', 'replacement'):
            with self.subTest(defect=defect):
                fake, attempts = self.make_fixture(retry_fails=True)
                second = 'stopping' if defect == 'no_retry' else fake.retry()
                if defect == 'lost_ownership':
                    fake.registry.clear()
                elif defect == 'lost_pending':
                    fake.old._unstored_terminal = None
                elif defect == 'wrong_return':
                    second = 'started'
                elif defect == 'replacement':
                    fake.rows.append((object(), fake.store, None))
                with self.assertRaises(AssertionError):
                    fake.assert_oracle(retry_fails=True, second=second, attempts=attempts)

    def test_conditionally_rejected_write_is_not_a_success(self):
        fake, attempts = self.make_fixture(retry_fails=False)
        fake.store.set_status(probe.CHANNEL, *probe.SYNTHETIC_TERMINAL, when=lambda _account: False)
        fake.old._unstored_terminal = None  # A normal return did not mean a write committed.
        with self.assertRaisesRegex(AssertionError, 'did not actually write'):
            fake.assert_oracle(retry_fails=False, second='kicked', attempts=attempts)


if __name__ == '__main__':
    unittest.main(verbosity=2)
