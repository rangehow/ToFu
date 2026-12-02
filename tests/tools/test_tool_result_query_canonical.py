"""Canonical query authority tests against an isolated Rust SQL authority."""
import json
import sqlite3
from uuid import uuid4

import pytest

from lib.tool_results.tool_result_query_contract import MEDIA_TYPE
from tests.support.rust_sql_authority import rust_sql_authority

pytestmark = pytest.mark.unit
WINDOW = 65536


class _RustStore:
    def __init__(self, root):
        self.root = root
        self._ctx = rust_sql_authority(root)
        self._supervisor = self._ctx.__enter__()
        self.client = self._supervisor.client

    def put(self, payload):
        return self.client.command('tool_result_artifact.put', payload, f'put-{uuid4().hex}')

    def read(self, payload):
        return self.client.query('tool_result_artifact.read', payload)

    def search(self, payload):
        return self.client.query('tool_result_artifact.search', payload)

    def count_rows(self) -> int:
        with sqlite3.connect(self.root / 'data' / 'tofu.db') as conn:
            return int(conn.execute('SELECT COUNT(*) FROM tool_result_artifacts').fetchone()[0])

    def close(self):
        self._ctx.__exit__(None, None, None)


@pytest.fixture
def store(tmp_path):
    s = _RustStore(tmp_path / 'authority')
    try:
        yield s
    finally:
        s.close()


def save(s, text, owner=1, media='text/plain', expires=1000):
    return s.put(dict(user_id=owner, content=text, media_type=media,
                      created_at_ms=1, expires_at_ms=expires))['artifactRef']


def args(ref, **kw):
    return dict(user_id=1, artifact_ref=ref, now_ms=2, **kw)


def manifest(s, parts, children=(), **kw):
    return save(s, json.dumps(dict(
        resultId=str(uuid4()), executionStatus='success',
        sourceCoverage='complete', retentionCoverage='complete',
        parts=parts, children=list(children))), media=MEDIA_TYPE, **kw)


def test_exact_unicode_ranges_and_restart_cursor(tmp_path):
    root = tmp_path / 'restart-authority'
    text = 'ß中🙂é\n' * 12
    first_store = _RustStore(root)
    try:
        ref = save(first_store, text)
        page = first_store.read(args(ref, limit=7))
        token = page['nextCursor']
        output = page['content']
    finally:
        first_store.close()
    restarted = _RustStore(root)
    try:
        while token:
            page = restarted.read(args(ref, cursor=token, limit=7))
            output += page['content']
            token = page['nextCursor']
    finally:
        restarted.close()
    assert output.encode() == text.encode()


def test_unicode_adjacent_and_cursor_scope(store):
    ref = save(store, 'ßSSsss 中中')
    page = store.search(args(ref, query='ss', limit=1))
    assert page['items'][0]['offset'] == 0
    token = page['nextCursor']
    assert store.search(args(ref, query='ss', cursor=token, limit=20))['items'][0]['offset'] == 1
    for payload, op in [
        (args(ref, query='xx', cursor=token), store.search),
        (args(ref, cursor=token), store.read),
        (args(ref, query='ss', cursor=token + 'x'), store.search),
        (args(ref, query='ss', cursor='2'), store.search),
    ]:
        with pytest.raises(Exception):
            op(payload)
    with pytest.raises(Exception):
        store.search({**args(ref, query='ss', cursor=token), 'user_id': 2})


def test_transparent_children_owner_checks_and_forged_markers(store):
    child = save(store, 'needle needle')
    secret = save(store, 'secret needle', owner=2)
    root = manifest(store, [{'kind': 'text', 'text': 'header'}], [
        {'name': 'tool', 'callId': 'one', 'artifactRef': child},
        {'name': 'tool', 'callId': 'two', 'artifactRef': secret},
    ])
    page = store.search(args(root, query='needle'))
    assert len(page['items']) == 2
    assert page['items'][0]['path'][0]['callId'] == 'one'
    assert page['coverage'] == 'incomplete'
    fake = save(store, json.dumps({'artifactRef': secret}))
    assert store.search(args(fake, query='secret'))['items'] == []
    assert store.read({**args(child), 'user_id': 2}) is None


def test_manifest_identity_selector_and_expiry(store):
    parts = [{'kind': 'json', 'text': '{ "a/b": {"~": [1,2]} }'}]
    first = manifest(store, parts)
    second = manifest(store, parts)
    assert first == second
    assert manifest(store, [{'kind': 'text', 'text': 'different'}]) != first
    assert store.read(args(first, selector='/a~1b/~0/1'))['content'] == '2'
    assert store.read(args(first))['content'] == parts[0]['text']
    assert store.read({**args(first), 'now_ms': 1000}) is None
    with pytest.raises(Exception):
        store.read(args('tool-result:forged'))


def test_expired_child_is_not_exhaustive_zero(store):
    child = save(store, 'gone', expires=2)
    root = manifest(store, [], [{'name': 'x', 'callId': 'expired', 'artifactRef': child}])
    result = store.search(args(root, query='gone'))
    assert result['items'] == [] and result['coverage'] == 'incomplete'


def test_depth_budget_is_explicit(store):
    root = save(store, 'needle')
    for _ in range(10):
        root = manifest(store, [], [dict(name='n' * 200, callId='c' * 200, artifactRef=root)])
    page = store.search(args(root, query='needle'))
    assert any(x['reason'] == 'depth_budget' for x in page['unavailable'])
    assert page['nextCursor'] is None


@pytest.mark.parametrize('change', [
    {'parts': {}}, {'children': 'bad'}, {'executionStatus': False},
    {'sourceCoverage': {}}, {'parts': [{'kind': 'json', 'text': '{'}]},
    {'parts': [{'kind': 'text', 'text': 'ok', 'unexpected': 1}]},
    {'parts': [{'kind': 'text', 'text': 'ok', 'sourceOrdinal': True}]},
    {'parts': [{'kind': 'text', 'text': 'x'}] * 129},
])
def test_manifest_validation_never_publishes_partial_success(store, change):
    value = dict(resultId=str(uuid4()), executionStatus='ok',
                 sourceCoverage='complete', retentionCoverage='complete',
                 parts=[], children=[])
    value.update(change)
    before = store.count_rows()
    with pytest.raises(Exception):
        save(store, json.dumps(value), media=MEDIA_TYPE)
    assert store.count_rows() == before


@pytest.mark.parametrize('query, tail', [('needle', 'needle' + 'x' * 3), ('sss', 'ssss')])
def test_window_overlap_neither_duplicates_nor_drops_matches(store, query, tail):
    text = 'x' * (WINDOW - len(tail)) + tail + 'needle' + 'ssss'
    ref = save(store, text)
    expected = [i for i in range(len(text)) if text.startswith(query, i)]
    for page_limit in (1, 20):
        cursor, found = 0, []
        for _ in range(30):
            page = store.search(args(ref, query=query, cursor=cursor, limit=page_limit))
            found.extend(row['offset'] for row in page['items'])
            cursor = page['nextCursor']
            if cursor is None:
                break
        else:
            pytest.fail('window boundary search did not finish')
        assert found == expected
