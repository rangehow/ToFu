"""Call-order exceptions for one concurrently started tool batch (Rust-backed DAG)."""
from __future__ import annotations

import json
import os
import threading
from concurrent.futures import Future, InvalidStateError
from dataclasses import dataclass
from functools import partial
from typing import Any, Callable

from lib.log import get_logger
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call
from lib.tasks_pkg.tool_dispatch._flags import (
    ORDERED_STATE_TOOLS, _execute_gateway_delegation_scope,
)
from lib.tools.gateway import EXECUTION_GATEWAY_NAMES

logger = get_logger(__name__)

FILE_MUTATION_TOOLS = frozenset({
    'write_file', 'edit_file', 'apply_diff', 'apply_diffs',
    'insert_content', 'insert_contents',
})

_ANY_TAB = '*'
_MEMORY_MUTATION_TOOLS = frozenset({'update_memory', 'delete_memory', 'merge_memories'})


def _json_safe_dict(value: Any) -> dict[str, Any]:
    if not isinstance(value, dict):
        return {}
    try:
        json.dumps(value, ensure_ascii=False, allow_nan=False)
        return value
    except (TypeError, ValueError):
        return json.loads(json.dumps(value, ensure_ascii=False, default=str))


def _mutation_paths(arguments: dict[str, Any]) -> list[str]:
    return list(_rust_call('dispatch.mutation_paths', {
        'arguments': _json_safe_dict(arguments),
    }))


def _file_identity(task: dict, project_path: str | None, raw: str) -> str:
    """Resolve one write target the way the execution view will see it."""
    value = raw[7:] if raw.startswith('file://') else raw
    try:
        from lib.project_mod.config import execution_root_scope
        from lib.project_mod.path_resolution import _resolve_base
        from lib.tasks_pkg.workspace_delivery import (
            ensure_execution_roots, execution_root_key, rebind_project_tool_arguments,
        )
        value = rebind_project_tool_arguments(task, {'path': value})['path']
        if value.startswith(('/', '~')):
            return os.path.realpath(os.path.expanduser(value))
        key = execution_root_key(task)
        with execution_root_scope(key, ensure_execution_roots(task)):
            base, relative = _resolve_base(project_path or '', value, conv_id=key)
        return os.path.realpath(os.path.join(base, os.path.expanduser(relative)))
    except Exception as error:
        logger.debug('[ToolOrder] unresolved write target %r: %s', raw, error)
        return 'unresolved:' + raw


def call_predecessors(task: dict, project_path: str | None, items: list[tuple],
                      write_tools: frozenset) -> dict[str, tuple[str, ...]]:
    """Map each call id to the earlier calls it must wait for (call order)."""
    mutations = sum(1 for item in items if item[1] in FILE_MUTATION_TOOLS)
    resolved_paths: dict[str, str] | None = None
    if mutations > 1:
        resolved_paths = {}
        for item in items:
            if item[1] in FILE_MUTATION_TOOLS:
                for p in _mutation_paths(item[3] or {}):
                    if p not in resolved_paths:
                        resolved_paths[p] = _file_identity(task, project_path, p)
    res = _rust_call('dispatch.call_predecessors', {
        'write_tools': sorted(write_tools),
        'resolved_paths': resolved_paths,
        'items': [
            {'call_id': item[2], 'name': item[1], 'arguments': _json_safe_dict(item[3] or {})}
            for item in items
        ],
    })
    return {cid: tuple(earlier) for cid, earlier in res.items()}


_GATEWAY_EXECUTE_NAMES = EXECUTION_GATEWAY_NAMES
_SIBLING_ORDER_KEY = '_execute_gateway_sibling_order'


