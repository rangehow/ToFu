"""Desktop-agent bridge — in-process command queue + result formatting."""

import asyncio
import json
import os as _os
from pathlib import Path
import threading
import time
import uuid

from lib.desktop_wire import limit, protocol_version
from lib.log import get_logger
from serverctl_pkg._rust_bridge import call as _rust_call, sanitize_json

logger = get_logger(__name__)

CANCEL_OBSERVATION_SECONDS = 0.25


def _relay():
    from lib.desktop.bridge_relay import selected_relay
    return selected_relay()


def _relay_unavailable(verb, exc):
    logger.warning('[Desktop] bridge owner unreachable for %s: %s', verb, exc)


command_queue: dict = {}
command_queue_lock = threading.Lock()
_async_waiters: list = []
_async_waiters_lock = threading.Lock()


def _wake_async_waiters(command) -> None:
    with _async_waiters_lock:
        waiters = list(_async_waiters)
    for w in waiters:
        if w.get('user_id') != command.get('user_id'):
            continue
        if command.get('target_agent_id') and w.get('agent_id') != command['target_agent_id']:
            continue
        loop, event = w.get('loop'), w.get('event')
        if loop is None or event is None:
            continue
        try:
            loop.call_soon_threadsafe(event.set)
        except RuntimeError as e:
            logger.debug('[Desktop] async waiter wake skipped (loop closed): %s', e)


_last_poll = [0.0]
_agents: dict = {}
_streams: dict = {}

_CONNECTED_WINDOW_S = json.loads(
    (Path(__file__).resolve().parents[2] / 'contracts/device_routing_v1.schema.json')
    .read_text(encoding='utf-8'))['x-liveness-window-seconds']
_COMMAND_TTL_S = limit('replay_retention_seconds')
try:
    POLL_WAIT_TIMEOUT = float(_os.environ.get('TOFU_DESKTOP_POLL_WAIT', '8'))
except (ValueError, TypeError) as _e:
    logger.debug('[Desktop] bad TOFU_DESKTOP_POLL_WAIT %r (%s) — using 8.0s default',
                 _os.environ.get('TOFU_DESKTOP_POLL_WAIT'), _e)
    POLL_WAIT_TIMEOUT = 8.0


def last_poll_time() -> float:
    return _last_poll[0]


def record_poll() -> None:
    _last_poll[0] = time.time()


def is_desktop_agent_connected() -> bool:
    relay = _relay()
    if relay is not None:
        from lib.desktop.bridge_relay import RelayUnavailable
        try:
            return bool(relay.call('connected', {}))
        except RelayUnavailable as exc:
            _relay_unavailable('connected', exc)
            return False
    return time.time() - _last_poll[0] < _CONNECTED_WINDOW_S


def _agents_liveness_snap():
    return {
        aid: {
            'user_id': a.get('user_id', ''),
            'last_seen': a.get('last_seen', 0),
            'active_command_ids': list(a.get('active_command_ids') or ()),
            'protocol_version': a.get('protocol_version'),
            'name': a.get('name', ''),
            'key_id': a.get('key_id', ''),
            'connection_epoch': a.get('connection_epoch'),
            'lost_epoch': a.get('lost_epoch'),
        }
        for aid, a in _agents.items()
    }


def _cmd_meta_snap(cmd, include_params=False):
    out = {
        'id': cmd['id'],
        'type': cmd['type'],
        'user_id': cmd.get('user_id', ''),
        'claimed_agent_id': cmd.get('claimed_agent_id'),
        'target_agent_id': cmd.get('target_agent_id'),
        'created_at': cmd.get('created_at', 0),
        'ttl': cmd.get('ttl'),
        'event_set': cmd['event'].is_set(),
        'stream_limits': cmd.get('stream_limits'),
        'stream_error': cmd.get('stream_error'),
        'fire_and_forget': bool(cmd.get('fire_and_forget')),
        'caller_detached': bool(cmd.get('caller_detached')),
        'delivery_acknowledged': bool(cmd.get('delivery_acknowledged')),
        'replay_expires_at': cmd.get('replay_expires_at'),
    }
    if include_params:
        out['params'] = cmd.get('params') or {}
    return out


def _sweep_streams_locked(now):
    if not _streams:
        return
    plan = _rust_call('desktop_bridge_sweep_streams_plan', {
        'now': now,
        'connected_window_s': _CONNECTED_WINDOW_S,
        'command_ttl_s': _COMMAND_TTL_S,
        'streams': {cid: {'updated_at': e['updated_at']} for cid, e in _streams.items()},
        'commands': {cid: _cmd_meta_snap(c) for cid, c in command_queue.items()},
        'agents': _agents_liveness_snap(),
    }, sanitize=True)
    for cid in plan['stale_ids']:
        _streams.pop(cid, None)


