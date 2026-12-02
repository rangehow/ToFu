"""Provider API v1, scoped identity, bounded JSON and canonical plan seals."""
from __future__ import annotations
from dataclasses import dataclass, field
from typing import Protocol, Any, Callable
from . import _ops_rust_bridge as _ops_bridge


class EnvironmentError(RuntimeError):
    def __init__(self, code: str, message: str, *, uncertain: bool = False):
        self.code, self.uncertain = code, uncertain
        super().__init__(message)


class ContractBreach(EnvironmentError):
    """A status read proved the owned operation left its sealed plan for good."""
    def __init__(self, code: str, message: str):
        super().__init__(code, message)


def _rpc(op: str, payload: dict[str, Any] | None = None) -> Any:
    try:
        return _ops_bridge.call(op, payload)
    except _ops_bridge.RustRpcError as exc:
        if exc.error_type == "EnvironmentError":
            details = exc.extra.get("details")
            uncertain = bool(details.get("uncertain", False)) if isinstance(details, dict) else False
            raise EnvironmentError(str(exc.extra.get("code") or "invalid"), exc.message, uncertain=uncertain) from None
        raise


def _rpc_json(op: str, payload: dict[str, Any]) -> Any:
    try:
        return _rpc(op, payload)
    except (ValueError, TypeError, RecursionError) as exc:
        raise EnvironmentError("invalid_json", "Finite JSON data is required") from exc


@dataclass(frozen=True)
class Actor:
    owner_id: int
    tenant_id: str = ""
    project_root: str = ""
    def __post_init__(self):
        if type(self.owner_id) is not int or not isinstance(self.tenant_id, str):
            raise EnvironmentError("owner_required", "Authenticated owner is required")
        _rpc("environments.validate_actor", {"owner_id": self.owner_id, "tenant_id": self.tenant_id})
    @property
    def scope(self) -> str:
        return _rpc("environments.validate_actor", {"owner_id": self.owner_id, "tenant_id": self.tenant_id})["scope"]


@dataclass(frozen=True)
class Snapshot:
    state: str
    connection: dict[str, Any] = field(default_factory=dict)
    message: str = ""
    def __post_init__(self):
        if not isinstance(self.state, str) or not isinstance(self.message, str):
            raise EnvironmentError("provider_protocol", "Invalid provider status")
        _rpc_json("environments.validate_snapshot",
                  {"state": self.state, "connection": self.connection, "message": self.message})


class Provider(Protocol):
    provider_id: str
    def catalog(self, actor: Actor, project: str, query: str) -> dict: ...
    def validate(self, actor: Actor, spec: dict) -> dict: ...
    def create_image(self, actor: Actor, spec: dict, operation_id: str) -> str: ...
    def start_build(self, actor: Actor, spec: dict, image_id: str, operation_id: str, *, admission: dict) -> None: ...
    def image_status(self, actor: Actor, spec: dict, image_id: str, operation_id: str) -> Snapshot: ...
    def create_workspace(self, actor: Actor, spec: dict, image_id: str, operation_id: str) -> str: ...
    def activate_workspace(self, actor: Actor, spec: dict, workspace_id: str, operation_id: str) -> bool: ...
    def workspace_status(self, actor: Actor, spec: dict, workspace_id: str, operation_id: str) -> Snapshot: ...
    def reconcile(self, actor: Actor, record: dict) -> dict | None: ...


ProviderResolver = Callable[[Actor, str], Provider]


def canonical(value: Any) -> bytes:
    return _rpc_json("environments.canonical", {"value": value}).encode("utf-8")


def seal(value: Any) -> str:
    return _rpc_json("environments.seal", {"value": value})


def validate_spec(value: dict) -> dict:
    return _rpc_json("environments.validate_spec", {"value": value})
