"""Owner-bound repository for the durable desktop egress-agent preference."""
from __future__ import annotations

from collections.abc import Callable, Mapping
from typing import Any
import uuid

from lib.identity import require_user_id
from lib.json_store import JsonStoreReadError, read_json
from lib.log import get_logger
from serverctl_pkg._rust_bridge import call as _rust_call, sanitize_json

logger = get_logger(__name__)
_MAX_AGENT_ID_CHARS = 128
_MAX_LEGACY_STORE_BYTES = 1024 * 1024


def _validated_agent_id(value: object) -> str:
    return _rust_call(
        'desktop_egress_pref_validate_agent_id',
        {'value': sanitize_json(value, nonjson_as_null=False)},
    )


def _legacy_agent_id(owner_user_id: int) -> str:
    from lib.config_dir import config_path

    path = config_path("oauth_egress_agents.json")
    try:
        document = read_json(path, default=None, strict=True, max_bytes=_MAX_LEGACY_STORE_BYTES)
    except JsonStoreReadError as exc:
        logger.warning("[EgressPreference] legacy pin import skipped: %s", exc)
        return ""
    res = _rust_call(
        'desktop_egress_pref_extract_legacy',
        {'document': sanitize_json(document, nonjson_as_null=False), 'owner_user_id': owner_user_id},
    )
    if res['warning'] == 'not_object':
        logger.warning("[EgressPreference] legacy pin store is not an object: %s", path)
    elif res['warning'] == 'invalid_pin':
        logger.warning("[EgressPreference] ignored invalid legacy pin for owner %s", owner_user_id)
    return res['agent_id']


class EgressAgentPreferenceRepository:
    """Keep owner injection, migration, and Sidecar operation names together."""

    def __init__(
        self,
        owner_user_id: int,
        *,
        client_factory: Callable[..., Any] | None = None,
    ) -> None:
        self.owner_user_id = require_user_id(
            owner_user_id, context="desktop egress preference owner"
        )
        self._client_factory = client_factory

    def _client(self, *, write: bool = False):
        if self._client_factory is not None:
            return self._client_factory(write=write)
        from lib.storage import get_storage_client
        return get_storage_client(write=write)

    @staticmethod
    def _result_agent_id(result: object) -> str:
        return _rust_call(
            'desktop_egress_pref_result_agent_id',
            {'result': sanitize_json(result, nonjson_as_null=False)},
        )

    def pinned_agent(self) -> str:
        payload = {"owner_user_id": self.owner_user_id}
        result = self._client().query("desktop.egress_agent.get", payload)
        if isinstance(result, Mapping) and result.get("present") is True:
            return self._result_agent_id(result)
        legacy_agent_id = _legacy_agent_id(self.owner_user_id)
        command_id = f"desktop.egress_agent.initialize:{self.owner_user_id}:{uuid.uuid4().hex}"
        initialized = self._client(write=True).command(
            "desktop.egress_agent.initialize",
            {**payload, "agent_id": legacy_agent_id},
            command_id,
        )
        return self._result_agent_id(initialized)

    def set_pinned_agent(self, agent_id: str) -> str:
        normalized = _validated_agent_id(agent_id)
        result = self._client(write=True).command(
            "desktop.egress_agent.set",
            {"owner_user_id": self.owner_user_id, "agent_id": normalized},
            f"desktop.egress_agent.set:{self.owner_user_id}:{uuid.uuid4().hex}",
        )
        return self._result_agent_id(result)


__all__ = ["EgressAgentPreferenceRepository"]
