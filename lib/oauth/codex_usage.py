"""Detect earned Codex usage-limit reset credits without scraping the TUI.

Pure identity hashing, cache normalization/retention, credit detail parsing,
status projection, idempotency-key selection, consume classification, and
cache clear filtering execute in pure Rust via ``packages/tofu-oauth``. This
module owns HTTP transport, file locks, daemon threads, and push publication.
"""

from __future__ import annotations

import json
import os
import threading
import time
from typing import Any

from lib.config_dir import config_path
from lib.json_store import locked_path, read_json, write_json_atomic
from lib.log import get_logger
from lib.oauth._rust_bridge import call as call_rust
from lib.oauth.identity_flight import identity_flight

logger = get_logger(__name__)

CODEX_USAGE_RESET_TTL_S = 30 * 60
CODEX_USAGE_RESET_FAILURE_RETRY_S = 60
CODEX_USAGE_QUOTA_FRESH_S = 60
CODEX_USAGE_RESET_TIMEOUT_S = 5
CODEX_USAGE_RESET_DETAILS_TIMEOUT_S = 5
CODEX_USAGE_RESET_CONSUME_TIMEOUT_S = 15
CODEX_USAGE_RESET_PUSH_CHANNEL = "oauth"
CODEX_USAGE_RESET_PUSH_TASK_ID = "codex-reset"
CODEX_USAGE_RESET_PUSH_EVENT_TYPE = "codex.reset_offer.updated"

_CACHE_SCHEMA_VERSION = 1
_STATUS_RECONCILE_RETRY_S = 5
_MAX_AVAILABLE_COUNT = 100
_MAX_DETAILS = 16
_MAX_RESPONSE_BYTES = 1024 * 1024

_state_lock = threading.Lock()
_refreshing_keys: set[str] = set()


def _cache_path() -> str:
    return config_path("oauth", "codex_usage_reset_cache.json")


def _fingerprint(namespace: str, value: str, length: int = 24) -> str:
    return call_rust("namespaced_fingerprint", {
        "namespace": namespace,
        "value": value,
        "length": length,
    })


def _identity(stored: dict | None, owner_user_id: str = "") -> dict[str, str] | None:
    return call_rust("codex_usage_identity", {
        "stored": stored,
        "owner_user_id": str(owner_user_id or ""),
    })


def _bounded_text(value: Any, limit: int) -> str:
    return call_rust("bounded_text", {"value": value, "limit": int(limit)}, sanitize=True)


def _normalise_entry(raw: Any) -> dict[str, Any] | None:
    return call_rust("normalise_usage_entry", {"raw": raw}, sanitize=True)


def _read_entries(*, strict: bool = False) -> dict[str, dict[str, Any]]:
    path = _cache_path()
    raw = read_json(path, default={}, strict=strict) or {}
    return call_rust("parse_usage_cache_document", {
        "raw": raw,
        "strict": bool(strict),
        "file_exists": os.path.exists(path),
    }, sanitize=True)


def _entry_recency(entry: dict[str, Any]) -> int:
    return int(call_rust("entry_recency", {"entry": entry}))


def _retain_entry(entry: dict[str, Any], now: int) -> bool:
    return bool(call_rust("retain_usage_entry", {"entry": entry, "now": int(now)}))


def _write_entries(entries: dict[str, dict[str, Any]], *, now: int | None = None) -> None:
    payload = call_rust("prepare_usage_entries_for_write", {
        "entries": entries,
        "now": int(now) if now is not None else None,
    })
    path = _cache_path()
    with locked_path(path):
        write_json_atomic(path, payload, mode=0o600)


def _parse_usage_available_count(payload: Any) -> int | None:
    """Return the structured earned-credit count, never a quota reset time."""
    return call_rust("parse_usage_available_count", {"payload": payload}, sanitize=True)


def _parse_iso_timestamp(value: Any) -> int | None:
    return call_rust("parse_iso_timestamp", {"value": value}, sanitize=True)


def _parse_credit_details(payload: Any) -> list[dict[str, Any]]:
    return call_rust("parse_credit_details", {"payload": payload}, sanitize=True)


def _response_json(response: Any, *, label: str) -> dict[str, Any]:
    status = int(getattr(response, "status_code", 0) or 0)
    if status != 200:
        raise RuntimeError(f"Codex {label} request failed with HTTP {status}")
    content = getattr(response, "content", b"") or b""
    if len(content) > _MAX_RESPONSE_BYTES:
        raise RuntimeError(f"Codex {label} response exceeded 1 MiB")
    payload = response.json()
    if not isinstance(payload, dict):
        raise RuntimeError(f"Codex {label} response was not an object")
    return payload


