"""Two-process synthetic mirror probe; accepts seed/check under a pre-import guard.

The persisted JSON belongs exclusively to scratch, not a real storage backend.
This demonstrates process re-import semantics, not production restart behavior.
"""
import json
import os
import sys

if not hasattr(sys, '_rework_guard'):
    print('SKIP: synthetic pre-import guard required')
    sys.exit(0)

import lib

if lib._SAVED_CONFIG.get('synthetic_marker') != 'server':
    raise RuntimeError('synthetic configuration not loaded')

from lib.agent_core.storage_errors import StorageError
from lib.router.proactive.digest_messages import resolve_ui_language
from lib.ui_language_settings import initialize_ui_language, set_ui_language


class ScratchStore:
    def __init__(self, rows):
        self.rows = rows

    def query(self, operation, payload):
        assert operation == 'record.get'
        assert payload['key'] == str(payload['user_id'])
        return self.rows.get(payload['key'])

    def command(self, operation, payload, _key):
        assert operation == 'record.put'
        key = payload['key']
        old = self.rows.get(key)
        version = old['version'] if old else 0
        if version != payload['expected_version']:
            raise StorageError('database_conflict', 'synthetic conflict')
        self.rows[key] = {'version': version + 1, 'value': payload['value']}
        return {'version': version + 1}


scratch = sys._rework_guard['scratch']
file_path = os.path.join(scratch, 'data', 'new-synthetic-restart.json')
if sys.argv[1:] == ['seed']:
    store = ScratchStore({})
    assert resolve_ui_language(101, client=store) == 'zh'
    initialize_ui_language(101, 'en', client=store)
    set_ui_language(101, 'fr', 1, client=store)
    with open(file_path, 'x', encoding='utf-8') as file:
        json.dump(store.rows, file)
    print('synthetic process 1: empty/default then confirmed fr')
elif sys.argv[1:] == ['check']:
    with open(file_path, encoding='utf-8') as file:
        store = ScratchStore(json.load(file))
    assert resolve_ui_language(101, client=store) == 'fr'
    assert resolve_ui_language(202, client=store) == 'zh'
    assert set_ui_language(101, 'ja', 2, client=store)['revision'] == 3
    assert resolve_ui_language(101, client=store) == 'ja'
    print('synthetic process 2: read fr then switched ja; other owner default')
else:
    raise SystemExit('pass exactly seed or check')
