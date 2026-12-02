"""Canvas layout (backend-owned positioning, Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call


def has_definition_layout(defn: dict) -> bool:
    """Return whether every node has finite numeric display coordinates."""
    return _rust_call('graph.has_layout', {'definition': defn})


def project_definition_layout(defn: dict) -> dict:
    """Return a detached definition, laying it out only when coordinates lack."""
    return _rust_call('graph.project_layout', {'definition': defn})


def layout_definition(defn: dict, *, x_gap: int = 230, y_gap: int = 150,
                      x0: int = 40, y0: int = 30) -> dict:
    """Assign node ``pos`` by graph layering (mutates *defn* in place and returns it)."""
    if not isinstance(defn, dict) or not (defn.get('nodes') or []):
        return defn
    laid = _rust_call('graph.layout', {
        'definition': defn, 'x_gap': x_gap, 'y_gap': y_gap, 'x0': x0, 'y0': y0,
    })
    pos_by_id = {
        n['id']: n['pos']
        for n in (laid.get('nodes') or [])
        if isinstance(n, dict) and 'id' in n and 'pos' in n
    }
    id_to_node = {
        n.get('id'): n for n in (defn.get('nodes') or []) if isinstance(n, dict)
    }
    for nid, pos in pos_by_id.items():
        node = id_to_node.get(nid)
        if node is not None:
            node['pos'] = pos
    return defn