def _authenticated_get(
    url: str, *, timeout: float, user_id: str, affinity_key: str,
) -> dict[str, Any]:
    from lib.oauth.outbound import resolve_oauth_request

    token, headers, _body = resolve_oauth_request(
        "codex", {"_conv_id": f"codex-usage-reset:{affinity_key}"}, None,
        user_id=user_id,
    )
    headers["Authorization"] = f"Bearer {token}"
    headers["Accept"] = "application/json"

    from lib.desktop import egress as desktop_egress

    route = desktop_egress.route_request(url, user_id=user_id)
    if route == "direct":
        from lib.oauth.http import http_get

        response = http_get(url, headers=headers, timeout=timeout)
    else:
        response = desktop_egress.egress_http(
            url,
            method="GET",
            headers=headers,
            timeout=timeout,
            user_id=user_id,
            agent_id=route,
        )
    return _response_json(response, label="usage" if url.endswith("/usage") else "reset-credit details")


def _codex_usage_url() -> str:
    from lib.oauth.codex import CODEX_OAUTH_CONFIG

    return f"{CODEX_OAUTH_CONFIG['account_api_base'].rstrip('/')}/usage"


def _details_url() -> str:
    from lib.oauth.codex import CODEX_OAUTH_CONFIG

    return (
        f"{CODEX_OAUTH_CONFIG['account_api_base'].rstrip('/')}"
        "/rate-limit-reset-credits"
    )


def _credit_set_fingerprint(
    account_fingerprint: str, details: list[dict[str, Any]]
) -> str:
    return call_rust("credit_set_fingerprint", {
        "account_fingerprint": account_fingerprint,
        "details": details,
    })


def _available_entry(
    identity: dict[str, str],
    available_count: int,
    details: list[dict[str, Any]],
    previous: dict[str, Any] | None,
    now: int,
) -> dict[str, Any]:
    return call_rust("build_available_entry", {
        "identity": identity,
        "available_count": int(available_count),
        "details": details,
        "previous": previous,
        "now": int(now),
    })


def _unknown_entry(
    identity: dict[str, str], *, reason: str, now: int, retry_at: int
) -> dict[str, Any]:
    return call_rust("build_unknown_entry", {
        "identity": identity,
        "reason": reason,
        "now": int(now),
        "retry_at": int(retry_at),
    })


def _needs_refresh(entry: dict[str, Any] | None, now: int) -> bool:
    return bool(call_rust("usage_needs_refresh", {"entry": entry, "now": int(now)}))


def _project(
    entry: dict[str, Any] | None,
    *,
    now: int,
    refreshing: bool,
    missing_reason: str = "not_checked",
) -> dict[str, Any]:
    return call_rust("project_usage_reset", {
        "entry": entry,
        "now": int(now),
        "refreshing": bool(refreshing),
        "missing_reason": missing_reason,
    })