def _command_active_locked(command, now):
    if not command:
        return False
    agent = _agents.get(command.get('claimed_agent_id')) or {}
    return (agent.get('user_id') == command.get('user_id')
            and now - agent.get('last_seen', 0) < _CONNECTED_WINDOW_S
            and command['id'] in (agent.get('active_command_ids') or set()))


def command_active(cmd_id, now) -> bool:
    relay = _relay()
    if relay is not None:
        from lib.desktop.bridge_relay import RelayUnavailable
        try:
            return bool(relay.call('command_active', {'cmd_id': str(cmd_id), 'now': float(now)}))
        except RelayUnavailable as exc:
            _relay_unavailable('command_active', exc)
            return False
    with command_queue_lock:
        return _command_active_locked(command_queue.get(cmd_id), now)


def _command_owned_by_poller(cmd, agent_id: str, user_id: str) -> bool:
    if not isinstance(cmd, dict):
        return False
    if (cmd.get('user_id') or '') != user_id:
        return False
    return bool(agent_id) and (cmd.get('claimed_agent_id') or '') == agent_id


def _sanitize_stream_frames(frames):
    out = []
    for f in frames or []:
        if not isinstance(f, dict):
            continue
        item = dict(f)
        data = item.get('data')
        if isinstance(data, str):
            try:
                data.encode('utf-8')
            except UnicodeError:
                item['data'] = ''
                item['_invalid_utf8'] = True
        out.append(sanitize_json(item, nonjson_as_null=False))
    return out


def resolve_streams(frames, *, agent_id: str, user_id: str) -> int:
    now = time.time()
    clean_frames = _sanitize_stream_frames(frames)
    with command_queue_lock:
        streams_snap = {
            cid: {
                'updated_at': e['updated_at'],
                'consumed_seq': e.get('consumed_seq', 0),
                'bytes': e.get('bytes', 0),
                'done': bool(e.get('done')),
                'done_seq': e.get('done_seq'),
                'chunk_seqs': list(e['chunks'].keys()),
            }
            for cid, e in _streams.items()
        }
        plan = _rust_call('desktop_bridge_resolve_streams_plan', {
            'frames': clean_frames, 'agent_id': agent_id, 'user_id': user_id,
            'now': now, 'connected_window_s': _CONNECTED_WINDOW_S,
            'command_ttl_s': _COMMAND_TTL_S, 'streams': streams_snap,
            'commands': {cid: _cmd_meta_snap(c) for cid, c in command_queue.items()},
            'agents': _agents_liveness_snap(),
        }, sanitize=True)
        for cid in plan['stale_ids']:
            _streams.pop(cid, None)
        for cid in plan['unowned_ids']:
            logger.warning('[Desktop] rejected stream frame for unowned command %s from agent %s',
                           cid[:8], agent_id[:8])
        for cid in plan['stream_errors']:
            cmd = command_queue.get(cid)
            if cmd:
                cmd['stream_error'] = cmd['error'] = 'Desktop stream exceeds its transfer bounds'
                cmd['event'].set()
        for cid, mut in plan['mutations'].items():
            entry = _streams.setdefault(
                cid, {'chunks': {}, 'done': False, 'updated_at': now, 'consumed_seq': 0, 'bytes': 0})
            entry['updated_at'] = mut['updated_at']
            entry['bytes'] = mut['bytes']
            for seq, kind, data in mut['new_chunks']:
                entry['chunks'][seq] = (kind, data)
            if mut['done']:
                entry['done'] = True
            if mut['done_seq'] is not None:
                entry['done_seq'] = mut['done_seq']
        return plan['count']


def get_frames(cmd_id, since_seq=0):
    relay = _relay()
    if relay is not None:
        from lib.desktop.bridge_relay import RelayUnavailable
        try:
            got = relay.call('frames', {'cmd_id': str(cmd_id), 'since_seq': int(since_seq)})
        except RelayUnavailable as exc:
            _relay_unavailable('frames', exc)
            return None
        return None if got is None else ([tuple(frame) for frame in got[0]], got[1])
    now = time.time()
    with command_queue_lock:
        _sweep_streams_locked(now)
        entry = _streams.get(cmd_id)
        if entry is None:
            return None
        ordered = sorted((s, v) for s, v in entry['chunks'].items() if s > since_seq)
        return ([(s, st, d) for s, (st, d) in ordered], entry['done'])


