"""Accepted conversation identity and explicitly admitted owner actions.

All identity/capability validation, binding, and filtering execute in the
pure-Rust `tofu-conversation-sync` engine.
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
import json
from pathlib import Path
from typing import Any

from lib.conversation_sync import _rust_bridge as _rb
from lib.identity import PrincipalContext, require_user_id

_ROOT = Path(__file__).resolve().parents[2]
_CONTRACT = json.loads((_ROOT / "contracts" / "conversation_execution_identity_v1.json").read_text())
WORKER_EXECUTION_CONFIG_KEY = json.loads(
    (_ROOT / "contracts" / "worker_job_lifecycle_v1.json").read_text()
)["conversationExecutionWitness"]["configKey"]
EXECUTION_IDENTITY_CONFIG_KEY = _CONTRACT["configKey"]
RESERVED_EXECUTION_FIELDS = frozenset(_CONTRACT["reservedConfigFields"]) | {WORKER_EXECUTION_CONFIG_KEY}
_RESERVED_SORTED = sorted(RESERVED_EXECUTION_FIELDS)
REVIEW_SOURCE_CONFIG_KEY = _CONTRACT["reviewSource"]["configKey"]
REVIEW_SOURCE_SCHEMA = _CONTRACT["reviewSource"]["schema"]
_CAPABILITY_FIELD = _CONTRACT["optionalCapabilityField"]
_BINDING_FIELD = _CONTRACT["capabilityBindingField"]
_BINDING_FIELDS = tuple(_CONTRACT["capabilityBindingFields"])
_RESTORE_KEYS = (
    EXECUTION_IDENTITY_CONFIG_KEY, "_turnPrincipalKind", "_attended", "_unattended",
    "_principal", "_principalContext", "_conversationExecutionAdmission", "_turnPrincipalTenantId",
)
_CONTRACT_PAYLOAD = {**_CONTRACT, "workerExecutionConfigKey": WORKER_EXECUTION_CONFIG_KEY}
_CONTRACT_EPOCH, _CONTRACT_ID = -1, 0
_ei = _rb.op("execution_identity")
_enc = _rb.encode_for_validation


def _contract_id() -> int:
    global _CONTRACT_EPOCH, _CONTRACT_ID
    epoch = _rb.daemon_epoch()
    if _CONTRACT_EPOCH != epoch or not _CONTRACT_ID:
        _CONTRACT_ID = int(_ei("register_contract", contract=_CONTRACT_PAYLOAD))
        _CONTRACT_EPOCH = _rb.daemon_epoch()
    return _CONTRACT_ID


@dataclass(frozen=True, slots=True)
class ManualDetectAdmission:
    """Exact action authority bound to the original executor and principal."""

    task_id: str
    principal: PrincipalContext
    conversation_id: str
    turn_id: str
    attempt_id: str

    def verify_current(self, *, require_live_worker=False) -> None:
        verify_durable_detect(
            self.principal, self.conversation_id, self.turn_id, self.attempt_id,
            running_task_id=self.task_id, require_live_worker=require_live_worker,
        )


def public_execution_fields(value: Mapping[str, Any]) -> dict[str, Any]:
    """Drop private execution authority without inspecting untrusted values."""
    if not isinstance(value, Mapping):
        raise AttributeError(f"'{type(value).__name__}' object has no attribute 'items'")
    if _rb.native_ext is not None:
        return dict(_rb.native_ext.public_execution_fields(dict(value), _RESERVED_SORTED))
    return _rb.filter_mapping_keys(
        value, op="execution_identity", action="public_execution_fields",
        payload_key="value", excluded_key="reserved_keys", excluded=_RESERVED_SORTED,
    )


def bind_accepted_capabilities(config, conversation_id, turn_id, attempt_id):
    """Consume an issuance marker atomically with durable Attempt creation."""
    if _rb.native_ext is not None:
        return _rb.native_ext.bind_accepted_capabilities(
            config, EXECUTION_IDENTITY_CONFIG_KEY, _BINDING_FIELD,
            list(_BINDING_FIELDS), conversation_id, turn_id, attempt_id,
        )
    if not isinstance(config, dict):
        return config
    envelope = config.get(EXECUTION_IDENTITY_CONFIG_KEY)
    probe = {
        EXECUTION_IDENTITY_CONFIG_KEY: (
            {_BINDING_FIELD: None if envelope.get(_BINDING_FIELD) is None else True}
            if isinstance(envelope, dict) and _BINDING_FIELD in envelope
            else ({"_other": True} if isinstance(envelope, dict) else _enc(envelope))
        )
    } if EXECUTION_IDENTITY_CONFIG_KEY in config else {}
    res = _ei(
        "bind_accepted_capabilities", config=probe, envelope_key=EXECUTION_IDENTITY_CONFIG_KEY,
        binding_field=_BINDING_FIELD, binding_fields=list(_BINDING_FIELDS), identities=["", "", ""],
    )
    if not res["changed"]:
        return config
    bound = dict(zip(_BINDING_FIELDS, (conversation_id, turn_id, attempt_id)))
    return {**config, EXECUTION_IDENTITY_CONFIG_KEY: {**envelope, _BINDING_FIELD: bound}}


def capture_execution_identity(
    config: Mapping[str, Any], user_id: Any, principal: PrincipalContext | None,
    *, issue_capabilities: bool = False,
) -> dict[str, Any]:
    """Discard client authority and freeze the authenticated minimal identity."""
    owner = require_user_id(user_id, context="conversation task admission")
    if principal is None:
        principal = PrincipalContext.user(subject_id=f"user:{owner}", owner_user_id=owner)
    if not isinstance(principal, PrincipalContext) or principal.require_owner() != owner:
        raise PermissionError("Conversation task principal does not match its owner")
    accepted = public_execution_fields(config)
    probe = {"externalRuntime": _enc(accepted["externalRuntime"])} if "externalRuntime" in accepted else {}
    try:
        stamped = _ei(
            "capture", contract_id=_contract_id(), config=probe, owner=owner,
            principal_kind=principal.kind, subject_id=principal.subject_id,
            tenant_id=principal.tenant_id, principal_scopes=list(principal.scopes),
            issue_capabilities=bool(issue_capabilities),
        )
    except ValueError as err:
        raise PermissionError(str(err)) from None
    accepted["_turnPrincipalTenantId"] = stamped["_turnPrincipalTenantId"]
    accepted[EXECUTION_IDENTITY_CONFIG_KEY] = stamped[EXECUTION_IDENTITY_CONFIG_KEY]
    return accepted


def _restore_slice(config: Mapping[str, Any]) -> dict[str, Any]:
    return {k: _enc(config[k]) for k in _RESTORE_KEYS if k in config}


def restore_execution_identity(config: Mapping[str, Any]) -> tuple[PrincipalContext, bool]:
    """Validate a durable accepted envelope; malformed presence never defaults."""
    owner = require_user_id(config.get("_turnOwnerUserId"), context="conversation executor")
    if "_projectDispatchAdmission" in config:
        from lib.project_dispatch.admission import restore_dispatch_identity
        return restore_dispatch_identity(config)
    try:
        payload = _ei("validate_restore", contract_id=_contract_id(), config=_restore_slice(config), owner=owner)
    except ValueError as err:
        raise PermissionError(str(err)) from None
    return PrincipalContext.from_payload(payload), True


def verify_durable_detect(
    principal, conversation_id, turn_id, attempt_id, *,
    running_task_id=None, require_live_worker=False,
):
    restored = read_durable_detect(
        principal.require_owner(), conversation_id, turn_id, attempt_id,
        running_task_id=running_task_id, require_live_worker=require_live_worker,
    )
    if restored != principal:
        raise PermissionError("Detect principal differs from accepted authority")


def read_durable_detect(
    owner, conversation_id, turn_id, attempt_id, *,
    running_task_id=None, require_live_worker=False,
):
    from lib.turn_lifecycle import LifecycleNotFound, get_attempt, get_turn
    try:
        attempt = get_attempt(attempt_id, user_id=owner, include_execution_config=True)
        turn = get_turn(conversation_id, turn_id, user_id=owner, include_projection=False)
    except LifecycleNotFound as exc:
        raise PermissionError("Detect attempt is not owned or no longer exists") from exc
    try:
        _ei("validate_durable_detect", contract_id=_contract_id(), attempt=_enc(attempt),
            turn=_enc(turn), conversation_id=conversation_id, turn_id=turn_id,
            attempt_id=attempt_id, running_task_id=running_task_id)
    except ValueError as err:
        raise PermissionError(str(err)) from None
    restored, attended = restore_execution_identity({
        **(attempt.get("config") or {}), "_turnOwnerUserId": owner, "_turnId": turn_id, "_attemptId": attempt_id,
    })
    if attended is not True:
        raise PermissionError("Detect attempt is not attended")
    if require_live_worker:
        _require_uncancelled_detect_worker(attempt, restored)
    return restored


def _require_uncancelled_detect_worker(attempt, principal):
    import time
    from lib.storage import get_storage_client
    task_id, client = attempt["taskId"], get_storage_client()
    job = client.query("worker_job.get", {"user_id": principal.require_owner(), "task_id": task_id})
    try:
        claim = _ei("validate_detect_worker_job", contract_id=_contract_id(), attempt=_enc(attempt),
                    job=_enc(job) if job is not None else None, principal_tenant_id=principal.tenant_id or "")
        state = client.query("worker_job.claim_state", {"task_id": task_id, **claim, "now_ms": time.time_ns() // 1_000_000})
        _ei("validate_detect_claim_state", state=_enc(state) if isinstance(state, Mapping) else None)
    except ValueError as err:
        raise PermissionError(str(err)) from None


def restore_manual_detect_admission(
    config: Mapping[str, Any], principal: PrincipalContext, conversation_id: str,
) -> tuple[str, str, str] | None:
    if "_projectDispatchAdmission" in config:
        return None
    probe = {k: _enc(config[k]) for k in (EXECUTION_IDENTITY_CONFIG_KEY, "_turnId", "_attemptId") if k in config}
    try:
        binding = _ei("extract_manual_detect_binding", contract_id=_contract_id(),
                      config=probe, conversation_id=conversation_id)
    except ValueError as err:
        raise PermissionError(str(err)) from None
    if binding is None:
        return None
    conv_id, turn_id, attempt_id = binding
    verify_durable_detect(principal, conv_id, turn_id, attempt_id)
    return conv_id, turn_id, attempt_id


def has_external_runtime_antigravity_admission(
    config: Mapping[str, Any], principal: PrincipalContext, conversation_id: str = "",
) -> bool:
    if "_projectDispatchAdmission" in config or not isinstance(conversation_id, str):
        return False
    try:
        owner = require_user_id(config.get("_turnOwnerUserId"), context="conversation executor")
    except (PermissionError, TypeError, ValueError):
        return False
    probe = {**_restore_slice(config), **{k: _enc(config[k]) for k in ("_turnId", "_attemptId") if k in config}}
    return bool(_ei(
        "has_antigravity_admission", contract_id=_contract_id(), config=probe, owner=owner,
        expected_principal=principal.to_payload(), conversation_id=conversation_id,
    ))