def refresh_codex_usage_reset(
    *, user_id: str = "", force: bool = False, now: float | None = None
) -> dict[str, Any]:
    """Refresh one owner/account snapshot synchronously."""
    from lib.oauth.token_store import load_token

    current_time = int(time.time() if now is None else now)
    stored = load_token("codex") or {}
    identity = _identity(stored, user_id)
    if not stored.get("access_token"):
        return _project(
            None,
            now=current_time,
            refreshing=False,
            missing_reason="not_authenticated",
        )
    if identity is None:
        return _project(
            None,
            now=current_time,
            refreshing=False,
            missing_reason="account_identity_unavailable",
        )

    with identity_flight(_cache_path(), identity["cache_key"]):
        previous = _read_entries().get(identity["cache_key"])
        if not force and not _needs_refresh(previous, current_time):
            return _project(previous, now=current_time, refreshing=False)
        try:
            usage_payload = _authenticated_get(
                _codex_usage_url(), timeout=CODEX_USAGE_RESET_TIMEOUT_S,
                user_id=user_id, affinity_key=identity["cache_key"],
            )
            available_count = _parse_usage_available_count(usage_payload)
            if available_count is None:
                entry = _unknown_entry(
                    identity,
                    reason="not_reported",
                    now=current_time,
                    retry_at=current_time + CODEX_USAGE_RESET_TTL_S,
                )
            elif available_count == 0:
                entry = {
                    **identity,
                    "state": "none",
                    "available_count": 0,
                    "captured_at": current_time,
                }
            else:
                details: list[dict[str, Any]] = []
                try:
                    details = _parse_credit_details(
                        _authenticated_get(
                            _details_url(),
                            timeout=CODEX_USAGE_RESET_DETAILS_TIMEOUT_S,
                            user_id=user_id,
                            affinity_key=identity["cache_key"],
                        )
                    )
                except Exception as detail_error:
                    logger.debug(
                        "[CodexUsageReset] detail fetch failed; using count only: %s",
                        detail_error,
                    )
                entry = _available_entry(
                    identity, available_count, details, previous, current_time
                )
            latest_identity = _identity(load_token("codex") or {}, user_id)
            if (latest_identity is None
                    or latest_identity["cache_key"] != identity["cache_key"]):
                logger.info(
                    "[CodexUsageReset] account changed during refresh; "
                    "discarding the obsolete observation")
                return _project(
                    None, now=current_time, refreshing=False,
                    missing_reason="account_changed")
            try:
                from lib.subscription_quota import (
                    record_codex_usage_snapshot)
                record_codex_usage_snapshot(
                    usage_payload, cache_key="oauth_codex", now=current_time)
            except Exception as quota_error:
                logger.debug(
                    "[CodexUsageReset] quota snapshot update failed: %s",
                    quota_error)
        except Exception as error:
            logger.warning(
                "[CodexUsageReset] refresh failed; preserving last good state: %s",
                error,
            )
            if previous and previous.get("state") in {"available", "none"}:
                entry = dict(previous)
                entry["refresh_failed_at"] = current_time
                entry["next_retry_at"] = (
                    current_time + CODEX_USAGE_RESET_FAILURE_RETRY_S
                )
            else:
                entry = _unknown_entry(
                    identity,
                    reason="refresh_failed",
                    now=current_time,
                    retry_at=current_time + CODEX_USAGE_RESET_FAILURE_RETRY_S,
                )
        with locked_path(_cache_path() + ".write"):
            latest_entries = _read_entries(strict=True)
            pending = (latest_entries.get(identity["cache_key"]) or {}).get('pending_redeem')
            if isinstance(pending, dict):
                entry['pending_redeem'] = dict(pending)
            latest_entries[identity["cache_key"]] = entry
            _write_entries(latest_entries, now=current_time)
        return _project(entry, now=current_time, refreshing=False)


def _consume_url() -> str:
    from lib.oauth.codex import CODEX_OAUTH_CONFIG

    return (
        f"{CODEX_OAUTH_CONFIG['account_api_base'].rstrip('/')}"
        "/rate-limit-reset-credits/consume"
    )


def _authenticated_post(
    url: str, payload: dict[str, Any], *, timeout: float, user_id: str,
    affinity_key: str,
) -> Any:
    """POST one JSON control-plane command as the sole Codex identity owner."""
    from lib.oauth.outbound import resolve_oauth_request

    token, headers, _body = resolve_oauth_request(
        "codex", {"_conv_id": f"codex-usage-reset:{affinity_key}"}, None,
        user_id=user_id,
    )
    headers["Authorization"] = f"Bearer {token}"
    headers["Accept"] = "application/json"
    headers["Content-Type"] = "application/json"
    body = json.dumps(payload).encode("utf-8")

    from lib.desktop import egress as desktop_egress

    route = desktop_egress.route_request(url, user_id=user_id)
    if route == "direct":
        from lib.oauth.http import http_post

        return http_post(url, headers=headers, data=body, timeout=timeout)
    return desktop_egress.egress_http(
        url,
        method="POST",
        headers=headers,
        body=body,
        timeout=timeout,
        user_id=user_id,
        agent_id=route,
    )


def _consume_payload(response: Any) -> tuple[int, dict[str, Any] | None]:
    status = int(getattr(response, "status_code", 0) or 0)
    content = getattr(response, "content", b"") or b""
    if len(content) > _MAX_RESPONSE_BYTES:
        raise RuntimeError("Codex consume response exceeded 1 MiB")
    try:
        payload = response.json()
    except Exception as exc:
        logger.debug('codex consume payload not json (status=%s): %s',
                     status, type(exc).__name__)
        payload = None
    return status, payload if isinstance(payload, dict) else None


def _redeem_request_id(
    entry: dict[str, Any] | None, credit_id: str, now: int
) -> str:
    """Reuse the persisted idempotency key for an unresolved retry."""
    return call_rust("select_redeem_request_id", {
        "entry": entry,
        "credit_id": credit_id,
        "now": int(now),
    })


