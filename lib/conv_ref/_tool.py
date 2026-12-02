"""Conversation reference — tool-dispatch entrypoint (pure-Rust arg parsing)."""

from lib.billing import _rust_bridge
from lib.conv_ref._detail import get_conversation
from lib.conv_ref._query import list_conversations
from lib.agent_core.storage_errors import StorageError
from lib.log import get_logger

logger = get_logger(__name__)


def raw_requested(fn_args):
    """Whether a ``get_conversation`` TOOL call returns the raw DB record."""
    return bool(_rust_bridge.call('convref_raw_requested', {'fn_args': dict(fn_args)}, sanitize=True))


def _paging_int(value, name, *, zero_means_default=False):
    """Coerce one paging arg to an integer cursor; ``(value, error)``."""
    if value is not None and not isinstance(value, (bool, int, float, str)):
        return None, (
            f'Error: {name} must be a positive integer, got {value!r}. '
            f'Omit {name} for the default window.'
        )
    res = _rust_bridge.call(
        'convref_paging_int',
        {'value': value, 'name': name, 'zero_means_default': zero_means_default},
        sanitize=True,
    )
    return res[0], res[1]


def execute_conv_ref_tool(fn_name, fn_args, current_conv_id=None,
                          project_path=None, *, user_id, turn_status_tool=False):
    """Execute a conversation reference tool and return the result string."""
    try:
        parsed = _rust_bridge.call(
            'convref_parse_tool_args',
            {'fn_name': fn_name, 'fn_args': dict(fn_args) if isinstance(fn_args, dict) else {}},
            sanitize=True,
        )
        if 'error' in parsed:
            return parsed['error']
        if parsed['action'] == 'list':
            return list_conversations(
                keyword=parsed['keyword'],
                limit=parsed['limit'],
                scope=parsed['scope'],
                project_path=project_path,
                current_conv_id=current_conv_id,
                user_id=user_id,
            )
        return get_conversation(
            conversation_id=parsed['conversation_id'],
            include_tool_details=parsed['include_tool_details'],
            current_conv_id=current_conv_id,
            raw=parsed['raw'],
            user_id=user_id,
            limit=parsed['limit'],
            before=parsed['before'],
            turn_id=parsed['turn_id'],
            turn_status_tool=turn_status_tool,
        )
    except StorageError:
        raise
    except Exception as e:
        logger.warning("Error executing conv_ref tool %s: %s", fn_name, e, exc_info=True)
        return f"Error executing {fn_name}: {str(e)}"
