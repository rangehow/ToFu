"""lib/feishu/commands.py — Slash command handlers and dispatch (Rust-backed)."""

from lib.error_envelope import _rust_bridge as _bridge
from lib.feishu import pipeline as _pipeline
from lib.feishu.authority import authorized_project, matching_registered_projects, registered_projects
from lib.feishu.conversation import (
    clear_history, clear_pending, get_history, get_mode, get_model,
    get_project, new_conv_id, set_mode, set_model, set_project,
)
from lib.log import get_logger

logger = get_logger(__name__)
__all__ = ['COMMAND_DISPATCH', 'dispatch_command', 'MENU_MAP']


def _fmt(kind: str, **kw) -> str:
    return str(_bridge.call('fs_command_format', {'kind': kind, **kw})['reply'])


def _parse(command: str, text_stripped: str) -> dict:
    return _bridge.call('fs_command_parse', {'command': command, 'text_stripped': text_stripped})


def _tool_cmd(command: str, tool_kind: str, sender, text_stripped: str) -> str:
    parsed = _parse(command, text_stripped)
    if not parsed['ok']:
        return str(parsed['reply'])
    if parsed.get('debug_note'):
        logger.debug('[FeishuCmd] %s', parsed['debug_note'])
    result = _pipeline.exec_project_tool(sender, parsed['tool'], parsed['fn_args'])
    return _fmt('tool_output', tool_kind=tool_kind, label=parsed['label'], result=result)


def _cmd_clear(sender, _text: str) -> str:
    clear_history(sender.open_id)
    new_conv_id(sender.open_id)
    return _fmt('clear')


def _cmd_model(sender, text_stripped: str) -> str:
    parsed = _parse('/model', text_stripped)
    if not parsed['has_arg']:
        return _fmt('model_current', model=get_model(sender.open_id))
    set_model(sender.open_id, parsed['model'])
    return str(parsed['reply'])


def _cmd_project(sender, text_stripped: str) -> str:
    parsed = _parse('/project', text_stripped)
    if not parsed['has_arg']:
        return _fmt('project_picker', projects=registered_projects(sender.owner_user_id))
    req = parsed['requested']
    out = _bridge.call('fs_command_format', {
        'kind': 'project_switch', 'requested': req,
        'matches': matching_registered_projects(sender.owner_user_id, req),
    })
    if out['ok']:
        set_project(sender.open_id, out['selected'])
        clear_pending(sender.open_id)
    return str(out['reply'])


COMMAND_DISPATCH = {
    '/help': lambda _s, _t: _fmt('help'),
    '/status': lambda s, _t: _fmt('status', model=get_model(s.open_id), mode=get_mode(s.open_id), project=get_project(s.open_id)),
    '/history': lambda s, _t: _fmt('history', history=get_history(s.open_id)),
    '/clear': _cmd_clear,
    '/model': _cmd_model,
    '/tool': lambda s, _t: (set_mode(s.open_id, 'tool'), _fmt('tool', has_project=authorized_project(s) is not None))[1],
    '/chat': lambda s, _t: (set_mode(s.open_id, 'chat'), _fmt('chat'))[1],
    '/project': _cmd_project,
    '/ls': lambda s, t: _tool_cmd('/ls', 'ls', s, t),
    '/cat': lambda s, t: _tool_cmd('/cat', 'cat', s, t),
    '/grep': lambda s, t: _tool_cmd('/grep', 'grep', s, t),
}

MENU_MAP = {
    'help': '/help', 'status': '/status', 'model': '/model', 'tool': '/tool', 'chat': '/chat',
    'clear': '/clear', 'ls': '/ls .', 'history': '/history', 'project': '/project',
}


def dispatch_command(sender, text: str) -> str | None:
    """Match text against a registered command; non-owners always get a refusal."""
    route = _bridge.call('fs_command_route', {
        'text': text, 'is_owner': bool(sender.is_owner),
        'open_id': sender.open_id, 'prefixes': list(COMMAND_DISPATCH),
    })
    if not route['matched']:
        return None
    prefix = route['prefix']
    if route['refused']:
        logger.warning('[FeishuBot] Command %s refused for non-owner %s', prefix, route['open_id_short'])
        return str(route['reply'])
    try:
        return COMMAND_DISPATCH[prefix](sender, route['text_stripped'])
    except Exception as exc:
        logger.error('[FeishuBot] Command %s failed: %s', prefix, exc, exc_info=True)
        return str(route['error_reply'])