def get_command_stream(cmd_id, since_seq=0):
    got = get_frames(cmd_id, since_seq)
    if got is None:
        return None
    frames, done = got
    return _rust_call('desktop_bridge_reassemble_stream', {
        'frames': [list(f) for f in frames], 'done': bool(done),
    })


def _system_facts(value):
    return _rust_call('desktop_bridge_system_facts', {
        'value': sanitize_json(value, nonjson_as_null=False),
    })


def _merge_manifest_frame(agent_id: str, meta: dict, prev: dict, now: float) -> tuple[dict | None, bool]:
    raw_manifest = meta.get('manifest')
    raw_delta = meta.get('manifest_delta')
    prev_manifest = prev.get('manifest')
    if raw_manifest is None and raw_delta is None:
        return prev_manifest, False
    from lib.desktop import fabric
    if not fabric.available():
        return prev_manifest, False
    if isinstance(raw_manifest, dict):
        try:
            validated = fabric.apply_manifest(raw_manifest)
            if (validated.get('node') or {}).get('id') == agent_id:
                return validated, False
        except fabric.FabricError as exc:
            logger.warning('[Desktop] rejected manifest from %s: %s', agent_id[:8], exc)
            return prev_manifest, False
    if isinstance(raw_delta, dict):
        if not isinstance(prev_manifest, dict):
            return None, True
        try:
            outcome = fabric.apply_delta(prev_manifest, raw_delta, now=now)
            if outcome.get('status') == 'applied':
                return outcome.get('manifest'), False
            return prev_manifest, True
        except fabric.FabricError as exc:
            logger.warning('[Desktop] rejected manifest delta from %s: %s', agent_id[:8], exc)
            return prev_manifest, True
    return prev_manifest, False


def _sanitize_protocol_features(value) -> dict[str, int]:
    return _rust_call('desktop_bridge_sanitize_protocol_features', {
        'value': sanitize_json(value, nonjson_as_null=False),
    })


def register_agent(agent_id, meta=None, user_id='', key_id='') -> dict | None:
    meta = meta if isinstance(meta, dict) else {}
    now = time.time()
    with command_queue_lock:
        prev = dict(_agents.get(agent_id) or {})
    merged_manifest, resync_required = _merge_manifest_frame(agent_id, meta, prev, now)
    with command_queue_lock:
        prev = _agents.get(agent_id) or {}
        now = time.time()
        owner = str(user_id or '')
        prev_json = {k: v for k, v in prev.items() if k != 'active_command_ids'}
        merged = _rust_call('desktop_bridge_register_agent_merge', {
            'agent_id': agent_id,
            'meta': sanitize_json(meta, nonjson_as_null=False),
            'prev': sanitize_json(prev_json, nonjson_as_null=False),
            'user_id': owner, 'key_id': str(key_id or ''),
            'now': now, 'connected_window_s': _CONNECTED_WINDOW_S,
            'merged_manifest': merged_manifest, 'resync_required': resync_required,
        })
        rec = merged['record']
        rec['active_command_ids'] = set(merged['active_command_ids'])
        _agents[agent_id] = rec
        for command_id in rec['active_command_ids']:
            command = command_queue.get(command_id)
            if (command and command.get('user_id') == owner
                    and command.get('claimed_agent_id') == agent_id):
                command['delivery_acknowledged'] = True
        _last_poll[0] = now
        connection = merged['connection']
        if merged['reconnected']:
            _liveness_wake_locked()
    if connection is not None:
        _notify_devices_changed(owner)
    return connection


def agent_needs_manifest_resync(agent_id: str, user_id: str = '') -> bool:
    with command_queue_lock:
        agent = _agents.get(agent_id)
        if not agent or (user_id and agent.get('user_id') != str(user_id)):
            return False
        return bool(agent.get('manifest_resync_required'))


def _public_agent(agent):
    return {key: value for key, value in agent.items()
            if key not in ('active_command_ids', 'execution_slots', 'protocol_version',
                           'connection_epoch', 'connected_at', 'lost_epoch')}


def online_agents() -> list:
    relay = _relay()
    if relay is not None:
        from lib.desktop.bridge_relay import RelayUnavailable
        try:
            return relay.call('online_agents', {})
        except RelayUnavailable as exc:
            _relay_unavailable('online_agents', exc)
            return []
    now = time.time()
    with command_queue_lock:
        return [_public_agent(a) for a in _agents.values()
                if now - a['last_seen'] < _CONNECTED_WINDOW_S]


