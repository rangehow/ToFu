"""Tool errors whose typed contract says only the user can unblock them (pure-Rust backed)."""

from __future__ import annotations

from dataclasses import dataclass, replace
from typing import Any

from lib.tools import _rust_bridge as _bridge
from lib.tools.result_envelope import ToolResultEnvelopeV2, typed_tool_error

MODEL_ACTIONS_THAT_ASK_THE_USER = frozenset({
    'ask_user_then_request_login',
    'ask_user_to_approve_then_retry',
})
AWAITING_USER_ACTION_CODE = 'awaiting_user_action'


@dataclass(frozen=True)
class UserActionRequirement:
    """One typed error's declaration that the user must act."""

    scope: str
    tool: str
    error_code: str
    required_action: str
    model_action: str
    message: str

    def to_dict(self) -> dict[str, str]:
        return {
            'scope': self.scope,
            'tool': self.tool,
            'errorCode': self.error_code,
            'requiredAction': self.required_action,
            'modelAction': self.model_action,
            'message': self.message,
        }


def _mcp_wrapper_names() -> tuple[str, str]:
    from lib.mcp.progressive import MCP_READ_TOOL_NAME, MCP_WRITE_TOOL_NAME
    return MCP_READ_TOOL_NAME, MCP_WRITE_TOOL_NAME


def called_tool(name: str, arguments: Any) -> str:
    """The tool a call runs: a progressive MCP wrapper runs the one it names."""
    read_name, write_name = _mcp_wrapper_names()
    return str(
        _bridge.call(
            'called_tool',
            {
                'name': str(name or ''),
                'arguments': arguments,
                'mcp_read_tool_name': read_name,
                'mcp_write_tool_name': write_name,
            },
            sanitize=True,
        )
    )


def requirement_scope(name: str, arguments: Any) -> str:
    """The calls that meet the same requirement as this one."""
    read_name, write_name = _mcp_wrapper_names()
    return str(
        _bridge.call(
            'requirement_scope',
            {
                'name': str(name or ''),
                'arguments': arguments,
                'mcp_read_tool_name': read_name,
                'mcp_write_tool_name': write_name,
            },
            sanitize=True,
        )
    )


def user_action_requirement(
        name: str, arguments: Any, content: Any) -> UserActionRequirement | None:
    """The requirement one tool result declares, or None."""
    from lib.mcp.result_content import MCPToolResult
    if not isinstance(content, MCPToolResult) or not content.is_error:
        return None
    if not isinstance(content.structured_json, str):
        return None
    read_name, write_name = _mcp_wrapper_names()
    res = _bridge.call(
        'parse_user_action_requirement',
        {
            'name': str(name or ''),
            'arguments': arguments,
            'structured_json': content.structured_json,
            'mcp_read_tool_name': read_name,
            'mcp_write_tool_name': write_name,
        },
        sanitize=True,
    )
    if not isinstance(res, dict):
        return None
    return UserActionRequirement(
        scope=str(res['scope']),
        tool=str(res['tool']),
        error_code=str(res['error_code']),
        required_action=str(res['required_action']),
        model_action=str(res['model_action']),
        message=str(res['message']),
    )


def awaiting_user_action_result(
        requirement: UserActionRequirement) -> ToolResultEnvelopeV2:
    """The typed result of a call not sent because of ``requirement``."""
    code = requirement.error_code or 'a typed error'
    action = requirement.required_action or 'an action only the user can take'
    failure = typed_tool_error(
        AWAITING_USER_ACTION_CODE, retryable=False,
        message=(f'Not sent: {requirement.tool} returned {code} earlier in this Turn, and '
                 f'that error requires the user ({action}) before calls to '
                 f'{requirement.scope} can succeed.'),
        next_action=('Tell the user what is required. This Turn ends here; new user input '
                     'lifts the wait.'))
    return replace(failure, items=({'userAction': requirement.to_dict()},)).with_visible_bytes()


__all__ = [
    'AWAITING_USER_ACTION_CODE',
    'MODEL_ACTIONS_THAT_ASK_THE_USER',
    'UserActionRequirement',
    'awaiting_user_action_result',
    'called_tool',
    'requirement_scope',
    'user_action_requirement',
]
