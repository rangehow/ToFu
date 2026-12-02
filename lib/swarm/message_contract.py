"""Load the sole run-message schema authority; worker narrowing in Rust."""
import json
from pathlib import Path

from lib.swarm._rust_bridge import op as _rust_op

_contracts = _rust_op("contracts")

CONTRACT = json.loads((Path(__file__).resolve().parents[2] /
                       'contracts/swarm_messages_v1.json').read_text())
SEND_AGENT_MESSAGE_TOOL, GET_AGENT_MESSAGES_TOOL = CONTRACT['tools']
LIMITS = CONTRACT['limits']
NAMESPACE = CONTRACT['namespace']


def worker_message_tool(tool: dict) -> dict:
    """Narrow an inherited tool to the contract's same-team worker view."""
    return _contracts("worker_message_tool", tool=tool, contract=CONTRACT)


def worker_message_contracts(documents: dict) -> dict:
    """Keep inherited execution/discovery contracts as narrow as worker wire."""
    return _contracts("worker_message_contracts", documents=documents, contract=CONTRACT)