def list_agents(user_id=None) -> list:
    relay = _relay()
    if relay is not None:
        return relay.call('list_agents', {'user_id': None if user_id is None else str(user_id)})
    now = time.time()
    with command_queue_lock:
        out = [dict(_public_agent(a), online=(now - a['last_seen']) < _CONNECTED_WINDOW_S)
               for a in _agents.values()]
    if user_id is not None:
        out = [a for a in out if (a.get('user_id') or '') == (user_id or '')]
    return out


def online_connection(agent_id, user_id) -> dict | None:
    relay = _relay()
    if relay is not None:
        from lib.desktop.bridge_relay import RelayUnavailable
        try:
            return relay.call('online_connection', {'agent_id': str(agent_id),
                                                    'user_id': str(user_id or '')})
        except RelayUnavailable as exc:
            _relay_unavailable('online_connection', exc)
            return None
    now = time.time()
    with command_queue_lock:
        agent = _agents.get(agent_id)
        if (not agent or agent['user_id'] != str(user_id or '')
                or now - agent['last_seen'] >= _CONNECTED_WINDOW_S):
            return None
        return {'agent_id': agent_id, 'user_id': agent['user_id'], 'name': agent['name'],
                'connection_epoch': agent['connection_epoch'],
                'connected_at': agent['connected_at']}


def _online_ids_locked(user_id=None) -> set:
    now = time.time()
    return {aid for aid, a in _agents.items()
            if now - a['last_seen'] < _CONNECTED_WINDOW_S
            and (user_id is None or (a.get('user_id') or '') == (user_id or ''))}


def _deliverable(cmd, agent_id, online_ids, poller_user='') -> bool:
    if (cmd.get('user_id') or '') != (poller_user or ''):
        return False
    claimed = cmd.get('claimed_agent_id')
    if claimed:
        return claimed == agent_id
    target = cmd.get('target_agent_id')
    if target:
        return target == agent_id
    return len(online_ids) == 1 and agent_id in online_ids


def device_summary(agent) -> str:
    return _rust_call('desktop_bridge_device_summary', {'agent': agent}, sanitize=True)


def _devices_listing(agents) -> str:
    return _rust_call('desktop_bridge_devices_listing', {'agents': list(agents)}, sanitize=True)


def match_devices(agents, selector: str) -> list:
    return _rust_call('desktop_bridge_match_devices', {
        'agents': list(agents), 'selector': selector,
    }, sanitize=True)


def resolve_device_target(selector: str, user_id) -> tuple[dict | None, str | None]:
    from lib.desktop.bridge_relay import RelayUnavailable
    try:
        agents = list_agents(user_id=str(user_id or ''))
    except RelayUnavailable as exc:
        return None, str(exc)
    res = _rust_call('desktop_bridge_resolve_device_target', {
        'selector': selector, 'agents': agents,
    }, sanitize=True)
    return res['agent'], res['error']


def _addressing_enqueue_error(target_agent_id, user_id=''):
    return _rust_call('desktop_bridge_addressing_enqueue_error', {
        'target_agent_id': target_agent_id, 'user_id': str(user_id or ''),
        'online_agents': online_agents(),
    }, sanitize=True)


def _tier_enqueue_error(cmd_type, params, target_agent_id, user_id=''):
    user_id = str(user_id or '')
    online = [a for a in online_agents() if (a.get('user_id') or '') == user_id]
    agent = next((a for a in online if a['agent_id'] == target_agent_id), None) \
        if target_agent_id else (online[0] if len(online) == 1 else None)
    if agent is None:
        return None
    return _permission_refusal(cmd_type, params, agent, user_id)


def _permission_refusal(cmd_type, params, agent, user_id):
    from lib.desktop import device_policy
    home = device_policy.home_tiers(user_id, agent['agent_id'])
    return _rust_call('desktop_bridge_permission_refusal', {
        'cmd_type': cmd_type, 'params': params or {}, 'agent': agent, 'home_tiers': home,
    }, sanitize=True)


def _home_tiers_for(cmd, agent_id):
    from lib.desktop import device_policy
    return device_policy.home_tiers(cmd.get('user_id') or '', agent_id)


