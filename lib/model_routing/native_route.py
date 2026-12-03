"""Read-only v2 route binding for the owned native process host.

Transport validation, candidate admissibility, payload assembly, template
checks, and tool sanitization delegate to pure Rust via ``_rust_bridge``.
"""

from __future__ import annotations

import asyncio
from contextlib import ExitStack
from dataclasses import dataclass, field
from functools import partial
import inspect
import json
from pathlib import Path
import sys
import threading
from typing import Any, Callable, Mapping

from lib.agent_core.native_process import (
    ApprovalPolicy, CheckpointPolicy, NativeProcessClient,
    ProgressPolicy, RoundPolicy, TerminalPolicy, TextDelta, ToolCallback,
)
from lib.identity import PrincipalContext
from lib.model_routing._rust_bridge import call as _rust_call

from .domain import ModelRoutingError, NativeModelSelection
from .repository import OwnerBoundary, RepositoryPort
from .routing import RoutePolicy, compile_candidates

ROUTE_OVERRIDE_FIELDS = frozenset({
    "endpoint", "headers", "template", "provider_protocol",
    "responses_reasoning_replay", "responses_profile", "oauth",
    "secret_reference", "_credential_resolver", "chat_preserve_text_parts",
    "codex_account_fingerprints",
})


class NativeRouteError(ModelRoutingError):
    def __init__(self, kind):
        super().__init__("Native routed execution refused", kind=kind)


@dataclass(frozen=True, slots=True)
class Result:
    event: dict
    route: dict


@dataclass(frozen=True, slots=True, kw_only=True)
class NativeCredentialRequest:
    """Selected credential/destination proof for a joined owner-aware resolver."""

    principal: PrincipalContext
    task_id: str
    attempt_ordinal: int
    credential_id: str
    provider_id: str
    offering_id: str
    connection_id: str
    deployment_id: str
    secret_reference: str = field(repr=False)
    subscription: str
    endpoint: str
    wire_model: str
    cache_affinity_key: str
    extra_headers_json: bytes = field(repr=False)
    cancelled: threading.Event = field(repr=False)
    route_binding_sha256: str = ""

    @property
    def extra_headers(self):
        return json.loads(self.extra_headers_json)


def route_binding_sha256(metadata):
    """Freeze selected route semantics; unrelated aggregate revisions may advance."""
    return str(_rust_call("route_binding_sha256", {"metadata": dict(metadata)}))


_ISSUED = object()


class Route:
    """Single-use owner-bound route carrier; secrets are excluded from repr."""

    __slots__ = ("_owner", "_public", "_private", "_lock", "_credential_resolver")

    def __init__(self, owner, public, private, byte_limit, *, _proof=None, credential_resolver=None):
        if _proof is not _ISSUED:
            raise NativeRouteError("native_route_not_compiled")
        self._owner = owner
        self._public = json.dumps(public, allow_nan=False, ensure_ascii=False).encode()
        self._private = json.dumps(private, allow_nan=False, ensure_ascii=False).encode()
        if len(self._public) + len(self._private) > byte_limit:
            raise NativeRouteError("native_route_bytes")
        self._lock = threading.Lock()
        self._credential_resolver = credential_resolver

    def __repr__(self):
        return f"NativeRoute(owner_user_id={self._owner})"

    def close(self):
        with self._lock:
            self._private = None
            self._credential_resolver = None

    def consume(self, principal: PrincipalContext):
        if principal.require_owner(context="native route") != self._owner:
            raise NativeRouteError("native_route_owner")
        public = json.loads(self._public)
        if public.get("tenant_id", "") != (principal.tenant_id or ""):
            raise NativeRouteError("native_route_owner")
        with self._lock:
            if self._private is None:
                raise NativeRouteError("native_route_consumed")
            private, self._private = self._private, None
            resolver, self._credential_resolver = self._credential_resolver, None
        decoded = json.loads(private)
        if resolver is not None:
            decoded["_credential_resolver"] = resolver
        return public, decoded


def _candidate_wire_dict(c) -> dict[str, Any]:
    return {
        "model": c.model, "provider": c.provider, "provider_access": c.provider_access,
        "offering": c.offering, "deployment": c.deployment, "connection": c.connection,
        "credential": c.credential, "codex_account_fingerprints": list(c.codex_account_fingerprints),
    }


