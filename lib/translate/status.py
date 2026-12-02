"""Status-event formatting for the translation poll UI."""

from lib.knowledge import _rust_bridge


def _format_status_message(event):
    """Translate a status-cb event dict into a short user-visible string."""
    return _rust_bridge.call('translate_format_status_message', {'event': event})
