"""Specs for the digest's owner-facing language and concrete-fact content.

docs/ROUTER.md R10: the digest is deterministic and reports in the owner's UI
language. The "before" text here is the digest actually delivered on
2026-11-25 21:00 (channels.v1 outbox record
``u1/outbox/obeceb45eab481b51cd3ea64d0c9831ca9``); the fault it reported is the
real ``router.watchdog.signal.v1`` record
``899bb20696ba34913a5195f83ca746a6`` (createdAt 1795610353514).
"""
from datetime import datetime

import pytest

pytestmark = pytest.mark.unit

_BEFORE_2026_11_25 = (
    '📋 Daily digest — 2026-11-25 21:00\n\n'
    '**1 open fault(s), 1 group(s):**\n'
    '- turn ×1 (worker_lost): Task made no progress for 1848 seconds and was '
    'terminated as wedged.'
)

_REAL_FAULT_2026_11_25 = {
    'createdAt': 1795610353514,
    'error': {'detail': 'Task made no progress for 1848 seconds and was terminated as wedged.',
              'kind': 'worker_lost'},
    'owner': 1,
    'source': 'turn',
    'state': 'open',
    'subject': {'attemptId': 'a0fd3ca8-cf87-433a-82b7-160f2ba27bf3',
                'conversationId': 'coordinator-7728e23a72f5ad6e842ba337184aafa8',
                'projectPath': '/mnt/rangehow/github-recovery-2026-11/ToFu/data/router/1',
                'role': 'global_router',
                'turnId': '86a8b450-adff-44aa-82c8-1d265c81c2cf'},
    'version': 1,
}


class _LanguageStore:
    """The durable ``ui.language.mirror.v1`` record background digests read."""

    def __init__(self, language=None, *, failure=None):
        self.language = language
        self.failure = failure
        self.reads = 0
        self.writes = 0

    def query(self, operation, payload, **kwargs):
        assert operation == 'record.get'
        self.reads += 1
        if self.failure is not None:
            raise self.failure
        if self.language is None:
            return None
        return {'value': {'owner': payload['user_id'], 'language': self.language},
                'version': 1}

    def command(self, operation, payload, key, **kwargs):
        assert operation == 'record.put'
        self.writes += 1
        self.language = payload['value']['language']
        return {'version': 2}


def _install_sources(monkeypatch, *, signals=(), questions=(), projects=(), commitments=None):
    monkeypatch.setattr('lib.router.proactive.questions.open_questions',
                        lambda owner, **kw: list(questions))
    monkeypatch.setattr('lib.router.projects.router_projects',
                        lambda owner, args, **kw: {'projects': list(projects)})
    monkeypatch.setattr('lib.router.watchdog.binding.router_watchdog',
                        lambda owner, **kw: {'availability': 'available'})

    class FaultSignals:
        def __init__(self, owner, *, client=None):
            pass

        def iter_open(self):
            return iter(signals)

    monkeypatch.setattr('lib.router.watchdog.signals.FaultSignals', FaultSignals)

    commitments = commitments or {}

    class Progress:
        def __init__(self, owner, path, client=None):
            self.path = path

        def _head(self):
            return {'value': {'commitments': commitments.get(self.path, [])}}

    monkeypatch.setattr(
        'lib.conversations.coordinator_progress.CoordinatorTaskProgress', Progress)
    monkeypatch.setattr('lib.router.portfolio.view.portfolio_digest',
                        lambda owner, **kw: (None, {}))


def test_ui_language_comes_from_the_stored_ui_setting_and_follows_a_switch():
    from lib.router.proactive.digest_messages import normalize_language, resolve_ui_language
    from lib.ui_language_settings import set_ui_language

    store = _LanguageStore('en')
    assert resolve_ui_language(7, client=store) == 'en'
    # The owner switched the interface language; the next digest reads the
    # newly confirmed value from the same owner mirror.
    set_ui_language(7, 'zh', 1, client=store)
    assert resolve_ui_language(7, client=store) == 'zh'
    # A missing record falls back to the manifest default (zh).
    assert resolve_ui_language(7, client=_LanguageStore()) == 'zh'
    # An unknown code is not a selectable language; normalization keeps the
    # manifest default rather than inventing one.
    assert normalize_language('xx') == 'zh'


