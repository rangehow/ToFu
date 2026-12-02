"""Owner-scoped, process-local presence backed by Rust state transitions."""
from __future__ import annotations

import os
import threading
import time
from typing import TypeAlias

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)
ACTIVE_TTL_SEC, IDLE_TTL_SEC, PUSH_CHANNEL = 25.0, 180.0, 'presence'
ScopeKey: TypeAlias = tuple[int, str]
PeerMap: TypeAlias = dict[str, dict]

_state: dict[ScopeKey, PeerMap] = {}
_lock = threading.RLock()
_sweeper_started = False
_sweeper_thread: threading.Thread | None = None
_sweeper_stop = threading.Event()


def _rpc(op: str, payload: dict):
    return _tail_call(op, payload, sanitize=True, strict=False)


def _owner_id(user_id: int) -> int:
    return _rpc('presence.validate_owner_id', {'user_id': user_id})


def _scope_key(root: str, user_id: int) -> ScopeKey:
    return (_owner_id(user_id), os.path.abspath(root))


def _peer_key(conv_id: str, agent_id: str = '') -> str:
    return _tail_call('presence.peer_key', {'conv_id': conv_id, 'agent_id': agent_id})


def _compute_status(peer: dict, now: float) -> str:
    return _rpc('presence.compute_status', {'peer': peer, 'now': now})


def _status_label(peer: dict, status: str) -> str:
    return _rpc('presence.status_label', {'peer': peer, 'status': status})


def _decorate(peer: dict, now: float) -> dict:
    return _rpc('presence.decorate', {'peer': peer, 'now': now})


def _active_peers(scope: ScopeKey, now: float) -> list[dict]:
    return _rpc('presence.snapshot_peers', {'peers': _state.get(scope, {}), 'now': now})


def _broadcast(payload: dict, *, user_id: int) -> None:
    try:
        from lib.agent_core.events import EventType, build_event
        from lib.agent_core.push import push_event
        push_event(PUSH_CHANNEL, '*', build_event(EventType.PRESENCE, **payload), user_id=user_id)
    except Exception as exc:
        logger.debug('[presence] broadcast failed kind=%s owner=%s: %s', payload.get('kind'), user_id, exc)


def _emit_peer_update(scope: ScopeKey, peer: dict, now: float) -> None:
    _broadcast({'kind': 'update', 'root': scope[1], 'peer': _decorate(peer, now)}, user_id=scope[0])


def _maybe_emit_conflicts(scope: ScopeKey, peer_key: str, now: float) -> None:
    with _lock:
        peers = _active_peers(scope, now)
    try:
        from lib.presence.conflict import detect_overlaps
        advisories = detect_overlaps(peers, exclude_key=peer_key)
    except Exception as exc:
        logger.debug('[presence] conflict detection failed scope=%r: %s', scope, exc)
        return
    for advisory in advisories:
        _broadcast({'kind': 'conflict', 'root': scope[1], 'conflict': advisory}, user_id=scope[0])


def _mutate_peer(root: str, conv_id: str, user_id: int, agent_id: str, op: str, **extra):
    if not (root and conv_id):
        return None
    scope, key, now = _scope_key(root, user_id), _peer_key(conv_id, agent_id), time.time()
    with _lock:
        peer = _state.get(scope, {}).get(key)
        if peer is None:
            return None
        res = _rpc(op, {'peer': peer, 'now': now, **extra})
        peer.clear()
        peer.update(res['peer'])
    if res['decorated'] is not None:
        _broadcast({'kind': 'update', 'root': scope[1], 'peer': res['decorated']}, user_id=scope[0])
    return scope, key, now, res


def announce(
    root: str, conv_id: str, *, user_id: int, agent_id: str = '', task_id: str = '',
    run_id: str = '', title: str = '', objective: str = '', phase: str = '', parent_title: str = '',
) -> None:
    if not (root and conv_id):
        return
    scope, key, now = _scope_key(root, user_id), _peer_key(conv_id, agent_id), time.time()
    owner, normalized_root = scope
    with _lock:
        peers = _state.setdefault(scope, {})
        existing = peers.get(key)
        res = _rpc('presence.announce', {
            'existing': existing, 'conv_id': conv_id, 'agent_id': agent_id, 'task_id': task_id,
            'run_id': run_id, 'title': title, 'objective': objective, 'phase': phase,
            'parent_title': parent_title, 'now': now,
        })
        if existing is not None:
            existing.clear()
            existing.update(res['peer'])
        else:
            peers[key] = res['peer']
    _broadcast({'kind': 'update', 'root': normalized_root, 'peer': res['decorated']}, user_id=owner)
    logger.info(
        '[presence] announce owner=%s root=%s conv=%s agent=%s task=%s run=%s',
        owner, os.path.basename(normalized_root) or normalized_root,
        conv_id, agent_id or '-', task_id or '-', (run_id or '-')[:8],
    )
    _start_sweeper_once()


def heartbeat(root: str, conv_id: str, *, user_id: int, agent_id: str = '', phase: str = '') -> None:
    _mutate_peer(root, conv_id, user_id, agent_id, 'presence.heartbeat', phase=phase)