def compile_native_route(
    repository: RepositoryPort,
    boundary: OwnerBoundary,
    selection: NativeModelSelection,
    *,
    policy: RoutePolicy | None = None,
    byte_limit: int = 8 * 1024 * 1024,
    credential_resolver=None,
    expected_route_identity: Mapping | None = None,
    bind_credential_resolver=None,
) -> Route:
    if type(byte_limit) is not int or byte_limit <= 0:
        raise NativeRouteError("native_route_bytes")
    authority = repository.get(boundary)
    if authority.boundary != boundary:
        raise NativeRouteError("native_route_owner")
    if expected_route_identity is not None and (
        not isinstance(expected_route_identity, Mapping)
        or expected_route_identity.get("revision") != authority.revision
    ):
        raise NativeRouteError("native_route_changed")
    candidates = compile_candidates(authority.document, selection, policy=policy, max_candidates=None)
    cand_dicts = [_candidate_wire_dict(c) for c in candidates]
    try:
        prep = _rust_call("native_route_prepare", {
            "candidates": cand_dicts,
            "owner_user_id": boundary.owner_user_id,
            "tenant_id": boundary.tenant_id,
            "revision": authority.revision,
            "resolver_present": callable(credential_resolver),
            "expected_route_identity": None if expected_route_identity is None else dict(expected_route_identity),
        })
    except UnicodeEncodeError as exc:
        raise NativeRouteError("native_route_headers") from exc

    chosen_dict = cand_dicts[int(prep["chosen_index"])]
    oauth_selected = bool(prep["oauth_selected"])
    reference = str(prep["secret_reference"] or "")
    secret_plaintext = repository.resolve_secret(boundary, reference) if reference else None

    responses_replay = False
    if prep["protocol"] == "openai_responses":
        from lib.llm.route_features import route_feature
        responses_replay = route_feature(
            prep["metadata"]["inference_profile"], "responses_reasoning_replay",
            protocol="openai_responses", oauth="codex" if oauth_selected else "",
        ) is True
    chat_preserve: bool | None = None
    if prep["protocol"] == "openai":
        from lib.llm.cache import _gateway_honors_cache_markers
        chat_preserve = bool(_gateway_honors_cache_markers(prep["wire_model"]))

    from lib.llm_dispatch.discovery._url import _local_cidrs
    built = _rust_call("native_route_finalize", {
        "candidate": chosen_dict,
        "base_url": prep["base_url"],
        "headers": prep["headers"],
        "metadata": prep["metadata"],
        "secret_plaintext": secret_plaintext,
        "owner_user_id": boundary.owner_user_id,
        "tenant_id": boundary.tenant_id,
        "revision": authority.revision,
        "local_cidrs": [str(net) for net in _local_cidrs()],
        "responses_reasoning_replay": responses_replay,
        "chat_preserve_text_parts": chat_preserve,
    })
    if oauth_selected and bind_credential_resolver is not None:
        credential_resolver = bind_credential_resolver(authority)
    return Route(
        boundary.owner_user_id, built["metadata"], built["private"], byte_limit,
        _proof=_ISSUED, credential_resolver=credential_resolver if oauth_selected else None,
    )


def _clone(value: Any) -> Any:
    return json.loads(json.dumps(value))


