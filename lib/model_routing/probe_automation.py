"""Daily matrix maintenance: shared probe lane, fresh evidence, one owner CAS.

Automated recommendation application delegates to pure Rust via ``_rust_bridge``.
"""

from __future__ import annotations

from concurrent.futures import TimeoutError
import copy
import time

from lib.identity import PrincipalContext
from lib.model_routing._rust_bridge import call as _rust_call
from lib.model_routing._rust_bridge import sync_document_in_place as _sync_doc
from lib.provider import provider_probe as probe

from .domain import ModelRoutingError
from .probe_identity import reconcile_probe_identities
from .probe_plan import matrix_probe_plan, provider_bundle
from .repository import ModelRoutingRepository, OwnerBoundary

DAILY_PROBE_MAX_RUNTIME = 1800


def apply_recommendations(document, bundle, snapshot):
    """Apply only positive, complete observations to automated authorization."""
    res = _rust_call(
        "apply_recommendations",
        {"document": document, "bundle": bundle, "snapshot": snapshot},
    )
    _sync_doc(document, res["document"])
    return int(res["count"])


def run_daily_probe(
    *,
    principal,
    max_runtime=DAILY_PROBE_MAX_RUNTIME,
    cancel_event=None,
    repository=None,
):
    if not isinstance(principal, PrincipalContext) or "providers" not in principal.scopes:
        raise PermissionError("provider maintenance scope required")
    boundary = OwnerBoundary.create(
        principal.require_owner(context="daily provider probe"), principal.tenant_id
    )
    repository = repository or ModelRoutingRepository()
    deadline = time.monotonic() + min(DAILY_PROBE_MAX_RUNTIME, max(1, max_runtime))
    if cancel_event and cancel_event.is_set():
        raise TimeoutError("daily probe cancelled before entry")
    authority = repository.get(boundary)
    document = copy.deepcopy(authority.document)
    changed = completed = total_cells = identities = 0
    for provider in document["providers"]:
        if time.monotonic() >= deadline or (cancel_event and cancel_event.is_set()):
            raise TimeoutError("daily probe cancelled or timed out")
        bundle = provider_bundle(document, provider["provider_id"])
        if not bundle["provider_access"] or not bundle["provider_access"].get(
            "enabled", True
        ):
            continue
        if (
            not any(row.get("enabled", True) for row in bundle["credentials"])
            or not bundle["offerings"]
        ):
            continue
        try:
            plan = matrix_probe_plan(repository, boundary, bundle)
        except ModelRoutingError as exc:
            if exc.kind == "provider_probe_no_offerings":
                continue
            raise
        work = probe.build_probe_work(
            plan["provider"],
            plan["models"],
            plan["api_keys"],
            request_contexts=plan.get("request_contexts"),
            credential_contexts=plan.get("credential_contexts"),
        )
        total_cells += len(work)
        if not work:
            continue
        key = f"u{boundary.owner_user_id}_{provider['provider_id']}"
        task = dict(
            provider_id=key,
            credential_ids=[
                str(row["credential_id"]) for row in bundle["credentials"]
            ],
            status="running",
            started_at=time.time(),
            finished_at=None,
            total=len(work),
            done_count=0,
            cells={},
            summary={"ok": 0, "disable": 0},
            error=None,
            attempts=3,
            _abort=False,
            _base_url=plan["provider"]["base_url"],
            _protocol=plan["provider"]["protocol"],
            _extra_headers=plan["extra_headers"],
            _oauth=plan["oauth"],
            _adapter=plan["adapter"],
            _owner_user_id=boundary.owner_user_id,
        )
        if cancel_event is not None:
            if cancel_event.is_set():
                raise TimeoutError("daily probe cancelled before submission")
            task["_dispatch_cancelled"] = getattr(
                cancel_event, "dispatch_cancelled", cancel_event.is_set
            )
        with probe.CELL_PROBE_LOCK:
            if probe.probe_dispatch_cancelled(task):
                raise TimeoutError("daily probe cancelled before submission")
            existing = probe.CELL_PROBE_TASKS.get(key)
            if existing and existing.get("status") == "running":
                raise RuntimeError("provider probe already running")
            probe.CELL_PROBE_TASKS[key] = task
            try:
                future = probe.submit_provider_probe_task(task, work, 30)
            except Exception:
                probe.CELL_PROBE_TASKS.pop(key, None)
                raise
        work.clear()
        plan.clear()
        try:
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0 or (cancel_event and cancel_event.is_set()):
                    raise TimeoutError("daily probe cancelled or timed out")
                try:
                    future.result(timeout=min(1, remaining))
                    break
                except TimeoutError:
                    if future.done():
                        raise
        except BaseException:
            task["_abort"] = True
            try:
                future.result()
            except Exception:
                pass
            raise
        changed += apply_recommendations(
            document, bundle, probe.public_probe_snapshot(task)
        )
        identities += reconcile_probe_identities(
            document, bundle, task["cells"].values()
        )
        completed += 1
    if time.monotonic() >= deadline or (cancel_event and cancel_event.is_set()):
        raise TimeoutError("daily probe cancelled or timed out")
    if changed or identities:
        options = {"cancel_event": cancel_event} if cancel_event is not None else {}
        repository.compare_and_swap(
            boundary, document, expected_revision=authority.revision, **options
        )
    return {
        "ok": True,
        "providers": completed,
        "cells": total_cells,
        "grant_changes": changed,
    }
