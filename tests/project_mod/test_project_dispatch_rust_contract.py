"""The Python dispatch bridge and the Rust daemon route the same operations.

A Python owner may call only an op the committed `tofu-project` source routes.
This catches the contract split that a stale `tofu-project-cli` daemon would
otherwise expose only at runtime: the Python side calls a new planner while the
binary still answers the old op set.
"""
from __future__ import annotations

import pathlib
import re

import pytest

ROOT = pathlib.Path(__file__).resolve().parents[2]
PYTHON_OWNER = ROOT / 'lib' / 'project_dispatch'
RUST_OWNER = ROOT / 'packages' / 'tofu-project' / 'src'
OP = re.compile(r"['\"](pd_[a-z0-9_]+)['\"]")
ROUTE = re.compile(r'"(pd_[a-z0-9_]+)"\s*=>')

pytestmark = pytest.mark.unit


def _python_ops() -> set[str]:
    ops: set[str] = set()
    for path in PYTHON_OWNER.glob('*.py'):
        ops.update(OP.findall(path.read_text(encoding='utf-8')))
    return ops


def _rust_routes() -> set[str]:
    ops: set[str] = set()
    for path in RUST_OWNER.glob('*.rs'):
        ops.update(ROUTE.findall(path.read_text(encoding='utf-8')))
    return ops


def test_every_python_dispatch_op_has_a_rust_route():
    python_ops, rust_ops = _python_ops(), _rust_routes()
    # Guard against a silently empty walk of either owner.
    assert len(python_ops) > 200
    assert len(rust_ops) > 200
    assert not python_ops - rust_ops, sorted(python_ops - rust_ops)


def test_a_stale_daemon_names_the_rebuild_instead_of_a_bare_value_error():
    from lib.project_mod._rust_bridge import _raise_rpc_error
    with pytest.raises(RuntimeError, match='rebuild packages/tofu-project'):
        _raise_rpc_error(
            {'error_type': 'ValueError', 'error': 'unknown tofu-project op: pd_missing'},
            'pd_missing',
        )
