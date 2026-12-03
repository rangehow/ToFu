"""Versioned resource plans and bounded feedback backed by Rust engine."""
from __future__ import annotations

import copy
from dataclasses import asdict
import threading
import time
import uuid

from lib.server_boot._tail_bridge import call as _tail_call
from .contract import ResourceLease, ResourceOwner, ResourcePlan, ResourcePort, ResourceSample, catalog_document


class ResourceConflict(ValueError):
    pass


def _call_rc(op: str, payload: dict, *, sanitize: bool = False):
    try:
        return _tail_call(op, payload, sanitize=sanitize, strict=not sanitize)
    except RuntimeError as exc:
        if getattr(exc, 'error_type', None) == 'ResourceConflict':
            raise ResourceConflict(str(exc)) from None
        raise


class ResourceController:
    def __init__(self, *, clock=time.monotonic):
        self._clock = clock
        doc = catalog_document()
        self._data = _call_rc('resource_control.controller_init', {
            'resources': doc['resources'], 'control': doc['control'], 'controller_id': uuid.uuid4().hex,
        })
        self._ports: dict[str, ResourcePort] = {}
        self._identities: dict[str, object] = {}
        self._lock, self._apply_lock = threading.RLock(), threading.RLock()

    def catalog(self) -> dict:
        return copy.deepcopy(catalog_document())

    def bind(self, resource_id: str, port: ResourcePort, *, identity=None) -> None:
        if resource_id not in self._data['specs']:
            raise ValueError(f'undeclared resource: {resource_id}')
        with self._apply_lock:
            with self._lock:
                if self._data['closed'] or (identity is not None and self._identities.get(resource_id) is identity):
                    return
            res = _call_rc('resource_control.controller_bind', {
                'state': self._data, 'resource_id': resource_id, 'minimum': port.minimum,
                'maximum': port.maximum, 'automatic': port.automatic, 'sample': asdict(port.read()),
            })
            with self._lock:
                self._data, self._ports[resource_id], self._identities[resource_id] = res['state'], port, identity

    def bind_lazy(self, resource_id: str, identity, make_port) -> None:
        with self._apply_lock:
            if not self._data['closed'] and not self.is_bound(resource_id, identity):
                self.bind(resource_id, make_port(), identity=identity)

    def is_bound(self, resource_id: str, identity=None) -> bool:
        with self._lock:
            return (not self._data['closed'] and resource_id in self._ports
                    and (identity is None or self._identities.get(resource_id) is identity))

    def sample(self) -> dict[str, ResourceSample]:
        with self._apply_lock:
            if self._data['closed']:
                return {}
            reads = {}
            for rid, port in tuple(self._ports.items()):
                try:
                    reads[rid] = {'sample': asdict(port.read())}
                except Exception as exc:
                    reads[rid] = {'error': type(exc).__name__}
            res = _call_rc('resource_control.controller_apply_samples', {'state': self._data, 'reads': reads})
            with self._lock:
                self._data = res['state']
            return {k: ResourceSample(**v) for k, v in res['samples'].items()}

    def snapshot(self) -> dict:
        self.sample()
        with self._lock:
            return _call_rc('resource_control.controller_snapshot', {'state': self._data})

    def capacity(self, resource_id: str, fallback: int) -> int:
        with self._lock:
            return int(_call_rc('resource_control.controller_capacity', {
                'state': self._data, 'resource_id': resource_id, 'fallback': fallback,
            }))

    def plan(self, changes: dict[str, int], *, revision: int | None = None, reason: str = 'policy') -> ResourcePlan:
        with self._lock:
            res = _call_rc('resource_control.controller_plan', {
                'state': self._data, 'changes': changes, 'revision': revision, 'reason': reason,
            }, sanitize=True)
            return ResourcePlan(res['revision'], tuple((k, v) for k, v in res['changes']), res['reason'], res['controller_id'])

    def apply(self, plan: ResourcePlan) -> dict:
        with self._apply_lock:
            begin = _call_rc('resource_control.controller_begin_apply', {
                'state': self._data, 'plan': {
                    'revision': plan.revision, 'changes': [[k, v] for k, v in plan.changes],
                    'reason': plan.reason, 'controller_id': plan.controller_id,
                },
            })
            with self._lock:
                self._data = begin['state']
            failed: list[str] = []
            for item in begin['order']:
                key, target = item['key'], item['target']
                chk = _call_rc('resource_control.controller_apply_step', {
                    'state': self._data, 'phase': 'check', 'key': key, 'growing': item['growing'], 'failed': failed,
                })
                with self._lock:
                    self._data = chk['state']
                if chk['blocked']:
                    failed.append(key)
                    continue
                ack, err = None, None
                try:
                    self._ports[key].resize(target)
                    ack = asdict(self._ports[key].read())
                except Exception as exc:
                    err = type(exc).__name__
                fin = _call_rc('resource_control.controller_apply_step', {
                    'state': self._data, 'phase': 'finish', 'key': key, 'target': target,
                    'reason': plan.reason, 'now': self._clock(), 'acknowledged': ack, 'error': err,
                })
                with self._lock:
                    self._data = fin['state']
                if fin['failed']:
                    failed.append(key)
            return self.snapshot()

    def acquire(self, resource_id: str, owner: ResourceOwner, **kwargs) -> ResourceLease:
        if not isinstance(owner, ResourceOwner):
            raise ValueError('resource owner must be explicit')
        with self._lock:
            if self._data['closed']:
                raise ResourceConflict('resource controller stopped')
            port = self._ports[resource_id]
        if port.acquire is None:
            raise ValueError('resource is acquired through its execution owner')
        return ResourceLease(resource_id, owner, port.acquire(owner, **kwargs))

    def tick(self) -> dict:
        with self._apply_lock:
            samples = self.sample()
            res = _call_rc('resource_control.controller_tick', {
                'state': self._data, 'samples': {k: asdict(v) for k, v in samples.items()}, 'now': self._clock(),
            })
            with self._lock:
                self._data = res['state']
            return self.apply(self.plan(res['changes'], reason=res['reason'])) if res['changes'] else self.snapshot()

    def close(self) -> None:
        with self._apply_lock, self._lock:
            self._data = _call_rc('resource_control.controller_close', {'state': self._data})['state']
            self._ports.clear()
            self._identities.clear()