def _write_pending_redeem(
    identity: dict[str, str], pending: dict[str, Any] | None, *, now: int
) -> None:
    with locked_path(_cache_path() + ".write"):
        entries = _read_entries(strict=True)
        entry = entries.get(identity["cache_key"])
        if entry is None:
            if pending is None:
                return
            entry = {
                **identity,
                "state": "unknown",
                "available_count": None,
                "captured_at": max(1, now - CODEX_USAGE_RESET_TTL_S - 1),
            }
        if pending is None:
            entry.pop("pending_redeem", None)
        else:
            entry["pending_redeem"] = dict(pending)
        entries[identity["cache_key"]] = entry
        _write_entries(entries, now=now)


def _consume_under_lock(
    identity: dict[str, str], *, user_id: str, now: int
) -> dict[str, Any]:
    from lib.oauth.token_store import load_token

    try:
        details = _parse_credit_details(
            _authenticated_get(
                _details_url(),
                timeout=CODEX_USAGE_RESET_DETAILS_TIMEOUT_S,
                user_id=user_id,
                affinity_key=identity["cache_key"],
            )
        )
    except Exception as error:
        logger.warning(
            "[CodexUsageReset] consume pre-read failed: %s", error)
        return {"ok": False, "error": "upstream_unavailable"}
    if not details:
        return {"ok": False, "error": "none_available"}
    if _identity(load_token("codex") or {}, user_id) != identity:
        return {"ok": False, "error": "account_changed"}

    credit_id = details[0]["id"]
    entry = _read_entries().get(identity["cache_key"])
    request_id = _redeem_request_id(entry, credit_id, now)
    _write_pending_redeem(identity, {
        "credit_id": credit_id,
        "redeem_request_id": request_id,
        "created_at": now,
    }, now=now)

    try:
        response = _authenticated_post(
            _consume_url(),
            {"credit_id": credit_id, "redeem_request_id": request_id},
            timeout=CODEX_USAGE_RESET_CONSUME_TIMEOUT_S,
            user_id=user_id,
            affinity_key=identity["cache_key"],
        )
        status, payload = _consume_payload(response)
    except Exception as error:
        logger.warning(
            "[CodexUsageReset] consume outcome unknown; "
            "idempotency record retained: %s", error)
        return {"ok": False, "error": "unresolved"}

    classified = call_rust("classify_consume_response", {
        "status": status,
        "payload": payload,
    }, sanitize=True)
    if classified["clear_pending"]:
        _write_pending_redeem(identity, None, now=now)
    result = classified["result"]
    if result.get("ok"):
        logger.info(
            "[CodexUsageReset] reset credit consumed for owner/account %s",
            identity["cache_key"][:8])
    elif result.get("error") == "upstream_rejected":
        logger.info(
            "[CodexUsageReset] consume definitively rejected with HTTP %s",
            status)
    elif result.get("error") == "unresolved":
        logger.warning(
            "[CodexUsageReset] consume outcome unresolved "
            "(status=%s); idempotency record retained", status)
    return result


def consume_codex_usage_reset(
    *, user_id: str = "", now: float | None = None
) -> dict[str, Any]:
    """Redeem one banked reset credit as an explicitly confirmed command."""
    from lib.oauth.token_store import load_token

    current_time = int(time.time() if now is None else now)
    stored = load_token("codex") or {}
    if not stored.get("access_token"):
        return {"ok": False, "error": "not_authenticated"}
    identity = _identity(stored, user_id)
    if identity is None:
        return {"ok": False, "error": "account_identity_unavailable"}

    with identity_flight(_cache_path(), identity["cache_key"]):
        if _identity(load_token("codex") or {}, user_id) != identity:
            outcome = {"ok": False, "error": "account_changed"}
        else:
            outcome = _consume_under_lock(
                identity, user_id=user_id, now=current_time)

    projection = refresh_codex_usage_reset(user_id=user_id, force=True)
    _publish_codex_usage_reset_update(
        user_id=user_id, reset_offer=projection)
    outcome["reset_offer"] = projection
    return outcome


def _is_refreshing(cache_key: str) -> bool:
    with _state_lock:
        return cache_key in _refreshing_keys


def _publish_codex_usage_reset_update(
    *, user_id: str, reset_offer: dict[str, Any]
) -> None:
    """Publish one bounded owner-scoped completion projection, fail-soft."""
    if not str(user_id or "").strip():
        return
    try:
        from lib.agent_core.events import build_push_frame
        from lib.agent_core.push import push_event

        push_event(
            CODEX_USAGE_RESET_PUSH_CHANNEL,
            CODEX_USAGE_RESET_PUSH_TASK_ID,
            build_push_frame(
                CODEX_USAGE_RESET_PUSH_EVENT_TYPE,
                provider="codex",
                reset_offer=dict(reset_offer),
            ),
            user_id=user_id,
        )
    except Exception as error:
        logger.debug(
            "[CodexUsageReset] completion push failed; browser will reconcile: %s",
            error,
        )