def disconnect_credential(key_id, user_id) -> list:
    key_id, user_id = str(key_id or ''), str(user_id or '')
    if not key_id:
        return []
    with command_queue_lock:
        plan = _rust_call('desktop_bridge_disconnect_credential_plan', {
            'key_id': key_id, 'user_id': user_id,
            'agents': _agents_liveness_snap(),
            'commands': [_cmd_meta_snap(c) for c in command_queue.values()],
        }, sanitize=True)
        removed = plan['removed_agents']
        for aid in removed:
            _agents.pop(aid, None)
        for cid in plan['settled_commands']:
            cmd = command_queue.get(cid)
            if cmd and not cmd['event'].is_set():
                cmd['error'] = 'device credential revoked; the device was disconnected'
                cmd['event'].set()
    if removed:
        logger.info('[Desktop] revoked credential %s disconnected %d device(s)', key_id, len(removed))
    return removed


def settle_lost_claims(agent_id, user_id, active_command_ids) -> list:
    agent_id, user_id = str(agent_id or ''), str(user_id or '')
    with command_queue_lock:
        plan = _rust_call('desktop_bridge_settle_lost_claims_plan', {
            'agent_id': agent_id, 'user_id': user_id,
            'active_command_ids': list(active_command_ids or ()),
            'commands': [_cmd_meta_snap(c) for c in command_queue.values()],
        }, sanitize=True)
        settled = plan['settled_commands']
        for cid in settled:
            cmd = command_queue.get(cid)
            if cmd and not cmd['event'].is_set():
                cmd['error'] = ('the device restarted while running this command; its outcome '
                                'is unknown and it was not run again')
                cmd['event'].set()
    if settled:
        logger.info('[Desktop] device %s restarted: settled %d lost command(s)', agent_id, len(settled))
    return settled


def _device_wait_scope(cmd):
    from contextlib import nullcontext
    from lib.project_mod.tool_admission import cancellation as current
    control = current()
    task = control.task if control is not None else None
    if not isinstance(task, dict):
        return nullcontext()
    from lib.tasks_pkg.explained_wait import device_wait
    return device_wait(task, cmd)


def send_desktop_command(cmd_type, params=None, timeout=None, target_agent_id=None,
                         user_id='', cmd_id=None, ttl=None, cancellation=None):
    _rust_call('desktop_bridge_validate_timeout', {
        'timeout': sanitize_json(timeout, nonjson_as_null=False),
    })
    if cancellation is not None and cancellation.is_set():
        return None, 'Desktop command cancelled before dispatch'
    relay = _relay()
    if relay is not None:
        return _send_via_relay(relay, cmd_type, params, timeout, target_agent_id,
                               user_id, cmd_id, ttl, cancellation)
    attached = _attach_existing(cmd_id, cmd_type, target_agent_id, user_id)
    if isinstance(attached, str):
        return None, attached
    if attached is not None:
        cmd, event = attached, attached['event']
    else:
        err = (_addressing_enqueue_error(target_agent_id, user_id=user_id)
               or _tier_enqueue_error(cmd_type, params, target_agent_id, user_id=user_id))
        if err:
            logger.warning('[Desktop] refusing %s: %s', cmd_type, err)
            return None, err
        cmd_id = cmd_id or str(uuid.uuid4())
        event = threading.Event()
        cmd = {
            'id': cmd_id, 'type': cmd_type, 'params': params or {},
            'created_at': time.time(), 'event': event, 'result': None, 'error': None,
            'user_id': str(user_id or ''),
        }
        if target_agent_id:
            cmd['target_agent_id'] = target_agent_id
        if ttl:
            cmd['ttl'] = float(ttl)
        enqueued_new = False
        with command_queue_lock:
            existing = command_queue.get(cmd_id)
            if existing is not None:
                res = _rust_call('desktop_bridge_attach_existing_check', {
                    'cmd': _cmd_meta_snap(existing), 'cmd_type': cmd_type,
                    'target_agent_id': target_agent_id, 'user_id': str(user_id or ''),
                })
                if not res['ok']:
                    return None, res['error']
                existing.pop('caller_detached', None)
                cmd, event = existing, existing['event']
            else:
                command_queue[cmd_id] = cmd
                enqueued_new = True
        if enqueued_new:
            _wake_async_waiters(cmd)

    deadline = time.monotonic() + timeout if timeout is not None else None
    cancelled = False
    with _device_wait_scope(cmd):
        while not event.is_set():
            if cancellation is not None and cancellation.is_set():
                cancelled = True
                break
            remaining = None if deadline is None else deadline - time.monotonic()
            if remaining is not None and remaining <= 0:
                break
            interval = remaining
            if cancellation is not None:
                interval = (CANCEL_OBSERVATION_SECONDS if remaining is None
                            else min(CANCEL_OBSERVATION_SECONDS, remaining))
            event.wait(timeout=interval)

    with command_queue_lock:
        cmd = command_queue.get(cmd_id, cmd)
        if not event.is_set() and cmd.get('claimed_agent_id'):
            cmd['caller_detached'] = True
        else:
            command_queue.pop(cmd_id, None)

    if not event.is_set():
        if cancelled:
            return None, 'Desktop command cancelled; remote completion is unconfirmed'
        return None, 'Desktop agent timeout — is the agent running?'
    return cmd.get('result'), cmd.get('error')


