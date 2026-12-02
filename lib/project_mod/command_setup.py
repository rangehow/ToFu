"""Shared shell scanning and literal-loop helpers.

All shell tokenization, substitution boundary scanning, line-continuation
folding, and literal loop-value resolution live in the standalone pure-Rust
``tofu-project`` engine (``packages/tofu-project/src/command_setup.rs``).
"""

import re

from lib.project_mod import _rust_bridge

_REFERENCE = re.compile(r'\$(?:([A-Za-z_][A-Za-z0-9_]*)|\{([A-Za-z_][A-Za-z0-9_]*)\})')
_LOOP_HEAD = re.compile(r'\s*for\s+([A-Za-z_][A-Za-z0-9_]*)\s+in(?:\s+(.*))?\Z', re.S)


def _ordinary_loop_variable(name):
    """Whether binding *name* in a loop leaves Git, shell, and network routing unchanged."""
    return bool(_rust_bridge.call('setup_ordinary_loop_variable', {'name': name}))


def _substitution_end(source, start):
    """Return index after the closing ``)`` of ``$(...)`` at *start*."""
    return int(_rust_bridge.call('setup_substitution_end', {
        'source': source,
        'start': int(start),
    }))


def _drop_continuations(text):
    """Remove unquoted backslash-newline line continuations, leaving single-quoted text intact."""
    return _rust_bridge.call('setup_drop_continuations', {'text': text})


def _scan(source, *, words=False):
    """Split a shell command into top-level ``(kind, value)`` pieces."""
    raw = _rust_bridge.call('setup_scan', {
        'source': source,
        'words': bool(words),
    })
    return [(k, v) for k, v in raw]


def _literal_loop_values(raw):
    """Return literal word values from a ``for NAME in WORDS`` list, else None."""
    return _rust_bridge.call('setup_literal_loop_values', {'raw': raw})


def _substitute_loop_reference(token, variable, value):
    """Replace live ``$variable`` references in one token; None if unprovable."""
    return _rust_bridge.call('setup_substitute_loop_reference', {
        'token': token,
        'variable': variable,
        'value': value,
    })