def test_digest_text_follows_the_ui_language_end_to_end(monkeypatch):
    from lib.router.proactive.digest import assemble_digest

    _install_sources(monkeypatch, signals=[dict(_REAL_FAULT_2026_11_25)])
    now = datetime(2026, 11, 25, 21, 0)
    zh, zh_counts = assemble_digest(7, client=_LanguageStore('zh'), now=now)
    en, en_counts = assemble_digest(7, client=_LanguageStore('en'), now=now)
    ja, ja_counts = assemble_digest(7, client=_LanguageStore('ja'), now=now)

    assert (zh_counts['language'], en_counts['language'], ja_counts['language']) == (
        'zh', 'en', 'ja')
    assert zh.startswith('📋 每日摘要 — 2026-11-25 21:00')
    assert en.startswith('📋 Daily digest — 2026-11-25 21:00')
    assert ja.startswith('📋 デイリーダイジェスト — 2026-11-25 21:00')
    assert '故障：1' in zh
    assert 'Open faults: 1' in en
    assert '障害：1' in ja
    for text in (zh, en, ja):
        assert _REAL_FAULT_2026_11_25['subject']['conversationId'] in text

    # Switching the setting changes the next digest.
    switched, counts = assemble_digest(7, client=_LanguageStore('en'), now=now)
    assert switched == en and counts['language'] == 'en'


def test_language_storage_failure_skips_the_digest_without_sending(monkeypatch):
    from lib.agent_core.storage_errors import StorageError
    from lib.router.proactive import digest

    _install_sources(monkeypatch, signals=[dict(_REAL_FAULT_2026_11_25)])
    store = _LanguageStore(failure=StorageError('database_unavailable', 'sensitive text'))
    chats, enqueues = [], []
    monkeypatch.setattr(digest, '_push_command_chats',
                        lambda owner, client: chats.append(owner) or [('dx', 'DX', 'chat')])
    monkeypatch.setattr('lib.channels.outbox.enqueue',
                        lambda *args, **kwargs: enqueues.append(args))

    ok, result = digest.run_digest({'user_id': 7}, client=store,
                                   now=datetime(2026, 11, 25, 21, 0))

    # The language is unknown, so the run sends nothing on any channel and
    # records a visible reason instead of guessing a fallback language.
    assert ok is True
    assert result == ('Digest skipped: language_unavailable (database_unavailable); '
                      'no digest was sent.')
    assert store.reads == 1 and store.writes == 0
    assert chats == [] and enqueues == []
    assert 'sensitive text' not in result


def test_native_dispatch_skips_on_the_same_language_failure(monkeypatch):
    from lib.agent_core.storage_errors import StorageError
    from lib.router.proactive import digest

    class Native:
        @staticmethod
        def run_digest_task(task, deps):
            # The native scheduler calls the same assembly dependency; a
            # language failure propagates before any delivery work.
            return deps['assemble'](deps['owner']())

    monkeypatch.setattr(digest, '_native', Native)
    _install_sources(monkeypatch, signals=[dict(_REAL_FAULT_2026_11_25)])
    store = _LanguageStore(failure=StorageError('database_timeout', 'late'))

    ok, result = digest.run_digest({'user_id': 7}, client=store,
                                   now=datetime(2026, 11, 25, 21, 0))

    assert ok is True
    assert result == ('Digest skipped: language_unavailable (database_timeout); '
                      'no digest was sent.')


def test_after_digest_states_count_subject_time_and_source_without_internal_keys(monkeypatch):
    from lib.router.proactive.digest import assemble_digest

    _install_sources(monkeypatch, signals=[dict(_REAL_FAULT_2026_11_25)])
    after, counts = assemble_digest(
        7, language='zh', now=datetime(2026, 11, 25, 21, 0),
        task={'last_run': '2026-11-24T21:00:18.623248'})

    assert counts['faults'] == 1
    assert '时间窗口：2026-11-24 21:00 → 2026-11-25 21:00' in after
    assert '故障：1' in after
    assert '任务工作进程丢失' in after
    assert 'coordinator-7728e23a72f5ad6e842ba337184aafa8' in after
    assert '总负责人' in after
    assert '×1' in after
    # What the old delivered text did: producer key, kind enum, raw English
    # detail, Markdown that the channel does not render.
    assert _BEFORE_2026_11_25.split('\n\n', 1)[1] != after
    for internal in ('worker_lost', 'turn ×', 'Task made no progress', '**'):
        assert internal not in after


