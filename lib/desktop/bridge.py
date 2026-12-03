"""Desktop-agent bridge — thin RPC facade over the Rust desktop state authority.

All bridge state (agent liveness, command queue and claims, result settlement,
output streams, last poll) lives in ``packages/tofu-desktop`` and is reached
through the persistent ``tofu-desktop-cli jsonl`` daemon. This module keeps
only process-local wake notifications (threading/asyncio events) and the
relay selection; it never keeps a second command map or a Python fallback.
"""

from __future__ import annotations

import asyncio
import json
import os as _os
from pathlib import Path
import threading
import time
import uuid

from lib.log import get_logger
from serverctl_pkg._rust_bridge import sanitize_json
from lib.desktop._rust_bridge import call as _rust_call

logger = get_logger(__name__)

CANCEL_OBSERVATION_SECONDS = 0.25

_REPO_ROOT = Path(__file__).resolve().parents[2]
_CONNECTED_WINDOW_S = json.loads(
    (_REPO_ROOT / 'contracts/device_routing_v1.schema.json')
    .read_text(encoding='utf-8'))['x-liveness-window-seconds']
_COMMAND_TTL_S = json.loads(
    (_REPO_ROOT / 'contracts/desktop_bridge_v3.schema.json')
    .read_text(encoding='utf-8'))['x-resource-limits']['replay_retention_seconds']
try:
    POLL_WAIT_TIMEOUT = float(_os.environ.get('TOFU_DESKTOP_POLL_WAIT', '8'))
except (ValueError, TypeError) as _e:
    logger.debug('[Desktop] bad TOFU_DESKTOP_POLL_WAIT %r (%s) — using 8.0s default',
                 _os.environ.get('TOFU_DESKTOP_POLL_WAIT'), _e)
    POLL_WAIT_TIMEOUT = 8.0

_async_waiters: list = []
_async_waiters_lock = threading.Lock()
_command_waiters: dict[str, list[dict]] = {}
_command_waiters_lock = threading.Lock()


def _relay():
    from lib.desktop.bridge_relay import selected_relay
    return selected_relay()


def _relay_unavailable(verb, exc):
    logger.warning('[Desktop] bridge owner unreachable for %s: %s', verb, exc)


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


def _add_command_waiter(cmd_id):
    waiter = {'event': threading.Event(), 'outcome': None}
    with _command_waiters_lock:
        _command_waiters.setdefault(str(cmd_id), []).append(waiter)
    return waiter


def _remove_command_waiter(cmd_id, waiter):
    with _command_waiters_lock:
        waiters = _command_waiters.get(str(cmd_id))
        if waiters is None:
            return
        try:
            waiters.remove(waiter)
        except ValueError as e:
            logger.debug('[Desktop] command waiter already deregistered: %s', e)
        if not waiters:
            _command_waiters.pop(str(cmd_id), None)


def _wake_command_waiters(cmd_id, outcome=None):
    with _command_waiters_lock:
        waiters = list(_command_waiters.get(str(cmd_id)) or ())
    for waiter in waiters:
        waiter['outcome'] = outcome
        waiter['event'].set()


def command_waiter_count(cmd_id) -> int:
    """How many local senders are blocked on this command (diagnostics/tests)."""
    with _command_waiters_lock:
        return sum(1 for waiter in _command_waiters.get(str(cmd_id)) or ()
                   if waiter.get('waiting'))


def _settled_outcome(item):
    if not isinstance(item, dict):
        return None
    return {'id': item.get('id'), 'result': item.get('result'),
            'error': item.get('error')}


# ── Time, presence and raw state inspection ─────────────────────────────

def last_poll_time() -> float:
    return float(_rust_call('desktop.time.last_poll'))


def record_poll() -> None:
    _rust_call('desktop.time.record_poll', {'now': time.time()})


def is_desktop_agent_connected() -> bool:
    relay = _relay()
    if relay is not None:
        from lib.desktop.bridge_relay import RelayUnavailable
        try:
            return bool(relay.call('connected', {}))
        except RelayUnavailable as exc:
            _relay_unavailable('connected', exc)
            return False
    return bool(_rust_call('desktop.time.connected', {'now': time.time()}))


