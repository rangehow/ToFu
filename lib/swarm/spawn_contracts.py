"""Structured, templated delegation contracts for ``spawn_agents`` (Rust-backed)."""
from __future__ import annotations

import json
from typing import Any

from lib.swarm._rust_bridge import op as _rust_op

_contracts = _rust_op("contracts")

OUTPUT_SCHEMA_MAX_CHARS = 16384
CONTRACT_ERROR_MAX_CHARS = 300


class SpawnContractError(ValueError):
    """A rejected template or result-schema argument, with its correction."""

    def __init__(self, code: str, message: str, next_action: str):
        super().__init__(message)
        self.code = code
        self.message = message
        self.next_action = next_action


def _raise_if_err(res: dict[str, Any]) -> None:
    if not res.get("ok"):
        raise SpawnContractError(
            res.get("code") or "invalid_spawn_contract",
            res.get("message") or "invalid spawn contract",
            res.get("next_action") or "",
        )


def expand_agent_templates(templates: Any, agents: list) -> list:
    """Return agent definitions with every ``template`` reference expanded."""
    if templates is not None and not isinstance(templates, dict):
        res = _contracts("expand_agent_templates", templates=False, agents=[])
        _raise_if_err(res)
    non_dict_slots: dict[int, Any] = {}
    wire_agents: list[Any] = []
    for idx, agent in enumerate(agents):
        if isinstance(agent, dict):
            wire_agents.append(agent)
        else:
            non_dict_slots[idx] = agent
            wire_agents.append(None)
    res = _contracts(
        "expand_agent_templates",
        templates=templates,
        agents=wire_agents,
    )
    _raise_if_err(res)
    expanded = list(res["agents"])
    for idx, original in non_dict_slots.items():
        expanded[idx] = original
    return expanded


def validate_output_schema(schema: Any) -> dict:
    """Admit a model-supplied result schema: local, bounded, well-formed."""
    if not isinstance(schema, dict):
        _raise_if_err(_contracts("validate_output_schema", schema=None))
    try:
        json.dumps(schema, allow_nan=False)
    except (TypeError, ValueError) as exc:
        raise SpawnContractError(
            "invalid_spawn_contract",
            f"output_schema is not a valid JSON Schema: {exc}"[:CONTRACT_ERROR_MAX_CHARS],
            "Fix the schema so it validates as JSON Schema draft 2020-12.",
        ) from exc
    _raise_if_err(_contracts("validate_output_schema", schema=schema))
    return schema


def canonical_json(value: Any) -> str:
    return _contracts("canonical_json", value=value)


def output_contract_text(schema: dict) -> str:
    """The worker-facing result instruction for one validated schema."""
    return _contracts("output_contract_text", schema=schema)


def parse_structured_answer(text: Any, schema: dict) -> tuple[dict | None, str]:
    """Decode and validate a final answer; return ``(value, '')`` or ``(None, error)``."""
    wire_text = text if isinstance(text, str) else None
    res = _contracts("parse_structured_answer", text=wire_text, schema=schema)
    return res.get("value"), res.get("error", "")