def test_digest_sections_name_their_project_or_source(monkeypatch):
    from lib.router.proactive.digest import assemble_digest

    projects = [
        {'project_path': '/work/ToFu', 'availability': 'available',
         'active_workers': 2,
         'last_report': {'kind': 'delivery', 'title': 'Release 1.2', 'unread': True}},
        {'project_path': '/work/Other', 'availability': 'available',
         'active_workers': 1},
    ]
    commitments = {'/work/ToFu': [
        {'state': 'open', 'title': 'Ship 1.2', 'dueAt': 1, 'slips': 2, 'wake': {}},
    ]}
    questions = [{'question': 'Restart now?', 'blocking': True,
                  'createdAt': 1795610000000, 'default': 'wait',
                  'coordinatorId': 'coordinator-9'}]
    _install_sources(monkeypatch, questions=questions, projects=projects,
                     commitments=commitments)
    now = datetime(2026, 11, 25, 21, 0)

    zh, _ = assemble_digest(7, language='zh', now=now)
    en, _ = assemble_digest(7, language='en', now=now)

    assert '待你决定：1' in zh and '来自 coordinator-9' in zh and '默认：wait' in zh
    assert 'Decisions waiting: 1' in en and 'from coordinator-9' in en
    assert '逾期承诺：1' in zh and '“Ship 1.2”（ToFu）' in zh and '已延期 2 次' in zh
    assert 'Overdue commitments: 1' in en and '"Ship 1.2" (ToFu)' in en and 'moved 2×' in en
    assert '已确认交付：1' in zh and 'Release 1.2（ToFu）' in zh
    assert 'Verified deliveries: 1' in en and 'Release 1.2 (ToFu)' in en
    assert '有活动但未汇报：Other' in zh
    assert 'Active but silent: Other' in en


def test_digest_fault_group_names_every_affected_conversation(monkeypatch):
    from lib.router.proactive.digest import assemble_digest

    distribution = {'coordinator-a': 6, 'coordinator-b': 3,
                    'coordinator-c': 1, 'coordinator-d': 1}
    signals = []
    for conversation, count in distribution.items():
        for index in range(count):
            signals.append({
                'createdAt': 1795600000000 + len(signals) * 60000,
                'error': {'kind': 'worker_lost',
                          'detail': 'Task made no progress for 1846 seconds and was terminated as wedged.'},
                'source': 'turn', 'state': 'open',
                'subject': {'conversationId': conversation, 'role': 'worker',
                            'projectPath': '/work/ToFu'},
            })
    _install_sources(monkeypatch, signals=signals)
    text, counts = assemble_digest(7, language='en', now=datetime(2026, 11, 25, 21, 0))

    assert counts['faults'] == 11
    assert 'Open faults: 11' in text
    assert '· 11×' in text
    for conversation, count in distribution.items():
        assert f'{conversation} (Worker) ×{count}' in text
    assert 'projects: ToFu' in text
    assert 'worker_lost' not in text
    assert 'Task made no progress' not in text


def test_digest_stays_silent_when_nothing_needs_the_owner(monkeypatch):
    from lib.router.proactive.digest import assemble_digest

    _install_sources(monkeypatch)
    assert assemble_digest(7, language='en', now=datetime(2026, 11, 25, 21, 0)) == (None, {})


def test_digest_copy_covers_every_ui_language():
    from lib.http_transport.ui_languages import UI_LANGUAGES
    from lib.router.proactive.digest_messages import messages

    assert set(UI_LANGUAGES) == {'zh', 'en', 'ja', 'ko', 'fr', 'de', 'ru'}
    reference = set(messages(UI_LANGUAGES[0]))
    for code in UI_LANGUAGES:
        assert set(messages(code)) == reference