def record_files(
    root: str, conv_id: str, file_list: list[dict], *, user_id: int, agent_id: str = '', phase: str = '',
) -> None:
    out = _mutate_peer(root, conv_id, user_id, agent_id, 'presence.record_files', file_list=file_list or [], phase=phase)
    if out and out[3]['has_paths']:
        _maybe_emit_conflicts(out[0], out[1], out[2])


def mark_idle(root: str, conv_id: str, *, user_id: int, agent_id: str = '') -> None:
    _mutate_peer(root, conv_id, user_id, agent_id, 'presence.mark_idle')


def depart(root: str, conv_id: str, *, user_id: int, agent_id: str = '') -> None:
    if not (root and conv_id):
        return
    scope, key = _scope_key(root, user_id), _peer_key(conv_id, agent_id)
    with _lock:
        peers = _state.get(scope)
        if not peers or key not in peers:
            return
        peers.pop(key)
        if not peers:
            _state.pop(scope, None)
    owner, normalized_root = scope
    _broadcast({'kind': 'depart', 'root': normalized_root, 'peer': {'convId': conv_id, 'agentId': agent_id}}, user_id=owner)
    logger.info('[presence] depart owner=%s root=%s conv=%s agent=%s',
                owner, os.path.basename(normalized_root) or normalized_root, conv_id, agent_id or '-')


def snapshot(root: str, *, user_id: int) -> dict:
    scope, now = _scope_key(root, user_id), time.time()
    with _lock:
        return {'root': scope[1], 'peers': _active_peers(scope, now)}


def sweep() -> int:
    now = time.time()
    with _lock:
        items = list(_state.items())
        res = _rpc('presence.sweep', {
            'scopes': [{'owner': s[0], 'root': s[1], 'peers': p} for s, p in items], 'now': now,
        })
        for patch in res['patches']:
            peer = items[patch['scope_idx']][1].get(patch['key'])
            if peer is not None:
                peer.update(patch['set'])
                for k in patch['remove']:
                    peer.pop(k, None)
        for rem in res['removals']:
            scope, peers = items[rem['scope_idx']]
            peers.pop(rem['key'], None)
            if not peers:
                _state.pop(scope, None)
    for kind, key in (('update', 'transitions'), ('depart', 'departed')):
        for item in res[key]:
            _broadcast({'kind': kind, 'root': item['root'], 'peer': item['peer']}, user_id=item['owner'])
    if reaped := int(res['reaped']):
        logger.info('[presence] sweep reaped %d stale peer(s)', reaped)
    return reaped


def _sweep_loop(interval: float) -> None:
    while not _sweeper_stop.wait(interval):
        try:
            sweep()
        except Exception as exc:
            logger.debug('[presence] sweep loop error: %s', exc)
        if _retire_sweeper_if_empty(threading.current_thread()):
            logger.debug('[presence] sweeper retired with empty registry')
            return


def _retire_sweeper_if_empty(thread: threading.Thread) -> bool:
    global _sweeper_started, _sweeper_thread
    with _lock:
        if _state or _sweeper_thread is not thread:
            return False
        _sweeper_thread, _sweeper_started = None, False
        return True


def _bounded_sweep_interval(interval: object) -> float:
    return float(_rpc('presence.bounded_sweep_interval', {'interval': interval}))


def start_sweeper(interval: float = 10.0) -> bool:
    global _sweeper_started, _sweeper_thread
    with _lock:
        if _sweeper_thread is not None and _sweeper_thread.is_alive():
            return False
        if not _state:
            _sweeper_started, _sweeper_thread = False, None
            return False
        bounded = _bounded_sweep_interval(interval)
        _sweeper_started = True
        _sweeper_stop.clear()
        thread = threading.Thread(target=_sweep_loop, args=(bounded,), name='presence-sweeper', daemon=True)
        _sweeper_thread = thread
        try:
            thread.start()
        except BaseException:
            if _sweeper_thread is thread:
                _sweeper_thread, _sweeper_started = None, False
            raise
    logger.info('[presence] sweeper started (interval=%.1fs)', bounded)
    return True


def stop_sweeper(timeout: float = 2.0) -> bool:
    global _sweeper_started, _sweeper_thread
    _sweeper_stop.set()
    with _lock:
        thread = _sweeper_thread
    if thread is None:
        with _lock:
            if _sweeper_thread is None:
                _sweeper_started = False
        return True
    try:
        wait_seconds = max(0.0, float(timeout))
    except (TypeError, ValueError, OverflowError) as exc:
        logger.debug('[presence] invalid stop timeout; using 2.0: %s', exc)
        wait_seconds = 2.0
    if thread is not threading.current_thread():
        thread.join(timeout=wait_seconds)
    if thread.is_alive():
        return False
    with _lock:
        if _sweeper_thread is thread:
            _sweeper_thread, _sweeper_started = None, False
    return True


def _start_sweeper_once() -> None:
    if not _sweeper_started:
        try:
            start_sweeper()
        except Exception as exc:
            logger.warning('[presence] sweeper start failed: %s', exc)


__all__ = ['announce', 'depart', 'heartbeat', 'mark_idle', 'record_files', 'snapshot', 'start_sweeper', 'stop_sweeper', 'sweep']
