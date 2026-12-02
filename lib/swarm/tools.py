"""lib/swarm/tools.py — Tool definitions for the async swarm protocol (Rust-backed)."""

from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.message_contract import GET_AGENT_MESSAGES_TOOL, SEND_AGENT_MESSAGE_TOOL
from lib.tools.poll import POLL_WAIT_CAP_S

_reg = _rust_op("registry")

TEAM_MESSAGE_TOOL_NAMES = frozenset(
    tool['function']['name']
    for tool in (SEND_AGENT_MESSAGE_TOOL, GET_AGENT_MESSAGES_TOOL)
)

SUB_AGENT_DENYLIST = frozenset(_reg("constants")["SUB_AGENT_DENYLIST"])

STORE_ARTIFACT_TOOL, READ_ARTIFACT_TOOL, LIST_ARTIFACTS_TOOL = _reg("artifact_tool_schemas")
ARTIFACT_TOOLS = [STORE_ARTIFACT_TOOL, READ_ARTIFACT_TOOL, LIST_ARTIFACTS_TOOL]
ARTIFACT_TOOL_NAMES = frozenset(tool['function']['name'] for tool in ARTIFACT_TOOLS)


def _build_spawn_agents_description() -> str:
    """Build the spawn_agents tool description with the live role catalogue."""
    from lib.swarm.registry import format_role_catalogue
    return _reg(
        "build_spawn_agents_description",
        role_catalogue=format_role_catalogue(),
        denylist=sorted(SUB_AGENT_DENYLIST),
        poll_wait_cap_s=int(POLL_WAIT_CAP_S),
    )


_CONTROL_SCHEMAS = _reg(
    "build_control_tool_schemas",
    spawn_description=_build_spawn_agents_description(),
)
SPAWN_AGENTS_TOOL = _CONTROL_SCHEMAS["spawn_agents"]
AWAIT_AGENTS_TOOL = _CONTROL_SCHEMAS["await_agents"]
GET_AGENT_RESULT_TOOL = _CONTROL_SCHEMAS["get_agent_result"]

MASTER_TOOLS = [
    SPAWN_AGENTS_TOOL,
    GET_AGENT_RESULT_TOOL,
    STORE_ARTIFACT_TOOL,
    READ_ARTIFACT_TOOL,
    LIST_ARTIFACTS_TOOL,
    SEND_AGENT_MESSAGE_TOOL,
    GET_AGENT_MESSAGES_TOOL,
]

SUB_AGENT_TOOLS = list(ARTIFACT_TOOLS)

SWARM_CONTROL_TOOL_NAMES = frozenset({
    'send_agent_message', 'get_agent_messages',
    'spawn_agents', 'await_agents', 'get_agent_result',
})

SWARM_TOOL_NAMES = frozenset({
    'send_agent_message', 'get_agent_messages',
    'spawn_agents', 'await_agents', 'get_agent_result',
    'store_artifact', 'read_artifact', 'list_artifacts',
})
