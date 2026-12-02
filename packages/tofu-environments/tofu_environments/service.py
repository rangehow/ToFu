"""Single workflow authority: approval, CAS claims, external IDs and recovery."""
from __future__ import annotations
import logging
import time
from .contracts import Actor, EnvironmentError, _rpc, _rpc_json

_LOG = logging.getLogger("tofu.environments")


class EnvironmentService:
    def __init__(self, repository, resolve_provider):
        self.repository, self.resolve_provider = repository, resolve_provider
    def catalog(self, actor: Actor, provider_id: str, project: str, query: str = "") -> dict:
        _rpc("environments.service_validate_catalog", {"mode": "query", "project": project, "query": query})
        provider = self.resolve_provider(actor, provider_id)
        return _rpc_json("environments.service_validate_catalog",
                         {"mode": "result", "result": provider.catalog(actor, project, query)})
    def plan(self, actor: Actor, provider_id: str, spec: dict, request_id: str) -> dict:
        clean = _rpc_json("environments.service_plan_record", {
            "mode": "validate", "request_id": request_id, "provider_id": provider_id, "spec": spec,
        })["clean_spec"]
        provider = self.resolve_provider(actor, provider_id)
        evidence = provider.validate(actor, clean)
        built = _rpc_json("environments.service_plan_record", {
            "mode": "build", "provider_id": provider_id, "clean_spec": clean, "evidence": evidence,
            "project_root": actor.project_root, "scope": actor.scope, "request_id": request_id,
        })
        operation_id, digest, record = built["operation_id"], built["plan_hash"], built["record"]
        old = self.repository.get(actor, operation_id)
        if old:
            if old["value"]["plan_hash"] != digest:
                raise EnvironmentError("request_conflict", "Request ID already names a different plan")
            return self._view(old["value"])
        try:
            self.repository.put(actor, operation_id, record, 0)
        except EnvironmentError as exc:
            if exc.code != "conflict":
                raise
            old = self.repository.get(actor, operation_id)
            if old is None or old["value"]["plan_hash"] != digest:
                raise
            record = old["value"]
        return self._view(record)
    def _load(self, actor, operation_id):
        row = self.repository.get(actor, operation_id)
        if not row:
            raise EnvironmentError("not_found", "No operation in this owner scope")
        record = _rpc_json("environments.service_verify_record", {
            "record": row["value"], "scope": actor.scope, "project_root": actor.project_root,
        })
        return row["version"], record, self.resolve_provider(actor, record["plan"]["provider"])
    def apply(self, actor, operation_id, plan_hash, authorize, *, approved_plan=None) -> dict:
        version, record, provider = self._load(actor, operation_id)
        _rpc_json("environments.service_apply_transition", {
            "mode": "check_approval", "record": record, "plan_hash": plan_hash, "approved_plan": approved_plan,
        })
        if not authorize(actor, record["plan_hash"]):
            raise EnvironmentError("approval_required", "Exact plan authorization is required")
        stage = _rpc("environments.service_apply_transition", {"mode": "plan_stage", "record": record})
        if stage["action"] == "noop":
            return self._view(record)
        phase, inflight, done = stage["phase"], stage["inflight"], stage["done"]
        spec = record["plan"]["spec"]
        record = _rpc_json("environments.service_apply_transition", {
            "mode": "prepare_claim", "record": record,
            "revalidated_evidence": provider.validate(actor, spec),
            "inflight": inflight, "now": time.time(),
            "operation_timeout": float(getattr(provider, "operation_timeout", 600)),
        })["record"]
        claimed = self.repository.put(actor, operation_id, record, version)
        _LOG.info("environment stage claimed operation=%s owner_scope=%s provider=%s phase=%s",
                  operation_id, actor.scope, record["plan"]["provider"], inflight)
        settle = {"mode": "settle", "record": record, "phase": phase, "inflight": inflight, "done": done}
        try:
            if phase == "planned":
                res = provider.create_image(actor, spec, operation_id)
                settle["image_id"] = res if isinstance(res, str) else None
            elif phase == "image_created":
                provider.start_build(actor, spec, record["image_id"], operation_id, admission=record["plan"]["evidence"])
            elif phase == "image_ready":
                res = provider.create_workspace(actor, spec, record["image_id"], operation_id)
                settle["workspace_id"] = res if isinstance(res, str) else None
            elif phase == "workspace_created":
                settle["activated"] = bool(provider.activate_workspace(actor, spec, record["workspace_id"], operation_id))
        except Exception as exc:
            settle["error"] = {
                "is_env_error": isinstance(exc, EnvironmentError),
                "uncertain": getattr(exc, "uncertain", True),
                "code": getattr(exc, "code", "external_outcome_unknown"),
            }
        record = _rpc_json("environments.service_apply_transition", settle)["record"]
        self.repository.put(actor, operation_id, record, claimed["version"])
        _LOG.info("environment stage settled operation=%s phase=%s error_code=%s",
                  operation_id, record["phase"], record["error"])
        return self._view(record)
    def status(self, actor, operation_id) -> dict:
        version, record, provider = self._load(actor, operation_id)
        decision = _rpc("environments.service_status_transition",
                        {"mode": "decide", "record": record, "now": time.time()})
        changed = False
        if decision["action"] == "reconcile":
            res = _rpc_json("environments.service_status_transition", {
                "mode": "apply_reconcile", "record": record,
                "reconciled": provider.reconcile(actor, record),
            })
            record, changed = res["record"], res["changed"]
        elif decision["action"] == "poll":
            spec = record["plan"]["spec"]
            snap = (provider.image_status(actor, spec, record["image_id"], operation_id)
                    if decision["phase"] == "building"
                    else provider.workspace_status(actor, spec, record["workspace_id"], operation_id))
            res = _rpc_json("environments.service_status_transition", {
                "mode": "apply_snapshot", "record": record,
                "state": snap.state, "connection": snap.connection,
            })
            record, changed = res["record"], res["changed"]
        if changed:
            self.repository.put(actor, operation_id, record, version)
            _LOG.info("environment status changed operation=%s phase=%s", operation_id, record["phase"])
        return self._view(record)
    def _view(self, record):
        return _rpc_json("environments.service_view", {"record": record, "durable": self.repository.durable})