def agent_snapshot(agent_id) -> dict | None:
    """The Rust-owned agent record (diagnostics/tests), or None."""
    record = _rust_call('desktop.agent.get', {'agent_id': str(agent_id)})
    return None if record is None else record


def command_snapshot(cmd_id) -> dict | None:
    """The Rust-owned command snapshot (diagnostics/tests), or None."""
    record = _rust_call('desktop.command.get',
                        {'cmd_id': str(cmd_id), 'include_params': True})
    return None if record is None else record


def stream_snapshot(cmd_id) -> dict | None:
    """The Rust-owned output-stream snapshot (diagnostics/tests), or None."""
    record = _rust_call('desktop.stream.snapshot', {'cmd_id': str(cmd_id)})
    return None if record is None else record


def reset_state() -> None:
    """Clear all in-memory bridge state (process restart / test isolation)."""
    _rust_call('desktop.state.reset')
    with _async_waiters_lock:
        _async_waiters.clear()
    with _command_waiters_lock:
        waiters = [waiter for group in _command_waiters.values() for waiter in group]
        _command_waiters.clear()
    for waiter in waiters:
        waiter['event'].set()
    _liveness_wake()


def clear_agents() -> None:
    """Clear the in-memory device registry (process restart simulation)."""
    _rust_call('desktop.state.clear_agents')
    _liveness_wake()


# ── Streams, results and settlement ──────────────────────────────────────

def command_active(cmd_id, now) -> bool:
    relay = _relay()
    if relay is not None:
        from lib.desktop.bridge_relay import RelayUnavailable
        try:
            return bool(relay.call('command_active', {'cmd_id': str(cmd_id),
                                                      'now': float(now)}))
        except RelayUnavailable as exc:
            _relay_unavailable('command_active', exc)
            return False
    return bool(_rust_call('desktop.command.active',
                           {'cmd_id': str(cmd_id), 'now': float(now)}))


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
    clean_frames = _sanitize_stream_frames(frames)
    plan = _rust_call('desktop.command.resolve_streams', {
        'frames': clean_frames, 'agent_id': agent_id, 'user_id': user_id,
        'now': time.time(),
    })
    for cid in plan.get('unowned_ids') or ():
        logger.warning('[Desktop] rejected stream frame for unowned command %s '
                       'from agent %s', str(cid)[:8], agent_id[:8])
    for item in plan.get('settled') or ():
        _wake_command_waiters(item['id'], _settled_outcome(item))
    return int(plan.get('count') or 0)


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
    got = _rust_call('desktop.stream.frames', {
        'cmd_id': str(cmd_id), 'since_seq': int(since_seq), 'now': time.time(),
    })
    if got is None:
        return None
    return ([tuple(frame) for frame in got[0]], bool(got[1]))


def get_command_stream(cmd_id, since_seq=0):
    got = get_frames(cmd_id, since_seq)
    if got is None:
        return None
    frames, done = got
    return _rust_call('desktop.stream.reassemble', {
        'frames': [list(f) for f in frames], 'done': bool(done),
    })


