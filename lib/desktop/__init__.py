"""lib.desktop — desktop-agent bridge command queue + result helpers.

Relocated here (2026-06) from ``routes/desktop.py`` to break the
``lib → routes`` circular-import coupling: ``lib/tools/registry`` and
``lib/tasks_pkg/handlers/misc`` reached UP into ``routes.desktop`` for
``send_desktop_command`` / ``format_desktop_result`` /
``is_desktop_agent_connected``. The command queue is the Rust
`packages/tofu-desktop` state authority reached through its JSON-lines RPC
daemon; this package keeps the thin facade with no Flask dependency.

Dependencies flow ``routes → lib`` only. ``routes/desktop.py`` owns only the
authenticated poll adapter.
"""

from lib.desktop.bridge import (
    agent_needs_manifest_resync,
    agent_snapshot,
    clear_agents,
    command_snapshot,
    consume_desktop_command,
    disconnect_credential,
    enqueue_desktop_command,
    format_desktop_result,
    get_command_stream,
    get_frames,
    is_desktop_agent_connected,
    last_poll_time,
    list_agents,
    online_agents,
    pending_commands_count,
    record_poll,
    release_desktop_command,
    register_agent,
    reset_state,
    resolve_results,
    resolve_streams,
    send_desktop_command,
    stream_snapshot,
    take_pending_commands,
    take_pending_commands_async,
)

__all__ = [
    'agent_needs_manifest_resync',
    'agent_snapshot',
    'clear_agents',
    'command_snapshot',
    'consume_desktop_command',
    'disconnect_credential',
    'enqueue_desktop_command',
    'format_desktop_result',
    'get_command_stream',
    'get_frames',
    'is_desktop_agent_connected',
    'last_poll_time',
    'list_agents',
    'online_agents',
    'pending_commands_count',
    'record_poll',
    'release_desktop_command',
    'register_agent',
    'reset_state',
    'resolve_results',
    'resolve_streams',
    'send_desktop_command',
    'stream_snapshot',
    'take_pending_commands',
    'take_pending_commands_async',
]