class GatewaySiblingOrder:
    """Provider issue order of one response's sibling gateway calls."""

    def __init__(self, scope: str, occurrences) -> None:
        self.scope = scope
        self._lock = threading.Lock()
        self._rows: dict[str, Any] = {}
        self._settled: dict[str, Future] = {}
        self._adopted: set[str] = set()
        self._inherited: dict[int, tuple[Any, GatewaySiblingTurn]] = {}
        for call_id, row in occurrences:
            if call_id not in self._rows:
                self._rows[call_id] = row
                self._settled[call_id] = Future()

    def owns(self, call_id: str, row: Any) -> bool:
        return row is not None and self._rows.get(call_id) is row

    def turn(self, call_id: str, row: Any) -> GatewaySiblingTurn | None:
        if self.owns(call_id, row):
            earlier = []
            for other, settled in self._settled.items():
                if other == call_id:
                    break
                earlier.append(settled)
            return GatewaySiblingTurn(self, tuple(earlier))
        with self._lock:
            inherited = self._inherited.get(id(row))
        return inherited[1] if inherited is not None and inherited[0] is row else None

    def inherit(self, row: Any, turn: GatewaySiblingTurn) -> None:
        with self._lock:
            self._inherited[id(row)] = (row, turn)

    def adopt(self, call_id: str, row: Any) -> Callable[[], None] | None:
        if not self.owns(call_id, row):
            return None
        with self._lock:
            self._adopted.add(call_id)
        return partial(self._settle, call_id)

    def release(self, call_id: str, row: Any) -> None:
        if not self.owns(call_id, row):
            return
        with self._lock:
            if call_id in self._adopted:
                return
        self._settle(call_id)

    def release_unadopted(self) -> None:
        with self._lock:
            unadopted = [call_id for call_id in self._settled
                         if call_id not in self._adopted]
        for call_id in unadopted:
            self._settle(call_id)

    def _settle(self, call_id: str) -> None:
        try:
            self._settled[call_id].set_result(None)
        except InvalidStateError:
            pass


@dataclass(frozen=True, eq=False)
class GatewaySiblingTurn:
    """One gateway call's place in its response: the siblings issued before it."""

    order: GatewaySiblingOrder
    earlier: tuple[Future, ...]

    def predecessors(self, task: dict, project_path: str | None, item: tuple,
                     write_tools: frozenset) -> tuple[Future, ...]:
        """Every earlier sibling for a child this module orders; none otherwise."""
        if not self.earlier:
            return ()
        has_keys = bool(_rust_call('dispatch.has_ordering_keys', {
            'name': item[1],
            'arguments': _json_safe_dict(item[3] or {}),
            'write_tools': sorted(write_tools),
        }))
        return self.earlier if has_keys else ()

    def inherit(self, row: Any) -> None:
        """A nested gateway call issued by this call keeps this call's place."""
        self.order.inherit(row, self)


def publish_gateway_sibling_order(task: dict, round_num: int, items: list[tuple]) -> None:
    """Publish one response's gateway calls in provider order before any runs."""
    previous = task.get(_SIBLING_ORDER_KEY)
    task[_SIBLING_ORDER_KEY] = GatewaySiblingOrder(
        _execute_gateway_delegation_scope(task, round_num),
        [(item[2], item[5]) for item in items
         if item[1] in _GATEWAY_EXECUTE_NAMES and not item[6]])
    if isinstance(previous, GatewaySiblingOrder):
        previous.release_unadopted()


def gateway_sibling_turn(task: dict, call_id: str, round_num: int,
                         row: Any) -> GatewaySiblingTurn | None:
    """A gateway occurrence's place in its response's order: its own or its parent's."""
    order = task.get(_SIBLING_ORDER_KEY)
    if (not isinstance(order, GatewaySiblingOrder)
            or order.scope != _execute_gateway_delegation_scope(task, round_num)):
        return None
    return order.turn(call_id, row)


def gateway_sibling_adopter(
        task: dict, item: tuple) -> Callable[[], Callable[[], None] | None] | None:
    """Adoption of a published occurrence by the worker submitted to run it."""
    order = task.get(_SIBLING_ORDER_KEY)
    if (item[1] not in _GATEWAY_EXECUTE_NAMES
            or not isinstance(order, GatewaySiblingOrder)
            or not order.owns(item[2], item[5])):
        return None
    return partial(order.adopt, item[2], item[5])


def release_gateway_siblings(task: dict, items) -> None:
    """Release the published occurrences among ``items`` that no worker adopted."""
    order = task.get(_SIBLING_ORDER_KEY)
    if not isinstance(order, GatewaySiblingOrder):
        return
    for item in items:
        if item[1] in _GATEWAY_EXECUTE_NAMES:
            order.release(item[2], item[5])
