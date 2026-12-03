"""Canvas layout (backend-owned positioning, Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call

def has_definition_layout(defn: dict) -> bool: return _rust_call('graph.has_layout', {'definition': defn})
def project_definition_layout(defn: dict) -> dict: return _rust_call('graph.project_layout', {'definition': defn})


def layout_definition(defn: dict, *, x_gap: int = 230, y_gap: int = 150, x0: int = 40, y0: int = 30) -> dict:
    if not isinstance(defn, dict) or not (defn.get('nodes') or []):
        return defn
    laid = _rust_call('graph.layout', {'definition': defn, 'x_gap': x_gap, 'y_gap': y_gap, 'x0': x0, 'y0': y0})
    pos_by_id = {n['id']: n['pos'] for n in (laid.get('nodes') or []) if isinstance(n, dict) and 'id' in n and 'pos' in n}
    for node in (defn.get('nodes') or []):
        if isinstance(node, dict) and (pos := pos_by_id.get(node.get('id'))) is not None:
            node['pos'] = pos
    return defn