def _attach_existing(cmd_id, cmd_type, target_agent_id, user_id):
    if not cmd_id:
        return None
    with command_queue_lock:
        cmd = command_queue.get(cmd_id)
        if cmd is None:
            return None
        res = _rust_call('desktop_bridge_attach_existing_check', {
            'cmd': _cmd_meta_snap(cmd), 'cmd_type': cmd_type,
            'target_agent_id': target_agent_id, 'user_id': str(user_id or ''),
        })
        if not res['ok']:
            return res['error']
        cmd.pop('caller_detached', None)
        return cmd


_liveness_condition = threading.Condition(command_queue_lock)
_liveness_thread = [None]


def _liveness_wake_locked() -> None:
    thread = _liveness_thread[0]
    if thread is None or not thread.is_alive():
        thread = threading.Thread(target=_liveness_loop, name='desktop-liveness', daemon=True)
        _liveness_thread[0] = thread
        thread.start()
    _liveness_condition.notify_all()


def _expire_lost_agents_locked(now) -> list:
    if not _agents:
        return []
    plan = _rust_call('desktop_bridge_expire_lost_agents_plan', {
        'now': now, 'connected_window_s': _CONNECTED_WINDOW_S,
        'agents': _agents_liveness_snap(),
        'commands': [_cmd_meta_snap(c) for c in command_queue.values()],
    }, sanitize=True)
    for item in plan['lost_agents']:
        aid = item['agent_id']
        if aid in _agents:
            _agents[aid]['lost_epoch'] = item['connection_epoch']
            logger.info('[Desktop] device %s lost; its unsettled commands were settled', aid[:8])
    for sc in plan['settled_commands']:
        cmd = command_queue.get(sc['id'])
        if cmd and not cmd['event'].is_set():
            cmd['error'] = sc['error']
            cmd['device_lost'] = True
            cmd['event'].set()
            if sc['pop']:
                command_queue.pop(sc['id'], None)
    return plan['owners']


def _liveness_loop() -> None:
    while True:
        with command_queue_lock:
            owners = _expire_lost_agents_locked(time.time())
        for owner in dict.fromkeys(owners):
            _notify_devices_changed(owner)
        with command_queue_lock:
            now = time.time()
            deadlines = [agent['last_seen'] + _CONNECTED_WINDOW_S for agent in _agents.values()
                         if agent.get('lost_epoch') != agent.get('connection_epoch')]
            if not deadlines:
                _liveness_condition.wait()
            else:
                remaining = min(deadlines) - now
                if remaining > 0:
                    _liveness_condition.wait(timeout=remaining)


def _notify_devices_changed(owner) -> None:
    from lib.desktop.device_policy import notify_devices_changed
    notify_devices_changed(owner)


def _send_via_relay(relay, cmd_type, params, timeout, target_agent_id, user_id, cmd_id,
                    ttl, cancellation):
    from lib.desktop.bridge_relay import RelayUnavailable, is_cancelled
    cmd_id = cmd_id or str(uuid.uuid4())
    try:
        with _device_wait_scope({'id': cmd_id, 'type': cmd_type}):
            outcome = relay.call('send_command', {
                'cmd_type': cmd_type, 'params': params or {}, 'timeout': timeout,
                'target_agent_id': target_agent_id, 'user_id': str(user_id or ''),
                'cmd_id': cmd_id, 'ttl': ttl,
            }, wait_seconds=timeout, cancel_event=cancellation)
    except RelayUnavailable as exc:
        return None, str(exc)
    if is_cancelled(outcome):
        return None, 'Desktop command cancelled; remote completion is unconfirmed'
    return outcome[0], outcome[1]