def _system_facts(value):
    return _rust_call('desktop.system.facts', {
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
    return _rust_call('desktop.protocol_features.sanitize', {
        'value': sanitize_json(value, nonjson_as_null=False),
    })


# ── Agent registry ───────────────────────────────────────────────────────

def register_agent(agent_id, meta=None, user_id='', key_id='') -> dict | None:
    meta = meta if isinstance(meta, dict) else {}
    now = time.time()
    prev = agent_snapshot(agent_id) or {}
    merged_manifest, resync_required = _merge_manifest_frame(agent_id, meta, prev, now)
    owner = str(user_id or '')
    connection = _rust_call('desktop.agent.register', {
        'agent_id': agent_id,
        'meta': sanitize_json(meta, nonjson_as_null=False),
        'user_id': owner, 'key_id': str(key_id or ''),
        'now': time.time(),
        'merged_manifest': sanitize_json(merged_manifest, nonjson_as_null=False),
        'resync_required': bool(resync_required),
    })
    _liveness_wake()
    if connection is not None:
        _notify_devices_changed(owner)
    return connection


def agent_needs_manifest_resync(agent_id: str, user_id: str = '') -> bool:
    return bool(_rust_call('desktop.agent.needs_manifest_resync', {
        'agent_id': agent_id, 'user_id': str(user_id or ''),
    }))


def online_agents() -> list:
    relay = _relay()
    if relay is not None:
        from lib.desktop.bridge_relay import RelayUnavailable
        try:
            return relay.call('online_agents', {})
        except RelayUnavailable as exc:
            _relay_unavailable('online_agents', exc)
            return []
    return list(_rust_call('desktop.agent.online', {'now': time.time()}))


def list_agents(user_id=None) -> list:
    relay = _relay()
    if relay is not None:
        return relay.call('list_agents', {'user_id': None if user_id is None else str(user_id)})
    return list(_rust_call('desktop.agent.list', {
        'now': time.time(),
        'user_id': None if user_id is None else str(user_id),
    }))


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
    record = _rust_call('desktop.agent.online_connection', {
        'agent_id': str(agent_id), 'user_id': str(user_id or ''), 'now': time.time(),
    })
    return None if record is None else record


def device_summary(agent) -> str:
    return _rust_call('desktop.device.summary', {'agent': agent})


def _devices_listing(agents) -> str:
    return _rust_call('desktop.device.listing', {'agents': list(agents)})


def match_devices(agents, selector: str) -> list:
    return _rust_call('desktop.device.match', {
        'agents': list(agents), 'selector': selector,
    })


def resolve_device_target(selector: str, user_id) -> tuple[dict | None, str | None]:
    from lib.desktop.bridge_relay import RelayUnavailable
    try:
        agents = list_agents(user_id=str(user_id or ''))
    except RelayUnavailable as exc:
        return None, str(exc)
    res = _rust_call('desktop.device.resolve', {
        'selector': selector, 'agents': agents,
    })
    return res['agent'], res['error']


def _addressing_enqueue_error(target_agent_id, user_id=''):
    return _rust_call('desktop.command.addressing_error', {
        'target_agent_id': target_agent_id, 'user_id': str(user_id or ''),
        'now': time.time(),
    })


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
    return _rust_call('desktop.device.permission_refusal', {
        'cmd_type': cmd_type, 'params': params or {}, 'agent': agent, 'home_tiers': home,
    })


def disconnect_credential(key_id, user_id) -> list:
    key_id, user_id = str(key_id or ''), str(user_id or '')
    if not key_id:
        return []
    plan = _rust_call('desktop.credential.disconnect', {
        'key_id': key_id, 'user_id': user_id,
    })
    removed = list(plan.get('removed_agents') or ())
    for item in plan.get('settled') or ():
        _wake_command_waiters(item['id'], _settled_outcome(item))
    if removed:
        logger.info('[Desktop] revoked credential %s disconnected %d device(s)',
                    key_id, len(removed))
    return removed


def settle_lost_claims(agent_id, user_id, active_command_ids) -> list:
    agent_id, user_id = str(agent_id or ''), str(user_id or '')
    plan = _rust_call('desktop.agent.settle_lost_claims', {
        'agent_id': agent_id, 'user_id': user_id,
        'active_command_ids': list(active_command_ids or ()),
    })
    settled = [item['id'] for item in plan.get('settled') or ()]
    for item in plan.get('settled') or ():
        _wake_command_waiters(item['id'], _settled_outcome(item))
    if settled:
        logger.info('[Desktop] device %s restarted: settled %d lost command(s)',
                    agent_id, len(settled))
    return settled


# ── Send / enqueue / consume / release ──────────────────────────────────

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
    _rust_call('desktop.validate.timeout', {'timeout': sanitize_json(timeout, nonjson_as_null=False)})
    if cancellation is not None and cancellation.is_set():
        return None, 'Desktop command cancelled before dispatch'
    relay = _relay()
    if relay is not None:
        return _send_via_relay(relay, cmd_type, params, timeout, target_agent_id,
                               user_id, cmd_id, ttl, cancellation)
    cmd_id = str(cmd_id or uuid.uuid4())
    waiter = _add_command_waiter(cmd_id)
    try:
        attached = _attach_existing(cmd_id, cmd_type, target_agent_id, user_id)
        if isinstance(attached, str):
            return None, attached
        if attached is not None:
            snapshot = attached
        else:
            err = (_addressing_enqueue_error(target_agent_id, user_id=user_id)
                   or _tier_enqueue_error(cmd_type, params, target_agent_id, user_id=user_id))
            if err:
                logger.warning('[Desktop] refusing %s: %s', cmd_type, err)
                return None, err
            _rust_call('desktop.command.enqueue', {
                'cmd_id': cmd_id, 'cmd_type': cmd_type,
                'params': sanitize_json(params or {}, nonjson_as_null=False),
                'target_agent_id': target_agent_id,
                'user_id': str(user_id or ''),
                'now': time.time(),
                'ttl': ttl,
            })
            _wake_async_waiters({'user_id': str(user_id or ''),
                                 'target_agent_id': target_agent_id})
            snapshot = command_snapshot(cmd_id) or {}

        if snapshot.get('settled'):
            final = _rust_call('desktop.command.retire', {'cmd_id': cmd_id}) or snapshot
            return final.get('result'), final.get('error')

        deadline = time.monotonic() + timeout if timeout is not None else None
        cancelled = False
        with _device_wait_scope(snapshot):
            waiter['waiting'] = True
            while not waiter['event'].is_set():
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
                waiter['event'].wait(timeout=interval)

        if waiter['event'].is_set():
            final = _rust_call('desktop.command.retire', {'cmd_id': cmd_id})
            if final is None:
                final = waiter.get('outcome') or snapshot
            return final.get('result'), final.get('error')

        final = command_snapshot(cmd_id) or {}
        if final.get('claimed_agent_id'):
            _rust_call('desktop.command.detach', {'cmd_id': cmd_id})
        else:
            _rust_call('desktop.command.retire', {'cmd_id': cmd_id})
        if cancelled:
            return None, 'Desktop command cancelled; remote completion is unconfirmed'
        return None, 'Desktop agent timeout — is the agent running?'
    finally:
        waiter['waiting'] = False
        _remove_command_waiter(cmd_id, waiter)


def _attach_existing(cmd_id, cmd_type, target_agent_id, user_id):
    if not cmd_id:
        return None
    res = _rust_call('desktop.command.attach', {
        'cmd_id': str(cmd_id), 'cmd_type': cmd_type,
        'target_agent_id': target_agent_id, 'user_id': str(user_id or ''),
    })
    if res.get('missing'):
        return None
    if not res.get('ok'):
        return str(res.get('error') or 'Desktop command id is already used by another command')
    return res.get('command')


_liveness_condition = threading.Condition()
_liveness_thread = [None]


def _liveness_wake() -> None:
    with _liveness_condition:
        thread = _liveness_thread[0]
        if thread is None or not thread.is_alive():
            thread = threading.Thread(target=_liveness_loop, name='desktop-liveness', daemon=True)
            _liveness_thread[0] = thread
            thread.start()
        _liveness_condition.notify_all()


def sweep_lost_agents() -> list:
    plan = _rust_call('desktop.agent.sweep_liveness', {'now': time.time()})
    for item in plan.get('lost_agents') or ():
        logger.info('[Desktop] device %s lost; its unsettled commands were settled',
                    str(item.get('agent_id'))[:8])
    for item in plan.get('settled') or ():
        _wake_command_waiters(item['id'], _settled_outcome(item))
    return list(plan.get('owners') or ())


def _liveness_loop() -> None:
    while True:
        try:
            owners = sweep_lost_agents()
        except Exception as exc:  # daemon restart/transient error: retry on next wake
            logger.warning('[Desktop] liveness sweep failed: %s', exc)
            owners = []
        for owner in dict.fromkeys(owners):
            _notify_devices_changed(owner)
        try:
            deadline = _rust_call('desktop.agent.next_liveness_deadline',
                                  {'now': time.time()})
        except Exception as exc:
            logger.warning('[Desktop] liveness deadline lookup failed: %s', exc)
            deadline = None
        with _liveness_condition:
            if deadline is None:
                _liveness_condition.wait()
            else:
                remaining = float(deadline) - time.time()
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
        lim_err = _rust_call('desktop.validate.stream_limits', {
            'stream_limits': sanitize_json(stream_limits, nonjson_as_null=False),
        })
        if lim_err:
            return None, lim_err
    cmd_id = str(cmd_id or uuid.uuid4())
    _rust_call('desktop.command.enqueue', {
        'cmd_id': cmd_id, 'cmd_type': cmd_type,
        'params': sanitize_json(params or {}, nonjson_as_null=False),
        'target_agent_id': target_agent_id, 'user_id': str(user_id or ''),
        'now': time.time(), 'ttl': ttl,
        'stream_limits': sanitize_json(stream_limits, nonjson_as_null=False),
        'fire_and_forget': bool(fire_and_forget),
    })
    _wake_async_waiters({'user_id': str(user_id or ''),
                         'target_agent_id': target_agent_id})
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
    got = _rust_call('desktop.command.consume', {
        'cmd_id': str(cmd_id), 'target_agent_id': target_agent_id,
        'user_id': str(user_id),
    })
    if got is None:
        return None
    return {
        'frames': [tuple(frame) for frame in got['frames']],
        'stream_done': got['stream_done'],
        'settled': got['settled'],
        'result': got.get('result'),
        'error': got.get('error'),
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
    return bool(_rust_call('desktop.command.release', {
        'cmd_id': str(cmd_id), 'target_agent_id': target_agent_id,
        'user_id': str(user_id),
    }))


def resolve_results(results, *, agent_id: str, user_id: str) -> int:
    plan = _rust_call('desktop.command.resolve_results', {
        'results': sanitize_json(list(results or ()), nonjson_as_null=False),
        'agent_id': agent_id, 'user_id': user_id,
    })
    for cmd_id in plan.get('rejected') or ():
        logger.warning('[Desktop] rejected result for unowned command %s from agent %s',
                       str(cmd_id)[:8], agent_id[:8])
    for item in plan.get('resolved') or ():
        _wake_command_waiters(item['id'], _settled_outcome(item))
    return int(plan.get('count') or 0)


def take_pending_commands(*, agent_id: str, user_id: str) -> list:
    from lib.desktop import device_policy
    home = device_policy.home_tiers(user_id, agent_id)
    return list(_rust_call('desktop.command.take_pending', {
        'agent_id': agent_id, 'user_id': user_id, 'home_tiers': home,
        'now': time.time(),
    }))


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
    return int(_rust_call('desktop.command.pending_count'))


def _stringify_nonjson(v):
    if v is None or isinstance(v, (bool, int, float, str)):
        return v
    if isinstance(v, dict):
        return {str(k): _stringify_nonjson(val) for k, val in v.items()}
    if isinstance(v, list):
        return [_stringify_nonjson(item) for item in v]
    return str(v)


def format_desktop_result(cmd_type, result):
    return _rust_call('desktop.result.format', {
        'cmd_type': str(cmd_type or ''), 'result': _stringify_nonjson(result),
    })


__all__ = [
    'CANCEL_OBSERVATION_SECONDS', 'POLL_WAIT_TIMEOUT', 'agent_needs_manifest_resync',
    'agent_snapshot', 'clear_agents', 'command_active', 'command_snapshot',
    'consume_desktop_command', 'device_summary', 'disconnect_credential',
    'enqueue_desktop_command', 'format_desktop_result', 'get_command_stream',
    'get_frames', 'is_desktop_agent_connected', 'last_poll_time', 'list_agents',
    'match_devices', 'online_agents', 'online_connection', 'pending_commands_count',
    'record_poll', 'register_agent', 'release_desktop_command', 'reset_state',
    'resolve_device_target', 'resolve_results', 'resolve_streams', 'send_desktop_command',
    'settle_lost_claims', 'stream_snapshot', 'sweep_lost_agents',
    'take_pending_commands', 'take_pending_commands_async',
]
