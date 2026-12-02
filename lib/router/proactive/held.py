"""Quiet-hours hold: relays that arrive at night do not wake the Router (Rust cutover)."""
from __future__ import annotations

from datetime import datetime, timedelta
import hashlib
import time
import uuid

from lib.channels._rust_bridge import call as _rust
from lib.identity import require_user_id
from lib.log import get_logger
from lib.storage.errors import StorageError

logger = get_logger(__name__)

NAMESPACE = 'router.proactive.held.v1'
DEFAULT_QUIET_START = '00:00'
DEFAULT_QUIET_END = '08:00'


def quiet_hours_active(now=None, *, start=DEFAULT_QUIET_START, end=DEFAULT_QUIET_END):
    """Whether ``now`` is inside quiet hours [start, end)."""
    now = now or datetime.now()
    return bool(_rust('router.misc.held.quiet_hours_active', {
        'hour': now.hour, 'minute': now.minute, 'start': start, 'end': end,
    })['active'])


def quiet_end(now=None, *, end=DEFAULT_QUIET_END):
    """The next quiet-end datetime at or after ``now``."""
    now = now or datetime.now()
    end_h, end_m = map(int, end.split(':'))
    target = now.replace(hour=end_h, minute=end_m, second=0, microsecond=0)
    if target <= now:
        target += timedelta(days=1)
    return target


def _client(client=None):
    if client is None:
        from lib.storage import get_storage_client
        client = get_storage_client
    return client


def _key(owner, kind, identity):
    digest = hashlib.sha256(f'{kind}:{identity}'.encode()).hexdigest()[:32]
    return f'{owner}:{digest}'


def hold_relay(owner, kind, identity, payload, *, client=None):
    owner = require_user_id(owner, context='quiet-hours hold')
    client = _client(client)
    key = _key(owner, kind, identity)
    value = {
        'owner': owner, 'kind': kind, 'identity': identity,
        'payload': payload, 'heldAt': int(time.time() * 1000),
    }
    try:
        existing = client().query('record.get', {'namespace': NAMESPACE, 'key': key})
        if existing is not None:
            return existing['value'], False
        client(write=True).command('record.put', {
            'namespace': NAMESPACE, 'key': key, 'value': value, 'expected_version': 0,
        }, 'held-relay:' + uuid.uuid4().hex)
        return value, True
    except StorageError as error:
        if error.code != 'database_conflict':
            raise
        return value, False


def held_relays(owner, *, client=None):
    owner = require_user_id(owner, context='quiet-hours hold')
    client = _client(client)
    prefix = f'{owner}:'
    rows = []
    after = ''
    while True:
        page = client().query('record.list', {
            'namespace': NAMESPACE, 'prefix': prefix, 'after_key': after, 'limit': 1000})
        if not isinstance(page, list):
            break
        for row in page:
            if isinstance(row, dict) and isinstance(row.get('value'), dict):
                rows.append(row['value'])
        if len(page) < 1000:
            break
        after = page[-1]['key']
    rows.sort(key=lambda row: row.get('heldAt', 0))
    return rows


def release_held(owner, *, client=None, dispatch=None, now=None):
    owner = require_user_id(owner, context='quiet-hours release')
    client = _client(client)
    rows = held_relays(owner, client=client)
    if not rows:
        return 0, 'Nothing held.'
    for row in rows:
        key = _key(owner, row['kind'], row['identity'])
        try:
            client(write=True).command('record.delete', {
                'namespace': NAMESPACE, 'key': key, 'expected_version': 1,
            }, 'held-release:' + uuid.uuid4().hex)
        except StorageError:
            pass
    rendered = _rust('router.misc.held.render_release', {'owner': owner, 'rows': rows})
    from lib.router.relay import _command_chat
    from lib.channels.outbox import enqueue
    command_chat = _command_chat(owner, client)
    if command_chat:
        try:
            enqueue(owner, command_chat, rendered['owner_message'],
                    idempotency_key=rendered['outbox_key'],
                    origin={'initiator': 'system', 'kind': 'quiet_release'},
                    authority='owner', store=None)
        except Exception:
            logger.warning('[QuietRelease] outbox enqueue failed; the Router notice follows',
                           exc_info=True)
    from lib.turn_initiation import INITIATOR_PROACTIVE, stamp_initiator
    from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn
    from lib.router.binding import global_router
    router = global_router(owner, create=False, client=client)
    if router['availability'] == 'available':
        message = stamp_initiator({'role': 'user', 'content': rendered['router_notice']}, INITIATOR_PROACTIVE)
        if dispatch is None:
            dispatch = dispatch_scheduled_turn
        dispatch(router['conversationId'], message, {}, user_id=owner,
                 command_id=rendered['command_id'], log_prefix='[QuietRelease]', inject_mode='steer')
    return rendered['count'], rendered['summary']


__all__ = ['NAMESPACE', 'hold_relay', 'held_relays', 'release_held',
           'quiet_hours_active', 'quiet_end']
