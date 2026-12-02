"""lib/local_serve/_store.py — Durable ledger of managed instances (Rust-backed validation)."""

from __future__ import annotations

import time

from lib.config_dir import config_path
from lib.json_store import JsonStoreReadError, read_json, update_json_atomic
from lib.runtime._rust_bridge import call as _rust_call

__all__ = ['LEDGER_PATH', 'get_instance', 'list_instances', 'remove_instance',
           'upsert_instance']

LEDGER_PATH = config_path('local_serve.json')


def _empty() -> dict:
    return {'instances': []}


def _mutate_via_rust(op: str, **payload):
    out = {'result': None}

    def _mutate(st):
        res = _rust_call(op, {'state': st, **payload})
        if not res.get('ok'):
            raise JsonStoreReadError(res.get('error') or 'Invalid managed deployment ledger')
        out['result'] = res['result']
        return res['state']

    update_json_atomic(LEDGER_PATH, _mutate, default=_empty(), strict=True)
    return out['result']


def list_instances() -> list:
    st = read_json(LEDGER_PATH, default=None)
    return _rust_call('local_serve.store_list_instances', {'state': st})


def get_instance(instance_id: str) -> dict | None:
    st = read_json(LEDGER_PATH, default=None)
    return _rust_call('local_serve.store_get_instance', {
        'state': st, 'instance_id': instance_id,
    })


def upsert_instance(record: dict) -> dict:
    """Insert or replace one record (matched by ``id``); returns the stored row."""
    return _mutate_via_rust('local_serve.store_upsert_instance',
                            record=dict(record), now=time.time())


def update_fields(instance_id: str, **fields) -> dict | None:
    """Patch selected fields of one record; None when the id is unknown."""
    return _mutate_via_rust('local_serve.store_update_fields',
                            instance_id=instance_id, fields=fields, now=time.time())


def remove_instance(instance_id: str) -> bool:
    return bool(_mutate_via_rust('local_serve.store_remove_instance',
                                 instance_id=instance_id))