def enqueue_desktop_command(cmd_type, params=None, target_agent_id=None,
                            user_id='', cmd_id=None, ttl=None, stream_limits=None,
                            fire_and_forget=False):
    relay = _relay()
    if relay is not None:
        from lib.desktop.bridge_relay import RelayUnavailable
        try:
            got = relay.call('enqueue_command', {
                'cmd_type': cmd_type, 'params': params or {},
                'target_agent_id': target_agent_id, 'user_id': str(user_id or ''),
                'cmd_id': cmd_id, 'ttl': ttl, 'stream_limits': stream_limits,
                'fire_and_forget': bool(fire_and_forget)})
        except RelayUnavailable as exc:
            return None, str(exc)
        return got[0], got[1]
    err = (_addressing_enqueue_error(target_agent_id, user_id=user_id)
           or _tier_enqueue_error(cmd_type, params, target_agent_id, user_id=user_id))
    if err:
        logger.warning('[Desktop] refusing %s: %s', cmd_type, err)
        return None, err
    if stream_limits is not None:
        lim_err = _rust_call('desktop_bridge_validate_stream_limits', {
            'stream_limits': sanitize_json(stream_limits, nonjson_as_null=False),
        })
        if lim_err:
            return None, lim_err
    cmd_id = cmd_id or str(uuid.uuid4())
    cmd = {
        'id': cmd_id, 'type': cmd_type, 'params': params or {},
        'created_at': time.time(), 'event': threading.Event(),
        'result': None, 'error': None, 'user_id': str(user_id or ''),
    }
    if target_agent_id:
        cmd['target_agent_id'] = target_agent_id
    if ttl:
        cmd['ttl'] = float(ttl)
    if stream_limits is not None:
        cmd['stream_limits'] = dict(stream_limits)
    if fire_and_forget:
        cmd['fire_and_forget'] = True
    with command_queue_lock:
        command_queue[cmd_id] = cmd
    _wake_async_waiters(cmd)
    return cmd_id, None


def consume_desktop_command(cmd_id, *, target_agent_id, user_id):
    relay = _relay()
    if relay is not None:
        from lib.desktop.bridge_relay import RelayUnavailable
        try:
            got = relay.call('consume_command', {'cmd_id': str(cmd_id),
                                                 'target_agent_id': target_agent_id,
                                                 'user_id': str(user_id)})
        except RelayUnavailable as exc:
            _relay_unavailable('consume_command', exc)
            return None
        if got is not None:
            got['frames'] = [tuple(frame) for frame in got['frames']]
        return got
    with command_queue_lock:
        cmd = command_queue.get(cmd_id)
        if (not cmd or cmd.get('target_agent_id') != target_agent_id
                or cmd.get('user_id') != str(user_id) or not cmd.get('stream_limits')):
            return None
        stream = _streams.get(cmd_id)
        stream_payload = None
        if stream is not None:
            stream_payload = {
                'consumed_seq': stream['consumed_seq'],
                'bytes': stream['bytes'],
                'done_seq': stream.get('done_seq'),
                'chunks': {str(k): [v[0], v[1]] for k, v in stream['chunks'].items()},
            }
        res = _rust_call('desktop_bridge_consume_command', {'stream': stream_payload})
        if stream is not None:
            for seq in res['popped_seqs']:
                stream['chunks'].pop(seq, None)
            stream['bytes'] = res['bytes']
            stream['consumed_seq'] = res['consumed_seq']
        return {
            'frames': [tuple(f) for f in res['frames']],
            'stream_done': res['stream_done'],
            'settled': cmd['event'].is_set(),
            'result': cmd.get('result'),
            'error': cmd.get('stream_error') or cmd.get('error'),
        }


def release_desktop_command(cmd_id, *, target_agent_id, user_id):
    relay = _relay()
    if relay is not None:
        from lib.desktop.bridge_relay import RelayUnavailable
        try:
            return bool(relay.call('release_command', {'cmd_id': str(cmd_id),
                                                       'target_agent_id': target_agent_id,
                                                       'user_id': str(user_id)}))
        except RelayUnavailable as exc:
            _relay_unavailable('release_command', exc)
            return False
    with command_queue_lock:
        cmd = command_queue.get(cmd_id)
        if (not cmd or cmd.get('target_agent_id') != target_agent_id
                or cmd.get('user_id') != str(user_id)):
            return False
        command_queue.pop(cmd_id, None)
        _streams.pop(cmd_id, None)
        return bool(cmd.get('claimed_agent_id'))