async def run_native_route(
    client: NativeProcessClient,
    route: Route,
    configuration: Mapping[str, Any],
    *,
    prepare_template: Callable[[dict], Mapping[str, Any]],
    callbacks: Mapping[str, ToolCallback],
    working_directory: Path,
    round_policy: RoundPolicy | None = None,
    progress_policy: ProgressPolicy | None = None,
    checkpoint_policy: CheckpointPolicy | None = None,
    terminal_policy: TerminalPolicy | None = None,
    on_text: Callable[[TextDelta], Any] | None = None,
    approval_policy: ApprovalPolicy | None = None,
    bind_round_policy: Callable[[dict, dict, dict], None] | None = None,
    model_policy=None,
    stop_signal=None,
    prepare_model_counter=None,
    prepare_wire_tools=None,
) -> Result:
    """Bind trusted prepared generation parameters; Rust owns the model loop."""
    if ROUTE_OVERRIDE_FIELDS & configuration.keys():
        raise NativeRouteError("native_route_override")
    owner = client.principal.require_owner(context="native routed host")
    if type(configuration.get("owner_user_id")) is not int or configuration["owner_user_id"] != owner:
        raise NativeRouteError("native_route_owner")
    metadata, private = route.consume(client.principal)
    scopes = None
    try:
        raw_template = dict(prepare_template(_clone(metadata)))
        template = dict(_rust_call("native_route_validate_template", {
            "template": raw_template,
            "wire_model": metadata["wire_model"],
            "max_output_tokens": int(metadata["max_output_tokens"] or 0),
        }))
        resolver = private.pop("_credential_resolver", None)
        subscription = private.pop("oauth", None)
        reference = private.pop("secret_reference", None)
        account_fingerprints = tuple(private.pop("codex_account_fingerprints", ()))
        reject_http_401 = getattr(resolver, "reject_http_401", None)
        if subscription is not None:
            if not callable(resolver) or not callable(getattr(model_policy, "bind_credentials", None)):
                raise NativeRouteError("native_route_credential_binding")
            if account_fingerprints:
                from lib.oauth.native_credentials import resolve_scoped_native_headers
                resolver = partial(resolve_scoped_native_headers, resolver, account_fingerprints)
            scopes = ExitStack()
            cache_key = scopes.enter_context(model_policy.bind_credentials(
                principal=client.principal, task_id=configuration.get("task_id"), metadata=metadata,
                subscription=subscription, secret_reference=reference, endpoint=private["endpoint"],
                extra_headers=private["headers"], resolver=resolver,
            ))
            from lib.llm.route_features import route_feature
            if route_feature(metadata["inference_profile"], "responses_prompt_cache",
                             protocol=metadata["protocol"], oauth=subscription) is True:
                if "prompt_cache_key" in template and template["prompt_cache_key"] != cache_key:
                    raise NativeRouteError("native_route_cache_binding")
                template["prompt_cache_key"] = cache_key
            elif "prompt_cache_key" in template:
                raise NativeRouteError("native_route_cache_binding")
        if getattr(model_policy, "pricing_resolver", None) is not None:
            if (configuration.get("model_control") or {}).get("pricing") is not True or not callable(getattr(model_policy, "bind_pricing", None)):
                raise NativeRouteError("native_route_pricing_binding")
            scopes = scopes or ExitStack()
            scopes.enter_context(model_policy.bind_pricing(
                principal=client.principal, task_id=configuration.get("task_id"), metadata=metadata,
            ))
        bind_cost = getattr(round_policy, "bind_pricing_route", None)
        if callable(bind_cost):
            bind_cost(_clone(metadata))
        wire_tools = None
        if prepare_wire_tools is not None:
            if not callable(prepare_wire_tools) or "wire_tools" in configuration:
                raise NativeRouteError("native_route_wire_binding")
            from lib.llm.route_features import native_route_tool_profile
            wire_metadata = _clone(metadata)
            wire_metadata["inference_profile"] = native_route_tool_profile(wire_metadata.get("inference_profile"))
            wire_tools = prepare_wire_tools(wire_metadata, _clone(template), _clone(configuration.get("tools") or {}))
            if inspect.isawaitable(wire_tools):
                wire_tools = await wire_tools
            if not isinstance(wire_tools, list):
                raise NativeRouteError("native_route_wire_binding")
            wire_tools = list(_rust_call("native_route_strip_wire_tools", {"wire_tools": wire_tools}))
        binding_template = dict(template, tools=wire_tools) if wire_tools is not None else template
        if bind_round_policy is not None:
            if bind_round_policy(_clone(metadata), _clone(binding_template), _clone(configuration.get("tools") or {})) is not None:
                raise NativeRouteError("native_route_policy_binding")
        config = dict(configuration, **private, template=template)
        if wire_tools is not None:
            config["wire_tools"] = wire_tools
        if prepare_model_counter is not None:
            if not callable(prepare_model_counter):
                raise NativeRouteError("native_route_counter_binding")
            config["model_counter"] = prepare_model_counter(
                _clone(metadata), _clone(template), _clone(configuration.get("model_counter")),
            )
        event = await client.run(
            config, callbacks=callbacks, working_directory=working_directory,
            round_policy=round_policy, progress_policy=progress_policy,
            checkpoint_policy=checkpoint_policy, model_policy=model_policy,
            terminal_policy=terminal_policy, on_text=on_text,
            approval_policy=approval_policy, stop_signal=stop_signal,
        )
        error = event.get("error")
        if (subscription == "codex" and callable(reject_http_401) and event.get("status") == "error"
                and isinstance(error, dict) and error.get("kind") == "provider_http_status"
                and error.get("statusCode") == 401):
            await asyncio.to_thread(reject_http_401)
        return Result(event, metadata)
    finally:
        primary = sys.exception()
        try:
            if scopes is not None:
                scopes.close()
        except BaseException as cleanup_error:
            if primary is None:
                raise
            primary.add_note("native credential cleanup failed: " + type(cleanup_error).__name__)
        finally:
            private.get("headers", {}).clear()
            private.clear()
