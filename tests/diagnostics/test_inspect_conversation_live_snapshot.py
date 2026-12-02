"""The conversation inspector stays readable while the conversation is written.

``LiveConversation`` serves the v4 diagnostic wire with the native authority's
fences (packages/tofu-db/src/conversation_diagnostic.rs): Turn/chunk reads
require the current conversation revision, a source token binds one Turn's
source generation rather than the conversation revision, and a streaming text
tail refuses its Turn at an unchanged revision. With ``structural=True`` it is a
current engine instead, which serves that Turn's structural state with a
``liveText`` bound and a token text appends do not change. Its ``writer`` commits
writes between the inspector's requests, deterministically, the way a running
agent or swarm does.
"""
from __future__ import annotations

import base64
from collections import Counter
import hashlib
import json
from urllib.parse import parse_qs, urlsplit

import pytest

from debug import inspect_conversation as inspector
from tests.diagnostics.test_inspect_conversation_api import api_server

pytestmark = pytest.mark.unit

CONFLICT = {'status': 409, 'code': 'conflict', 'detail': 'database_conflict'}
CHUNK = 65536


class LiveConversation:
    def __init__(self, contents, *, revision=7, structural=False):
        self.revision = revision
        self.structural = structural
        self.turns = []
        for content in contents:
            self._add(content)
        self.history = {revision: self.contents()}
        self.served = Counter()
        self.requests = []
        self.writer = None

    def _add(self, content):
        index = len(self.turns)
        self.turns.append({'turnId': f'turn-{index}', 'ordinal': 2 * index + 1,
                           'projectionRevision': 1, 'content': content, 'tail': False})

    def contents(self):
        return [turn['content'] for turn in self.turns]

    def write(self, index=None, content=None, *, append=None):
        """Commit one write; every committed write advances the revision."""
        if index is not None:
            turn = self.turns[index]
            turn['content'] = content
            turn['projectionRevision'] += 1
        if append is not None:
            self._add(append)
        self.revision += 1
        self.history[self.revision] = self.contents()

    def source(self, index):
        turn = self.turns[index]
        raw = json.dumps({'content': turn['content']}, separators=(',', ':')).encode()
        identity = json.dumps([turn['turnId'], turn['ordinal'], turn['projectionRevision']])
        return raw, hashlib.sha256(identity.encode() + raw).hexdigest()

    def serve(self, request):
        path = urlsplit(request.path)
        if path.path.endswith('/compactions'):
            self.requests.append(('compactions', None, self.revision))
            return 200, {'compactions': [], 'count': 0}
        args = parse_qs(path.query)
        kind = args['kind'][0]
        index = int(args['index'][0]) if 'index' in args else None
        if self.writer is not None:
            self.writer(self, kind, index, args)
        self.requests.append((kind, index, self.revision))
        if kind == 'header':
            return 200, {'revision': self.revision, 'totalCount': len(self.turns), 'turnNative': True,
                         'document': {'metadata': {'id': 'conversation', 'rev': self.revision,
                                                   'title': 'live document', 'settings': {},
                                                   'msg_count': len(self.turns)}, 'messages': []}}
        if args['revision'] != [str(self.revision)]:
            return 409, CONFLICT
        if index >= len(self.turns):
            return 400, {'status': 400, 'code': 'invalid_request'}
        turn = self.turns[index]
        if turn['tail'] and not self.structural:
            return 409, CONFLICT
        raw, token = self.source(index)
        if kind == 'turn':
            descriptor = {'revision': self.revision, 'totalCount': len(self.turns), 'index': index,
                          'turn': {'turnId': turn['turnId'], 'conversationId': 'conversation',
                                   'laneId': 'main', 'actor': 'agent', 'ordinal': turn['ordinal'],
                                   'projectionRevision': turn['projectionRevision']},
                          'source': {'format': 'projection', 'totalBytes': len(raw), 'token': token},
                          'patches': []}
            if turn['tail']:
                # The structural source excludes the streamed text and its revisions.
                streamed = turn['tail']
                current = turn['projectionRevision'] + streamed['revisions']
                descriptor['turn']['projectionRevision'] = current
                descriptor['liveText'] = {
                    'structuralRevision': turn['projectionRevision'], 'projectionRevision': current,
                    'textBytes': len(streamed['text'].encode())}
            return 200, descriptor
        if args['source_token'] != [token]:
            return 409, CONFLICT
        offset, limit = int(args['offset'][0]), int(args['limit'][0])
        data = raw[offset:offset + limit]
        self.served[index] += len(data)
        end = offset + len(data)
        return 200, {'revision': self.revision, 'index': index, 'offset': offset,
                     'totalBytes': len(raw), 'sourceToken': token,
                     'nextOffset': end if end < len(raw) else None,
                     'data': base64.b64encode(data).decode()}


