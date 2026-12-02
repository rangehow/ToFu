"""Shell stdin / heredoc source classification and admission views.

All shell-input classification, heredoc body masking, admission view
projection, and script-heredoc selection live in the standalone pure-Rust
``tofu-project`` engine (``packages/tofu-project/src/command_heredoc.rs``).
"""

from lib.project_mod import _rust_bridge
from lib.project_mod.command_structure import _items_to_list


def shell_input_source(words):
    """Return how a POSIX shell invocation gets its script:
    ``('command', text)``, ``('stdin', None)``, ``('file', path)``, or None."""
    res = _rust_bridge.call('shell_input_source', {'words': list(words)})
    return None if res is None else (res[0], res[1])


def shell_command_operand(words):
    """Index of the ``-c`` script operand in a POSIX shell invocation, else None."""
    return _rust_bridge.call('shell_command_operand', {'words': list(words)})


def command_admission_view(source):
    """Command text for write/read/network admission with literal heredoc data masked."""
    if not source:
        return source or ''
    return _rust_bridge.call('command_admission_view', {'source': source})


def command_stdin_intent_view(source):
    """Return ``(view, [(script_text, literal), ...])`` for intent analysis."""
    if not source:
        return source or '', ()
    view, scripts = _rust_bridge.call('command_stdin_intent_view', {'source': source})
    return view, tuple((text, bool(lit)) for text, lit in scripts)


def shell_script_heredocs(items, index):
    """Return the heredocs of ``items[index]`` that a local shell reads as a script."""
    if not items[index].heredocs:
        return ()
    indices = _rust_bridge.call('shell_script_heredocs', {
        'items': _items_to_list(items),
        'index': int(index),
    })
    heredocs = items[index].heredocs
    return tuple(heredocs[i] for i in indices if 0 <= i < len(heredocs))