def resolve_results(results, *, agent_id: str, user_id: str) -> int:
    resolved = 0
    for r in results or []:
        cmd_id = r.get('id', '')
        if not cmd_id:
            continue
        with command_queue_lock:
            cmd = command_queue.get(cmd_id)
            if _command_owned_by_poller(cmd, agent_id, user_id):
                if cmd['event'].is_set():
                    continue
                cmd['result'] = r.get('result')
                cmd['error'] = r.get('error')
                cmd['event'].set()
                if cmd.get('caller_detached'):
                    command_queue.pop(cmd_id, None)
                resolved += 1
            elif cmd is not None:
                logger.warning('[Desktop] rejected result for unowned command %s from agent %s',
                               cmd_id[:8], agent_id[:8])
    return resolved


def take_pending_commands(*, agent_id: str, user_id: str) -> list:
    from lib.desktop import device_policy
    home = device_policy.home_tiers(user_id, agent_id)
    now = time.time()
    with command_queue_lock:
        plan = _rust_call('desktop_bridge_take_pending_plan', {
            'agent_id': agent_id, 'user_id': user_id, 'home_tiers': home,
            'now': now, 'connected_window_s': _CONNECTED_WINDOW_S,
            'command_ttl_s': _COMMAND_TTL_S,
            'command_batch_limit': limit('command_batch'),
            'protocol_version': protocol_version(),
            'agents': _agents_liveness_snap(),
            'commands': [_cmd_meta_snap(c, include_params=True) for c in command_queue.values()],
        }, sanitize=True)
        for item in plan['expired']:
            cmd = command_queue.get(item['id'])
            if cmd and not cmd['event'].is_set():
                cmd['error'] = 'Command expired (stale cleanup)'
                cmd['event'].set()
                if item['pop']:
                    command_queue.pop(item['id'], None)
        for item in plan['withdrawn']:
            cmd = command_queue.get(item['id'])
            if cmd and not cmd['event'].is_set():
                cmd['error'] = item['error']
                cmd['event'].set()
                if item['pop']:
                    command_queue.pop(item['id'], None)
        for item in plan['claimed']:
            cmd = command_queue.get(item['id'])
            if cmd:
                cmd['claimed_agent_id'] = agent_id
                if item['replay_expires_at'] is not None:
                    cmd.setdefault('replay_expires_at', item['replay_expires_at'])
                if item['pop_fire_and_forget']:
                    command_queue.pop(item['id'], None)
        return plan['pending']


async def take_pending_commands_async(
    *, agent_id: str, user_id: str, timeout: float | None = None,
) -> list:
    if timeout is None:
        timeout = POLL_WAIT_TIMEOUT
    pending = take_pending_commands(agent_id=agent_id, user_id=user_id)
    if pending:
        return pending
    loop = asyncio.get_running_loop()
    event = asyncio.Event()
    waiter = {'loop': loop, 'event': event, 'agent_id': agent_id, 'user_id': user_id}
    with _async_waiters_lock:
        _async_waiters.append(waiter)
    try:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            event.clear()
            pending = take_pending_commands(agent_id=agent_id, user_id=user_id)
            if pending:
                return pending
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            try:
                await asyncio.wait_for(event.wait(), timeout=min(remaining, 1.0))
            except asyncio.TimeoutError as e:
                logger.debug('[Desktop] async poll slice elapsed, re-checking queue: %s', e)
        return take_pending_commands(agent_id=agent_id, user_id=user_id)
    finally:
        with _async_waiters_lock:
            try:
                _async_waiters.remove(waiter)
            except ValueError as e:
                logger.debug('[Desktop] async waiter already deregistered: %s', e)


def pending_commands_count() -> int:
    with command_queue_lock:
        return sum(1 for c in command_queue.values() if not c['event'].is_set())


def _stringify_nonjson(v):
    if v is None or isinstance(v, (bool, int, float, str)):
        return v
    if isinstance(v, dict):
        return {str(k): _stringify_nonjson(val) for k, val in v.items()}
    if isinstance(v, list):
        return [_stringify_nonjson(item) for item in v]
    return str(v)


def format_desktop_result(cmd_type, result):
    return _rust_call('desktop_bridge_format_result', {
        'cmd_type': str(cmd_type or ''), 'result': _stringify_nonjson(result),
    }, sanitize=True)


__all__ = [
    'command_active', 'command_queue', 'command_queue_lock', 'consume_desktop_command',
    'device_summary', 'match_devices', 'resolve_device_target', 'release_desktop_command',
    'format_desktop_result', 'is_desktop_agent_connected', 'last_poll_time',
    'get_command_stream', 'list_agents', 'online_agents', 'pending_commands_count',
    'record_poll', 'register_agent', 'resolve_results', 'resolve_streams',
    'send_desktop_command', 'take_pending_commands', 'take_pending_commands_async',
]
