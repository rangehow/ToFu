"""Validate bounded summary failure evidence without retaining request material (Rust-backed)."""

from __future__ import annotations

from collections.abc import Mapping
from typing import TYPE_CHECKING

from lib.tasks_pkg.compaction import _rust_bridge

if TYPE_CHECKING:
    from lib.llm.llm_errors import SubscriptionCredentialUnavailableError

SUMMARY_FAILURE_CODE = "summary_credentials_unavailable"
SUMMARY_FAILURE_CODES = frozenset({
    SUMMARY_FAILURE_CODE, "summary_rate_limited", "summary_provider_unavailable",
    "summary_permission_denied", "summary_route_unavailable", "summary_incomplete",
    "summary_empty", "summary_cancelled", "summary_dispatch_failed",
    "summary_route_revalidation_failed",
})
MAX_SUMMARY_DIAGNOSTIC_COUNT = 2**53 - 1
MAX_SUMMARY_ATTEMPTS = 3
MAX_SUMMARY_ROUTE_ID_LENGTH = 200
SUMMARY_AUTH_ISSUES = frozenset({
    "codex_command_timeout", "codex_command_unavailable",
    "codex_home_storage_full", "codex_home_unavailable",
    "desktop_login_stale", "desktop_login_unavailable", "desktop_disconnected",
    "credential_source_unavailable", "codex_credentials_unreadable",
    "credential_store_unsupported", "invalid_codex_home", "credential_unavailable",
})
SUMMARY_CREDENTIAL_SOURCES = frozenset({"local", "desktop", "tofu_oauth"})
_TRANSIENT_AUTH_ISSUES = frozenset({
    "codex_command_timeout", "codex_command_unavailable",
    "codex_home_storage_full", "codex_home_unavailable",
    "desktop_login_stale", "desktop_login_unavailable", "desktop_disconnected",
    "credential_source_unavailable",
})


def _exact_json_primitives(mapping: dict) -> bool:
    return all(
        type(k) is str and type(v) in (str, int, bool, type(None))
        for k, v in mapping.items()
    )


def validate_summary_failure(value) -> dict | None:
    """Detach safe diagnostics; only the strict credential shape proves unsent auth."""
    if type(value) is not dict or not _exact_json_primitives(value):
        return None
    return _rust_bridge.call("summary_failure_validate", {"value": value})


def classify_summary_failure(error: BaseException, *, provider_completed=False) -> dict:
    """Classify existing typed failures without inspecting text or arbitrary attributes."""
    from lib.llm.llm_errors import PermissionError_, RateLimitError, RetryableAPIError
    from lib.llm.stream_result import UnverifiedProviderStreamError
    from lib.llm_dispatch._api_errors import (
        DispatchNoCapableSlot,
        DispatchRateLimitBudgetExceeded,
    )
    from lib.model_routing.domain import ModelRoutingError
    from lib.tasks_pkg.compaction._layer2._summary_transport import IncompleteSummaryError

    if isinstance(error, (IncompleteSummaryError, UnverifiedProviderStreamError)):
        kind = "incomplete"
    elif isinstance(error, DispatchNoCapableSlot):
        kind = "no_capable_slot"
    elif isinstance(error, ModelRoutingError):
        kind = "model_routing"
    elif isinstance(error, PermissionError_):
        kind = "permission"
    elif isinstance(error, RetryableAPIError):
        kind = "retryable_api"
    elif isinstance(error, RateLimitError):
        kind = "rate_limit"
    else:
        kind = "other"

    status_int = None
    if not provider_completed and kind in ("permission", "retryable_api", "rate_limit"):
        status = error.status_code
        if type(status) is int:
            status_int = status
    is_rl_budget = not provider_completed and isinstance(
        error, DispatchRateLimitBudgetExceeded
    )
    attempts = error.attempts if is_rl_budget else None
    limit = error.limit if is_rl_budget else None

    return _rust_bridge.call(
        "summary_failure_classify",
        {
            "kind": kind,
            "provider_completed": bool(provider_completed),
            "routing_kind": error.kind if (not provider_completed and kind == "model_routing") else None,
            "status_code": status_int,
            "is_gateway": bool(error.is_gateway) if (not provider_completed and kind == "rate_limit") else False,
            "is_quota": bool(error.is_quota) if (not provider_completed and kind == "rate_limit") else False,
            "is_rate_limit_budget_exceeded": is_rl_budget,
            "attempts": attempts if type(attempts) is int else None,
            "limit": limit if type(limit) is int else None,
        },
    )


def validate_summary_attempts(value) -> list[dict]:
    """Return at most three complete valid rows, or nothing for invalid input."""
    if type(value) is not list or any(
        type(row) is not dict or not _exact_json_primitives(row) for row in value
    ):
        return []
    return _rust_bridge.call("summary_attempts_validate", {"value": value})


def _failure_matches_attempts(failure: dict, attempts: list[dict]) -> bool:
    """Only credential recovery needs whole-attempt proof of unsent ingress."""
    return bool(
        _rust_bridge.call(
            "summary_failure_matches_attempts",
            {"failure": failure, "attempts": list(attempts)},
        )
    )


def reconstructed_summary_failure(
    task, *, summary_usage: Mapping | None = None
) -> SubscriptionCredentialUnavailableError | None:
    """Rebuild the existing typed error only for current issued failure evidence."""
    if (
        not isinstance(task, dict)
        or task.get("aborted")
        or not isinstance(summary_usage, Mapping)
    ):
        return None
    from lib.tasks_pkg.compaction._summary_budget import _SummaryAttemptState

    state = task.get("_summaryAttemptBudget")
    if (
        type(state) is not _SummaryAttemptState
        or not state.is_current(task)
        or state.get("_summaryBudgetFailure") != SUMMARY_FAILURE_CODE
        or summary_usage.get("_summaryRequestKey") != state.get("requestKey")
    ):
        return None
    failure, attempts = state.validated_metadata()
    projected_attempts = validate_summary_attempts(summary_usage.get("_summaryAttempts"))
    if (
        failure is None
        or failure.get("code") != SUMMARY_FAILURE_CODE
        or summary_usage.get("_summaryFailure") is not state.projected_failure
        or validate_summary_failure(summary_usage.get("_summaryFailure")) != failure
        or ("_summaryAttempts" in summary_usage and not projected_attempts)
        or projected_attempts != attempts
    ):
        return None
    from lib.llm.llm_errors import SubscriptionCredentialUnavailableError

    return SubscriptionCredentialUnavailableError(
        reason=failure["authIssue"],
        credential_source=failure["credentialSource"],
        transient=failure["authIssue"] in _TRANSIENT_AUTH_ISSUES,
    )


__all__ = [
    "MAX_SUMMARY_ATTEMPTS",
    "SUMMARY_FAILURE_CODE",
    "SUMMARY_FAILURE_CODES",
    "MAX_SUMMARY_DIAGNOSTIC_COUNT",
    "classify_summary_failure",
    "SUMMARY_AUTH_ISSUES",
    "SUMMARY_CREDENTIAL_SOURCES",
    "validate_summary_failure",
    "validate_summary_attempts",
    "reconstructed_summary_failure",
]
