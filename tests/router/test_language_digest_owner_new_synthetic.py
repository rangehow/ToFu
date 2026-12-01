"""Synthetic language-mirror and digest snapshot contract; guarded execution only."""
import sys
import types
import unittest
from datetime import datetime, timezone

if not hasattr(sys, '_rework_guard'):
    if __name__ == '__main__':
        print('SKIP: synthetic pre-import guard required')
        sys.exit(0)
    raise unittest.SkipTest('synthetic pre-import guard required')

import lib

if lib._SAVED_CONFIG.get('synthetic_marker') != 'server':
    raise RuntimeError('synthetic configuration not loaded')

from lib.agent_core.storage_errors import StorageError
from lib.router.proactive import digest
from lib.router.proactive.digest_messages import messages, resolve_ui_language
from lib.ui_language_settings import (
    initialize_ui_language,
    read_ui_language,
    set_ui_language,
)


class SyntheticStore:
    def __init__(self):
        self.rows = {}
        self.reads = 0
        self.writes = 0

    def query(self, operation, payload):
        assert operation == 'record.get'
        assert payload['key'] == str(payload['user_id'])
        self.reads += 1
        return self.rows.get(payload['key'])

    def command(self, operation, payload, _idempotency_key):
        assert operation == 'record.put'
        self.writes += 1
        key = payload['key']
        current = self.rows.get(key)
        version = current['version'] if current else 0
        if version != payload['expected_version']:
            raise StorageError('database_conflict', 'synthetic conflict')
        self.rows[key] = {'version': version + 1, 'value': payload['value']}
        return {'version': version + 1}


def module(name, **attributes):
    instance = types.ModuleType(name)
    instance.__dict__.update(attributes)
    sys.modules[name] = instance


class SyntheticDigestOwner(unittest.TestCase):
    def setUp(self):
        self.store = SyntheticStore()
        self.original_modules = sys.modules.copy()
        module('lib.router.proactive.questions', open_questions=lambda owner, client=None: [
            {'question': 'OWNER_QUESTION_KEEP', 'createdAt': 1, 'blocking': True}])
        module('lib.conversations.coordinator_progress', CoordinatorTaskProgress=object)
        module('lib.router.projects', router_projects=lambda owner, args, client=None: {'projects': []})
        module('lib.router.watchdog.binding', router_watchdog=lambda *a, **k: {'availability': 'absent'})
        module('lib.router.watchdog.signals', FaultSignals=object)
        self.portfolio_languages = []
        module('lib.router.portfolio.view', portfolio_digest=self._portfolio)

    def tearDown(self):
        for name in ('lib.router.proactive.questions', 'lib.conversations.coordinator_progress',
                     'lib.router.projects', 'lib.router.watchdog.binding', 'lib.router.watchdog.signals',
                     'lib.router.portfolio.view'):
            if name in self.original_modules:
                sys.modules[name] = self.original_modules[name]
            else:
                sys.modules.pop(name, None)

    def _portfolio(self, owner, *, client, since, language):
        self.portfolio_languages.append(language)
        return None, {}

    def assemble(self, owner=101):
        return digest.assemble_digest(owner, client=self.store, now=datetime(2025, 1, 1, tzinfo=timezone.utc))

    def test_missing_default_and_same_owner_cas(self):
        self.assertEqual(read_ui_language(101, client=self.store)['revision'], 0)
        text, counts = self.assemble()
        self.assertEqual(counts['language'], 'zh')
        self.assertIn(messages('zh')['title'], text)
        self.assertIn('OWNER_QUESTION_KEEP', text)
        self.assertEqual(self.portfolio_languages, ['zh'])
        self.assertEqual(initialize_ui_language(101, 'fr', client=self.store)['revision'], 1)
        self.assertEqual(initialize_ui_language(101, 'ja', client=self.store)['language'], 'fr')
        self.assertEqual(set_ui_language(101, 'fr', 1, client=self.store)['revision'], 2)
        with self.assertRaises(StorageError) as conflict:
            set_ui_language(101, 'ja', 1, client=self.store)
        self.assertEqual(conflict.exception.code, 'database_conflict')
        self.assertEqual(resolve_ui_language(202, client=self.store), 'zh')

    def test_changed_mirror_affects_next_assembly_not_existing_snapshot(self):
        initialize_ui_language(101, 'fr', client=self.store)
        old_portfolio = self._portfolio

        def mutate_during_assembly(owner, *, client, since, language):
            self.assertEqual(language, 'fr')
            set_ui_language(owner, 'ja', 1, client=client)
            return old_portfolio(owner, client=client, since=since, language=language)

        sys.modules['lib.router.portfolio.view'].portfolio_digest = mutate_during_assembly
        text, counts = self.assemble()
        self.assertEqual(counts['language'], 'fr')
        self.assertIn(messages('fr')['title'], text)
        self.assertEqual(self.portfolio_languages, ['fr'])
        sys.modules['lib.router.portfolio.view'].portfolio_digest = old_portfolio
        text, counts = self.assemble()
        self.assertEqual(counts['language'], 'ja')
        self.assertIn(messages('ja')['title'], text)
        self.assertIn('OWNER_QUESTION_KEEP', text)
        self.assertEqual(self.portfolio_languages, ['fr', 'ja'])

    def test_read_failure_skips_the_digest_and_is_not_treated_as_missing(self):
        def failed(*args):
            raise StorageError('database_unavailable', 'sensitive synthetic text')
        self.store.query = failed
        chats = []
        original = digest._push_command_chats
        digest._push_command_chats = lambda owner, client: chats.append(owner) or []
        try:
            ok, result = digest.run_digest(
                {'user_id': 101}, client=self.store,
                now=datetime(2025, 1, 1, tzinfo=timezone.utc))
        finally:
            digest._push_command_chats = original
        # The unknown language skips this run: no channel is asked, nothing is
        # enqueued, and the durable result names why nothing was sent.
        self.assertTrue(ok)
        self.assertIn('language_unavailable', result)
        self.assertIn('database_unavailable', result)
        self.assertNotIn('sensitive synthetic text', result)
        self.assertEqual(chats, [])
        self.assertEqual(self.store.writes, 0)


if __name__ == '__main__':
    unittest.main(verbosity=2)
