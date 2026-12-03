"""Shared desktop bridge wire policy backed by Rust contract accessors."""

from functools import lru_cache
import json
from pathlib import Path

from lib.server_boot._tail_bridge import call as _tail_call


@lru_cache(maxsize=1)
def contract():
    return json.loads((Path(__file__).resolve().parents[2] / 'contracts/desktop_bridge_v3.schema.json').read_text())


def protocol_version():
    return _tail_call('desktop_wire.bridge_policy', {'contract': contract(), 'op': 'protocol_version'})


def limit(name):
    return _tail_call('desktop_wire.bridge_policy', {'contract': contract(), 'op': 'limit', 'name': name})
