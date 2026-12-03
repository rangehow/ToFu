"""Accepted conversation identity and explicitly admitted owner actions."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
import time
from typing import Any

from lib.conversation_sync import _rust_bridge as _rb
from lib.identity import PrincipalContext, require_user_id

_ROOT = str(Path(__file__).resolve().parents[2])
_ei, _enc, _pick = _rb.op("execution_identity"), _rb.encode_for_validation, _rb.pick
_CONTRACT_EPOCH, _CONTRACT_ID = -1, 0


def _load_contract() -> dict[str, Any]:
    global _CONTRACT_EPOCH, _CONTRACT_ID
    res = _ei("load_contract", repo_root=_ROOT)
    _CONTRACT_ID, _CONTRACT_EPOCH = int(res["id"]), _rb.daemon_epoch()
    return res["meta"]


_META = _load_contract()
WORKER_EXECUTION_CONFIG_KEY: str = _META["workerExecutionConfigKey"]
EXECUTION_IDENTITY_CONFIG_KEY: str = _META["configKey"]
RESERVED_EXECUTION_FIELDS: frozenset[str] = frozenset(_META["reservedConfigFields"])
_RESERVED_SORTED = sorted(RESERVED_EXECUTION_FIELDS)
REVIEW_SOURCE_CONFIG_KEY: str = _META["reviewSourceConfigKey"]
REVIEW_SOURCE_SCHEMA: Any = _META["reviewSourceSchema"]
_BINDING_FIELD: str = _META["bindingField"]
_BINDING_FIELDS: tuple[str, ...] = tuple(_META["bindingFields"])
_RESTORE_KEYS = (
    EXECUTION_IDENTITY_CONFIG_KEY, "_turnPrincipalKind", "_attended", "_unattended",
    "_principal", "_principalContext", "_conversationExecutionAdmission", "_turnPrincipalTenantId",
)


def _contract_id() -> int:
    if _CONTRACT_EPOCH != _rb.daemon_epoch() or not _CONTRACT_ID:
        _load_contract()
    return _CONTRACT_ID


def _ei_perm(action: str, **kwargs: Any) -> Any:
    try:
        return _ei(action, **kwargs)
    except ValueError as err:
        raise PermissionError(str(err)) from None


@dataclass(frozen=True, slots=True)
class ManualDetectAdmission:
    task_id: str
    principal: PrincipalContext
    conversation_id: str
    turn_id: str
    attempt_id: str

    def verify_current(self, *, require_live_worker=False) -> None:
        verify_durable_detect(self.principal, self.conversation_id, self.turn_id, self.attempt_id, running_task_id=self.task_id, require_live_worker=require_live_worker)


def public_execution_fields(value: Mapping[str, Any]) -> dict[str, Any]:
    if not isinstance(value, Mapping):
        raise AttributeError(f"'{type(value).__name__}' object has no attribute 'items'")
    if _rb.native_ext is not None:
        return dict(_rb.native_ext.public_execution_fields(dict(value), _RESERVED_SORTED))
    return _rb.filter_mapping_keys(value, op="execution_identity", action="public_execution_fields", payload_key="value", excluded_key="reserved_keys", excluded=_RESERVED_SORTED)


def bind_accepted_capabilities(config, conversation_id, turn_id, attempt_id):
    if _rb.native_ext is not None:
        return _rb.native_ext.bind_accepted_capabilities(config, EXECUTION_IDENTITY_CONFIG_KEY, _BINDING_FIELD, list(_BINDING_FIELDS), conversation_id, turn_id, attempt_id)
    if not isinstance(config, dict):
        return config
    env = config.get(EXECUTION_IDENTITY_CONFIG_KEY)
    probe = ({EXECUTION_IDENTITY_CONFIG_KEY: ({_BINDING_FIELD: None if env.get(_BINDING_FIELD) is None else True} if isinstance(env, dict) and _BINDING_FIELD in env else ({"_other": True} if isinstance(env, dict) else _enc(env)))}
             if EXECUTION_IDENTITY_CONFIG_KEY in config else {})
    if not _ei("bind_accepted_capabilities", config=probe, envelope_key=EXECUTION_IDENTITY_CONFIG_KEY, binding_field=_BINDING_FIELD, binding_fields=list(_BINDING_FIELDS), identities=["", "", ""])["changed"]:
        return config
    return {**config, EXECUTION_IDENTITY_CONFIG_KEY: {**env, _BINDING_FIELD: dict(zip(_BINDING_FIELDS, (conversation_id, turn_id, attempt_id)))}}


def capture_execution_identity(config: Mapping[str, Any], user_id: Any, principal: PrincipalContext | None, *, issue_capabilities: bool = False) -> dict[str, Any]:
    owner = require_user_id(user_id, context="conversation task admission")
    principal = principal or PrincipalContext.user(subject_id=f"user:{owner}", owner_user_id=owner)
    if not isinstance(principal, PrincipalContext) or principal.require_owner() != owner:
        raise PermissionError("Conversation task principal does not match its owner")
    accepted = public_execution_fields(config)
    stamped = _ei_perm(
        "capture", contract_id=_contract_id(), config=_pick(accepted, "externalRuntime"), owner=owner,
        principal_kind=principal.kind, subject_id=principal.subject_id, tenant_id=principal.tenant_id,
        principal_scopes=list(principal.scopes), issue_capabilities=bool(issue_capabilities),
    )
    accepted["_turnPrincipalTenantId"], accepted[EXECUTION_IDENTITY_CONFIG_KEY] = stamped["_turnPrincipalTenantId"], stamped[EXECUTION_IDENTITY_CONFIG_KEY]
    return accepted


def restore_execution_identity(config: Mapping[str, Any]) -> tuple[PrincipalContext, bool]:
    owner = require_user_id(config.get("_turnOwnerUserId"), context="conversation executor")
    if "_projectDispatchAdmission" in config:
        from lib.project_dispatch.admission import restore_dispatch_identity
        return restore_dispatch_identity(config)
    return PrincipalContext.from_payload(_ei_perm("validate_restore", contract_id=_contract_id(), config=_pick(config, *_RESTORE_KEYS), owner=owner)), True


def verify_durable_detect(principal, conversation_id, turn_id, attempt_id, *, running_task_id=None, require_live_worker=False):
    if read_durable_detect(principal.require_owner(), conversation_id, turn_id, attempt_id, running_task_id=running_task_id, require_live_worker=require_live_worker) != principal:
        raise PermissionError("Detect principal differs from accepted authority")


def read_durable_detect(owner, conversation_id, turn_id, attempt_id, *, running_task_id=None, require_live_worker=False):
    from lib.turn_lifecycle import LifecycleNotFound, get_attempt, get_turn
    try:
        attempt = get_attempt(attempt_id, user_id=owner, include_execution_config=True)
        turn = get_turn(conversation_id, turn_id, user_id=owner, include_projection=False)
    except LifecycleNotFound as exc:
        raise PermissionError("Detect attempt is not owned or no longer exists") from exc
    _ei_perm("validate_durable_detect", contract_id=_contract_id(), attempt=_enc(attempt), turn=_enc(turn),
             conversation_id=conversation_id, turn_id=turn_id, attempt_id=attempt_id, running_task_id=running_task_id)
    restored, attended = restore_execution_identity({**(attempt.get("config") or {}), "_turnOwnerUserId": owner, "_turnId": turn_id, "_attemptId": attempt_id})
    if attended is not True:
        raise PermissionError("Detect attempt is not attended")
    if require_live_worker:
        from lib.storage import get_storage_client
        task_id, client = attempt["taskId"], get_storage_client()
        job = client.query("worker_job.get", {"user_id": restored.require_owner(), "task_id": task_id})
        claim = _ei_perm("validate_detect_worker_job", contract_id=_contract_id(), attempt=_enc(attempt), job=_enc(job) if job is not None else None, principal_tenant_id=restored.tenant_id or "")
        state = client.query("worker_job.claim_state", {"task_id": task_id, **claim, "now_ms": time.time_ns() // 1_000_000})
        _ei_perm("validate_detect_claim_state", state=_enc(state) if isinstance(state, Mapping) else None)
    return restored


def restore_manual_detect_admission(config: Mapping[str, Any], principal: PrincipalContext, conversation_id: str) -> tuple[str, str, str] | None:
    if "_projectDispatchAdmission" in config:
        return None
    binding = _ei_perm("extract_manual_detect_binding", contract_id=_contract_id(), config=_pick(config, EXECUTION_IDENTITY_CONFIG_KEY, "_turnId", "_attemptId"), conversation_id=conversation_id)
    if binding is None:
        return None
    conv_id, turn_id, attempt_id = binding
    verify_durable_detect(principal, conv_id, turn_id, attempt_id)
    return conv_id, turn_id, attempt_id


def has_external_runtime_antigravity_admission(config: Mapping[str, Any], principal: PrincipalContext, conversation_id: str = "") -> bool:
    if "_projectDispatchAdmission" in config or not isinstance(conversation_id, str):
        return False
    try:
        owner = require_user_id(config.get("_turnOwnerUserId"), context="conversation executor")
    except (PermissionError, TypeError, ValueError):
        return False
    return bool(_ei("has_antigravity_admission", contract_id=_contract_id(), config=_pick(config, *_RESTORE_KEYS, "_turnId", "_attemptId"),
                    owner=owner, expected_principal=principal.to_payload(), conversation_id=conversation_id))