def every(period, write):
    """Commit ``write`` before every ``period``-th diagnostic request, forever."""
    seen = 0

    def writer(conversation, kind, index, args):
        nonlocal seen
        seen += 1
        if seen % period == 0:
            write(conversation, kind, index)
    return writer


def body(index, size=3 * CHUNK):
    return f'turn {index} ' + chr(0x4e00 + index) * (size // 3)


@pytest.fixture(autouse=True)
def _no_retry_pauses(monkeypatch):
    monkeypatch.setattr(inspector, 'SNAPSHOT_RETRY_DELAYS_S', (0, 0))


def _inspect(conversation, capsys, *extra):
    with api_server(conversation.serve) as url:
        code = inspector.main(['conversation', '--api-url', url, '--no-logs', *extra])
    return code, capsys.readouterr()


def _read(conversation, **options):
    with api_server(conversation.serve) as url:
        document, _ = inspector._load_api_document(
            inspector._DiagnosticAPI(url, None), 'conversation', full=True, **options)
    return document


def test_writes_interleaved_between_reads_still_yield_one_verified_revision(capsys):
    """Reproduction: an unrelated write lands before every 9th request, forever.

    A whole-conversation revision fence needs ~16 quiet requests and so can
    never finish. Fencing each read on its Turn's source token lets settled
    turns survive revision moves; a short re-verification window then proves
    one revision without re-downloading them.
    """
    conversation = LiveConversation([body(index) for index in range(3)])
    conversation.writer = every(9, lambda conversation, *_: conversation.write())
    code, output = _inspect(conversation, capsys)
    assert code == 0, output.err
    final = conversation.revision
    assert f'coverage: 3 read, 0 unread; revision {final};' in output.out
    assert f'rev:        {final}' in output.out
    assert 'BEST-EFFORT' not in output.out and not output.err
    for index in range(3):
        assert body(index)[:40] in output.out
        size = len(conversation.source(index)[0])
        # Each source is downloaded once; later passes add one-byte witnesses.
        assert size <= conversation.served[index] <= size + inspector.SNAPSHOT_PASSES


def test_running_final_turn_rewritten_between_reads_reports_its_snapshot_content():
    conversation = LiveConversation([body(index) for index in range(3)])
    rewrites = iter(range(2))

    def rewrite_final(conversation, kind, index, args):
        if kind == 'chunk' and index == 2 and args['offset'] != ['0'] and next(rewrites, None) is not None:
            conversation.write(2, body(2) + f' revision {conversation.revision + 1}')
    conversation.writer = rewrite_final
    document = _read(conversation)
    final = conversation.revision
    assert document['diagnostic_snapshot'] == 'consistent'
    assert document['diagnostic_revision'] == final
    assert [message['content'] for message in document['messages']] == conversation.history[final]
    descriptors = Counter(index for kind, index, _ in conversation.requests if kind == 'turn')
    # Settled turns are read once and later only witnessed; the final Turn is re-read.
    assert descriptors[0] == descriptors[1] == 1 and descriptors[2] >= 2
    for index in (0, 1):
        assert conversation.served[index] <= len(conversation.source(index)[0]) + inspector.SNAPSHOT_PASSES
    assert conversation.served[2] > len(conversation.source(2)[0])


def test_turn_appended_during_read_extends_the_verified_snapshot():
    conversation = LiveConversation([body(index) for index in range(3)])
    appended = False

    def append(conversation, kind, index, args):
        nonlocal appended
        if kind == 'chunk' and index == 1 and not appended:
            appended = True
            conversation.write(append='queued follow-up')
    conversation.writer = append
    document = _read(conversation)
    assert document['diagnostic_snapshot'] == 'consistent'
    assert document['diagnostic_total_count'] == 4
    assert document['diagnostic_message_indices'] == [0, 1, 2, 3]
    assert [message['content'] for message in document['messages']] == conversation.history[conversation.revision]


def test_writes_that_never_pause_give_a_labelled_best_effort_view(capsys):
    """A write before every 3rd request: single reads succeed, no window ever closes."""
    conversation = LiveConversation([body(index) for index in range(3)])
    conversation.writer = every(3, lambda conversation, *_: conversation.write())
    code, output = _inspect(conversation, capsys)
    assert code == 3, output.err
    assert 'BEST-EFFORT' in output.out
    assert 'not one snapshot' in output.out
    assert '; revision ' not in output.out.split('coverage:', 1)[1].split('\n', 1)[0]
    assert '[as of revision ' in output.out
    for index in range(3):
        assert body(index)[:40] in output.out


def test_best_effort_view_never_mixes_a_changed_turn_into_its_labelled_revision():
    """Each shown turn is exactly its content at the revision it is labelled with."""
    conversation = LiveConversation([body(index, 600) for index in range(3)])
    count = 0

    def churn(conversation, kind, index, args):
        nonlocal count
        count += 1
        if count % 3 == 0:
            target = count // 3 % 3
            conversation.write(target, body(target, 600) + f' @{conversation.revision + 1}')
    conversation.writer = churn
    document = _read(conversation)
    assert document['diagnostic_snapshot'] == 'best-effort'
    assert len(document['messages']) >= 2
    assert len(set(document['diagnostic_turn_revisions'])) > 1
    low, high = document['diagnostic_revision_bounds']
    assert low == min(document['diagnostic_turn_revisions']) and high == document['diagnostic_revision']
    for index, revision, message in zip(document['diagnostic_message_indices'],
                                        document['diagnostic_turn_revisions'],
                                        document['messages']):
        assert message['content'] == conversation.history[revision][index]


def test_final_turn_that_changes_on_every_read_is_live_with_its_last_complete_read(capsys):
    conversation = LiveConversation([body(0, 600), body(1, 600), body(2)])
    size = len(conversation.source(2)[0])
    first_read_done = False
    interrupted = set()

    def stream_final(conversation, kind, index, args):
        # After one complete read, the running final Turn gets a structural
        # write, then one in the middle of every later download of it.
        nonlocal first_read_done
        if not first_read_done:
            if conversation.served[2] >= size:
                first_read_done = True
                conversation.write(2, body(2) + f' @{conversation.revision + 1}')
            return
        downloading = args.get('source_token', [None])[0]
        if (kind == 'chunk' and index == 2 and args['offset'] == [str(2 * CHUNK)]
                and downloading not in interrupted):
            interrupted.add(downloading)
            conversation.write(2, body(2) + f' @{conversation.revision + 1}')
    conversation.writer = stream_final
    code, output = _inspect(conversation, capsys)
    assert code == 3, output.err
    assert 'LIVE: turn #3 is still being written' in output.out
    assert '--start-index 2 --max-turns 1' in output.out
    assert '[live, as of revision ' in output.out
    assert body(0, 600)[:20] in output.out and body(1, 600)[:20] in output.out


def test_streaming_final_turn_under_moving_headers_is_live_within_its_read_allowance(capsys):
    """Its tail refuses every read while an unrelated write lands after each probe.

    No two refusals share a header, so the two-observation rule never fires;
    the read allowance still bounds the work and classifies it live.
    """
    conversation = LiveConversation([body(0, 600), body(1, 600)])
    conversation.turns[1]['tail'] = True
    state = {'refused': False, 'probed': False}

    def move_after_each_probe(conversation, kind, index, args):
        if state['probed']:
            state['refused'] = state['probed'] = False
            conversation.write()
        elif state['refused'] and kind == 'header':
            state['probed'] = True
        elif kind == 'turn' and index == 1:
            state['refused'] = True
    conversation.writer = move_after_each_probe
    code, output = _inspect(conversation, capsys)
    assert code == 3, output.err
    assert '--- #2 [live]' in output.out
    assert 'LIVE: turn #2 is still being written; it changed or conflicted through every' in output.out
    assert f'coverage: 1 read, 1 unread; revision {conversation.revision};' in output.out
    refusals = sum(1 for kind, index, _ in conversation.requests if kind == 'turn' and index == 1)
    assert refusals <= 2 * inspector.SNAPSHOT_TURN_READS


def test_streaming_tail_without_any_complete_read_keeps_the_live_placeholder(capsys):
    conversation = LiveConversation([body(0, 600), body(1, 600)])
    conversation.turns[1]['tail'] = True
    code, output = _inspect(conversation, capsys)
    assert code == 3, output.err
    assert '--- #2 [live]' in output.out
    assert f'coverage: 1 read, 1 unread; revision {conversation.revision};' in output.out
    assert 'BEST-EFFORT' not in output.out


@pytest.mark.parametrize('running', [0, 1, 3])
def test_a_streaming_turn_is_live_wherever_it_sits_in_the_lane(running, capsys):
    """Owner report 2026-11-12: a Coordinator's report Turns are appended after
    its running Turn, so the streaming Turn is not the lane's last. Its read
    failed the whole inspection, and the re-read hint failed the same way.
    Position is not evidence: the same two refusals at one unchanged header
    classify it live, and every other Turn is verified at one revision."""
    conversation = LiveConversation([body(index, 600) for index in range(4)])
    conversation.turns[running]['tail'] = True
    code, output = _inspect(conversation, capsys)
    assert code == 3, output.err
    assert not output.err
    placeholder = output.out.index(f'--- #{running + 1} [live]')
    for index in set(range(4)) - {running}:
        assert (output.out.index(body(index, 600)[:20]) < placeholder) == (index < running)
    assert f'LIVE: turn #{running + 1} is still being written' in output.out
    assert f'--start-index {running} --max-turns 1' in output.out
    assert f'coverage: 3 read, 1 unread; revision {conversation.revision};' in output.out
    assert 'BEST-EFFORT' not in output.out
    refusals = sum(1 for kind, index, _ in conversation.requests if kind == 'turn' and index == running)
    assert refusals == 2


def test_the_live_turn_re_read_succeeds_once_its_text_stream_ends(capsys):
    """While the text streams, the suggested re-read reports the Turn live
    instead of failing; its next tool call is a structural write that retires
    the tail, and the same command then reads it."""
    conversation = LiveConversation([body(0, 600), body(1, 600), 'report'])
    conversation.turns[1]['tail'] = True
    code, output = _inspect(conversation, capsys, '--start-index', '1', '--max-turns', '1')
    assert code == 3, output.err
    assert '--- #2 [live]' in output.out and not output.err
    assert 'once that text stream ends' in output.out
    conversation.turns[1]['tail'] = False
    conversation.write(1, body(1, 600) + ' then a tool call')
    code, output = _inspect(conversation, capsys, '--start-index', '1', '--max-turns', '1')
    assert code == 0, output.err
    assert 'then a tool call' in output.out
    assert 'LIVE:' not in output.out and '[live' not in output.out


def test_the_live_turn_re_read_reports_it_while_the_conversation_keeps_moving(capsys):
    """A busy Coordinator commits other writes between the re-read's passes, so
    no window closes. A selection whose only Turn is live still reports it
    live, never "no selected turn could be read"."""
    conversation = LiveConversation([body(0, 600), body(1, 600), 'report'])
    conversation.turns[1]['tail'] = True

    def move_before_each_confirmation(conversation, kind, index, args):
        if kind == 'header' and conversation.requests and conversation.requests[-1][0] == 'compactions':
            conversation.write()
    conversation.writer = move_before_each_confirmation
    code, output = _inspect(conversation, capsys, '--start-index', '1', '--max-turns', '1')
    assert code == 3, output.err
    assert '--- #2 [live]' in output.out and not output.err
    assert 'LIVE: turn #2 is still being written' in output.out
    assert conversation.revision > 7


def test_every_live_turn_is_reported_with_its_reason(capsys):
    conversation = LiveConversation([body(index, 600) for index in range(4)])
    conversation.turns[1]['tail'] = conversation.turns[3]['tail'] = True
    document = _read(conversation)
    assert document['diagnostic_live_turns'] == [
        {'index': 1, 'reason': 'streaming'}, {'index': 3, 'reason': 'streaming'}]
    assert document['diagnostic_message_indices'] == [0, 2]
    assert document['diagnostic_snapshot'] == 'consistent'
    code, output = _inspect(conversation, capsys)
    assert code == 3, output.err
    for number in (2, 4):
        assert f'--- #{number} [live]' in output.out
        assert f'LIVE: turn #{number} is still being written' in output.out


STREAMED = ' streamed😀'


@pytest.mark.parametrize('running', [0, 1, 3])
def test_a_streaming_turn_is_shown_as_of_its_last_structural_write(running, capsys):
    """An engine that serves liveText answers a streaming Turn with its structural
    state instead of refusing it, wherever it sits: its tool rounds are readable
    mid-stream, the text streamed since is bounded and named as omitted, and the
    rest is still one verified revision."""
    conversation = LiveConversation([body(index, 600) for index in range(4)], structural=True)
    conversation.turns[running]['tail'] = {'revisions': 2, 'text': STREAMED}
    code, output = _inspect(conversation, capsys)
    assert code == 3, output.err
    assert not output.err
    header = next(line for line in output.out.splitlines()
                  if line.startswith(f'--- #{running + 1} ['))
    assert header.endswith('[live; text streamed after projection revision 1 not shown]')
    for index in range(4):
        assert body(index, 600)[:20] in output.out
    assert STREAMED.strip() not in output.out
    assert (f'LIVE: turn #{running + 1} is still being written; shown as of its last structural '
            'write (projection revision 1), without the text streamed since (at least '
            f'{len(STREAMED.encode())} byte(s) in 2 revision(s)).') in output.out
    assert f'--start-index {running} --max-turns 1' in output.out
    assert f'coverage: 4 read, 0 unread; revision {conversation.revision};' in output.out
    assert 'BEST-EFFORT' not in output.out
    assert sum(1 for kind, index, _ in conversation.requests
               if kind == 'turn' and index == running) == 1


def test_text_streamed_during_the_download_never_restarts_it():
    """Every append rewrites only the streaming Turn's tail, never its structural
    source token, so a multi-chunk download continues through the stream."""
    conversation = LiveConversation([body(0, 600), body(1), 'report'], structural=True)
    conversation.turns[1]['tail'] = {'revisions': 1, 'text': 'a'}

    def stream(conversation, kind, index, args):
        if kind == 'chunk' and index == 1:
            streamed = conversation.turns[1]['tail']
            conversation.turns[1]['tail'] = {'revisions': streamed['revisions'] + 1,
                                              'text': streamed['text'] + 'b'}
    conversation.writer = stream
    document = _read(conversation)
    assert document['diagnostic_snapshot'] == 'consistent'
    assert document['messages'][1]['content'] == body(1)
    assert conversation.served[1] == len(conversation.source(1)[0])
    assert conversation.turns[1]['tail']['revisions'] > 3
    assert document['diagnostic_live_turns'] == [{
        'index': 1, 'reason': 'streaming',
        'structuralRevision': 1, 'projectionRevision': 2, 'textBytes': 1}]


class SQLAuthorityConversation:
    """The SQL authority's real ``conversation.diagnostic`` behind the v4 wire.

    Reads run in a query-only SQLite transaction like the Sidecar; ``writer``
    commits real SQL writes on the same database between the inspector's reads.
    Storage conflicts map to the typed v4 problem the application route emits.
    """

    def __init__(self, tmp_path, contents):
        import sqlite3
        import threading
        from tests.support.rust_sql_authority import (
            dump_json_doc,
            init_sqlite_db,
            rust_sql_authority,
        )
        self._root = tmp_path / 'diagnostic-authority'
        self._db_path = self._root / 'data' / 'tofu.db'
        init_sqlite_db(self._db_path)
        self.dump = dump_json_doc
        self.connection = sqlite3.connect(self._db_path, isolation_level=None,
                                          check_same_thread=False)
        self.connection.row_factory = sqlite3.Row
        self.connection.execute('PRAGMA busy_timeout=5000')
        self.lock = threading.Lock()
        self.connection.execute(
            'INSERT INTO storage_conversations (id,user_id,title,created_at_ms,updated_at_ms,'
            'msg_count,rev,settings_json,messages_json) VALUES (?,?,?,?,?,?,?,?,?)',
            ('conversation', 1, 'SQL authority', 100, 100, len(contents), 7,
             self.dump({}), self.dump([])))
        for index, content in enumerate(contents):
            self.connection.execute(
                'INSERT INTO storage_conversation_turns (turn_id,conversation_id,user_id,'
                'presentation_id,lane_id,ordinal,actor,status,current_attempt_id,projection_json,'
                'projection_revision,created_at,updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)',
                (f'turn-{index}', 'conversation', 1, f'presentation-{index}', 'main', 2 * index + 1,
                 'assistant', 'completed', f'attempt-{index}', self.dump({'content': content}),
                 1, 100, 100))
        self._ctx = rust_sql_authority(self._root)
        self._supervisor = self._ctx.__enter__()
        self.served = Counter()
        self.writer = None

    def close(self):
        try:
            self._ctx.__exit__(None, None, None)
        finally:
            self.connection.close()

    def revision(self):
        return self.connection.execute(
            "SELECT rev FROM storage_conversations WHERE id='conversation'"
        ).fetchone()['rev']

    def content(self, index):
        row = self.connection.execute(
            'SELECT projection_json FROM storage_conversation_turns WHERE turn_id=?',
            (f'turn-{index}',),
        ).fetchone()
        return json.loads(bytes(row['projection_json']) if not isinstance(row['projection_json'], str)
                          else row['projection_json'])['content']

    def write(self, index=None, content=None):
        if index is not None:
            self.connection.execute(
                'UPDATE storage_conversation_turns SET projection_json=?, '
                'projection_revision=projection_revision+1, updated_at=updated_at+1 WHERE turn_id=?',
                (self.dump({'content': content}), f'turn-{index}'))
        self.connection.execute("UPDATE storage_conversations SET rev=rev+1, updated_at_ms=updated_at_ms+1 "
                                "WHERE id='conversation'")

    def _query(self, payload):
        return self._supervisor.client.query('conversation.diagnostic', payload)

    def serve(self, request):
        from lib.conversations.diagnostic import diagnostic_payload
        from lib.storage.errors import StorageError
        path = urlsplit(request.path)
        if path.path.endswith('/compactions'):
            return 200, {'compactions': [], 'count': 0}
        args = {key: values[0] for key, values in parse_qs(path.query).items()}
        options = {key: int(value) if key in ('revision', 'index', 'offset', 'limit') else value
                   for key, value in args.items()}
        with self.lock:
            if self.writer is not None:
                self.writer(self, options)
            try:
                result = self._query(diagnostic_payload('conversation', user_id=1, **options))
            except StorageError as exc:
                if exc.code != 'database_conflict':
                    raise
                return 409, CONFLICT
        if result is None:
            return 404, {'status': 404, 'code': 'diagnostic_conversation_not_found'}
        if options['kind'] == 'chunk':
            self.served[options['index']] += len(base64.b64decode(result['data']))
        return 200, result


def test_real_sql_authority_stays_readable_while_writes_land_between_reads(tmp_path, capsys):
    """Unrelated writes before every 5th of the first 40 requests; the final
    Turn is rewritten in the middle of its first two downloads."""
    authority = SQLAuthorityConversation(tmp_path, [body(0), body(1), body(2)])
    requests = final_chunks = 0

    def interleave(authority, options):
        nonlocal requests, final_chunks
        requests += 1
        if options['kind'] == 'chunk' and options['index'] == 2:
            final_chunks += 1
            if final_chunks in (2, 6):
                authority.write(2, body(2) + f' rewrite {final_chunks}')
                return
        if requests <= 40 and requests % 5 == 0:
            authority.write()
    authority.writer = interleave
    try:
        with api_server(authority.serve) as url:
            code = inspector.main(['conversation', '--api-url', url, '--no-logs', '--raw'])
        output = capsys.readouterr()
        assert code == 0, output.err
        final = authority.revision()
        assert f'coverage: 3 read, 0 unread; revision {final};' in output.out
        messages = json.loads(output.out.split('== Transcript ==', 1)[1].split('\n', 1)[1].split('\n  coverage:')[0])
        assert [message['content'] for message in messages] == [authority.content(index) for index in range(3)]
        assert ' rewrite ' in authority.content(2)
        # Revision-independent SQL tokens: settled turns are downloaded exactly once.
        for index in (0, 1):
            size = len(authority.dump({'content': body(index)}))
            assert size <= authority.served[index] <= size + inspector.SNAPSHOT_PASSES
    finally:
        authority.close()