def trigger_codex_usage_reset_refresh(
    *, user_id: str = "", force: bool = False
) -> bool:
    """Start one process-local daemon refresh for the current owner/account."""
    from lib.oauth.token_store import load_token

    identity = _identity(load_token("codex") or {}, user_id)
    if identity is None:
        return False
    cache_key = identity["cache_key"]
    with _state_lock:
        if cache_key in _refreshing_keys:
            return False
        _refreshing_keys.add(cache_key)

    ready, cancelled = threading.Event(), threading.Event()

    def _run() -> None:
        reset_offer: dict[str, Any] | None = None
        try:
            ready.wait()
            if cancelled.is_set():
                return
            try:
                reset_offer = refresh_codex_usage_reset(
                    user_id=user_id, force=force
                )
            except Exception as error:
                logger.warning(
                    "[CodexUsageReset] daemon refresh failed before projection: %s",
                    error,
                )
            if reset_offer is not None:
                _publish_codex_usage_reset_update(
                    user_id=user_id,
                    reset_offer=reset_offer,
                )
        finally:
            with _state_lock:
                _refreshing_keys.discard(cache_key)

    worker = threading.Thread(target=_run, daemon=True,
                              name=f"codex-usage-reset-{cache_key[:8]}")
    try:
        worker.start()
    except BaseException:
        cancelled.set()
        if not worker.is_alive():
            with _state_lock:
                _refreshing_keys.discard(cache_key)
        raise
    finally:
        ready.set()
    return True


def codex_usage_reset_status(
    *, user_id: str = "", refresh_if_stale: bool = True,
    now: float | None = None, quota_refresh_due: bool = False,
) -> dict[str, Any]:
    """Return a non-blocking ``available|none|unknown`` status projection."""
    from lib.oauth.token_store import load_token

    current_time = int(time.time() if now is None else now)
    stored = load_token("codex") or {}
    if not stored.get("access_token"):
        return _project(
            None,
            now=current_time,
            refreshing=False,
            missing_reason="not_authenticated",
        )
    identity = _identity(stored, user_id)
    if identity is None:
        return _project(
            None,
            now=current_time,
            refreshing=False,
            missing_reason="account_identity_unavailable",
        )
    entry = _read_entries().get(identity["cache_key"])
    latest_identity = _identity(load_token("codex") or {}, user_id)
    if (latest_identity is None
            or latest_identity["cache_key"] != identity["cache_key"]):
        return _project(
            None, now=current_time, refreshing=False,
            missing_reason="account_changed")
    quota_due = (
        quota_refresh_due and entry is not None
        and current_time - _entry_recency(entry) >= CODEX_USAGE_QUOTA_FRESH_S
    )
    refresh_needed = refresh_if_stale and (
        _needs_refresh(entry, current_time) or quota_due)
    if refresh_needed:
        trigger_codex_usage_reset_refresh(user_id=user_id, force=quota_due)
    projected = _project(
        entry,
        now=current_time,
        refreshing=_is_refreshing(identity["cache_key"]),
    )
    if (refresh_needed and not projected["refreshing"]
            and "retry_after_seconds" not in projected):
        projected["retry_after_seconds"] = _STATUS_RECONCILE_RETRY_S
    return projected


def clear_codex_usage_reset_cache(
    *, account_id: str = "", owner_user_id: str | None = None,
    clear_all: bool = False,
) -> int:
    """Remove explicitly selected rows; clearing everything requires opt-in."""
    if not str(account_id or "").strip() and owner_user_id is None and not clear_all:
        return 0
    with locked_path(_cache_path() + ".write"):
        entries = _read_entries(strict=True)
        res = call_rust("filter_clear_usage_entries", {
            "entries": entries,
            "account_id": str(account_id or ""),
            "owner_user_id": None if owner_user_id is None else str(owner_user_id),
            "clear_all": bool(clear_all),
        })
        removed = int(res["removed"])
        if removed:
            _write_entries(res["kept"])
    return removed


def _reset_codex_usage_state_for_tests() -> None:
    with _state_lock:
        _refreshing_keys.clear()


__all__ = [
    "CODEX_USAGE_RESET_TTL_S",
    "CODEX_USAGE_RESET_FAILURE_RETRY_S",
    "CODEX_USAGE_QUOTA_FRESH_S",
    "CODEX_USAGE_RESET_CONSUME_TIMEOUT_S",
    "codex_usage_reset_status",
    "refresh_codex_usage_reset",
    "consume_codex_usage_reset",
    "trigger_codex_usage_reset_refresh",
    "clear_codex_usage_reset_cache",
]
