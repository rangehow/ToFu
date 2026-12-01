"""Endpoint contract for the owner UI-language mirror on the v4 surface.

The mirror is owner-scoped durable state. Its HTTP boundary must keep the
storage taxonomy visible: ``database_busy``/``database_unavailable``/
``database_timeout`` are RFC 7807 503s, a revision CAS conflict is 409, and a
body ``expectedOwnerId`` that differs from the authenticated principal is a
403 fence answered before storage is touched.
"""

from __future__ import annotations

import asyncio

import pytest
from quart import g

from lib.agent_core.storage_errors import StorageError
from lib.api_keys import AuthContext, local_admin_context
from lib.identity import PERSONAL_USER_ID
from tests.api.test_api_v4_contract import _bootstrap_app

pytestmark = pytest.mark.api

PATH = '/api/v4/users/me/ui-language'
OWNER = PERSONAL_USER_ID
PROBLEM_FIELDS = {'type', 'title', 'status', 'detail', 'instance', 'code', 'requestId'}
STORAGE_CODES = ('database_busy', 'database_unavailable', 'database_timeout')


class _MirrorStorage:
    """The ``record.get``/``record.put`` client the mirror module consumes."""

    def __init__(self, *, error=None, conflict=False):
        self.error = error
        self.conflict = conflict
        self.language = 'en'
        self.version = 1
        self.calls = []

    def query(self, operation, payload):
        self.calls.append(('query', operation))
        if self.error is not None:
            raise self.error
        return {'value': {'owner': payload['user_id'], 'language': self.language},
                'version': self.version}

    def command(self, operation, payload, idempotency_key):
        self.calls.append(('command', operation))
        if self.conflict:
            raise StorageError('database_conflict', 'UI language revision changed')
        self.version += 1
        self.language = payload['value']['language']
        return {'version': self.version}


def _context(owner=OWNER):
    if owner == PERSONAL_USER_ID:
        return local_admin_context()
    return AuthContext(key_id='session', name='session',
                       scopes=frozenset({'admin'}), owner_user_id=owner)


def _app(monkeypatch, storage, *, owner=OWNER):
    app = _bootstrap_app()
    context = _context(owner)

    @app.before_request
    async def _authenticate():
        g.auth_ctx = context

    monkeypatch.setattr('lib.storage.get_storage_client',
                        lambda write=False: storage)
    return app


def _call(app, method, *, json=None):
    async def run():
        response = await getattr(app.test_client(), method)(PATH, json=json)
        return (response.status_code,
                response.content_type.split(';')[0],
                await response.get_json())
    return asyncio.run(run())


def _body(method, *, owner=OWNER, language='en', revision=1):
    if method == 'get':
        return None
    body = {'expectedOwnerId': owner, 'language': language}
    if method == 'put':
        body['expectedRevision'] = revision
    return body


def test_get_returns_the_confirmed_mirror(monkeypatch):
    storage = _MirrorStorage()
    status, content_type, body = _call(_app(monkeypatch, storage), 'get')

    assert status == 200, body
    assert content_type == 'application/json'
    assert body['data'] == {'ownerId': OWNER, 'language': 'en', 'revision': 1}
    assert set(body) == {'data', 'meta'}
    assert storage.calls == [('query', 'record.get')]


@pytest.mark.parametrize('method', ['get', 'post', 'put'])
@pytest.mark.parametrize('code', STORAGE_CODES)
def test_storage_outage_is_a_503_problem(monkeypatch, method, code):
    storage = _MirrorStorage(error=StorageError(code, 'storage unavailable'))
    status, content_type, problem = _call(
        _app(monkeypatch, storage), method, json=_body(method))

    assert status == 503, problem
    assert content_type == 'application/problem+json'
    assert set(problem) == PROBLEM_FIELDS
    assert problem['status'] == 503
    assert problem['instance'] == PATH
    assert problem['code'] == 'service_unavailable'
    assert problem['type'] == 'urn:tofu:problem:service_unavailable'
    assert problem['title'] and problem['detail'] and problem['requestId']


def test_put_revision_conflict_is_a_409_problem(monkeypatch):
    storage = _MirrorStorage(conflict=True)
    status, content_type, problem = _call(
        _app(monkeypatch, storage), 'put', json=_body('put', language='zh'))

    assert status == 409, problem
    assert content_type == 'application/problem+json'
    assert set(problem) == PROBLEM_FIELDS
    assert problem['status'] == 409
    assert problem['instance'] == PATH
    assert problem['code'] == 'conflict'
    # The CAS read happened, and the refused write is the only command.
    assert storage.calls == [('query', 'record.get'), ('command', 'record.put')]


@pytest.mark.parametrize('method', ['post', 'put'])
def test_expected_owner_mismatch_is_403_without_storage(monkeypatch, method):
    storage = _MirrorStorage()
    app = _app(monkeypatch, storage)
    status, content_type, problem = _call(
        app, method, json=_body(method, owner=OWNER + 1))

    assert status == 403, problem
    assert content_type == 'application/problem+json'
    assert set(problem) == PROBLEM_FIELDS
    assert problem['status'] == 403
    assert problem['code'] == 'permission_denied'
    assert storage.calls == []
