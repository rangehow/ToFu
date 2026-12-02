"""Lightweight Rust-backed catalog source admission for pinned native extraction."""
from .outline import _call, _to_wire


def is_code_path(name):
    return bool(_call('rm_is_code_path', {'rel_path': _to_wire(name)}))
