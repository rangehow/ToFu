"""Public Docker provider: owned build context, operation labels and readback."""
from __future__ import annotations
import base64
import json
import os
import shutil
import tempfile
import urllib.error
import urllib.request
from .command import CommandRunner
from .contracts import (
    Actor as Actor,
    EnvironmentError as EnvironmentError,
    Snapshot as Snapshot,
    seal as seal,
    _rpc,
)


class DockerProvider:
    provider_id = "docker"
    def __init__(self, runner=None, *, context_byte_limit=1073741824, context_file_limit=100000, readiness_probe=None):
        self.runner = runner or CommandRunner()
        self.context_byte_limit, self.context_file_limit = context_byte_limit, context_file_limit
        self.operation_timeout = self.runner.timeout
        self.readiness_probe = readiness_probe or self._probe
    def catalog(self, actor, project, query):
        raw = self.runner.run(["image", "ls", "--no-trunc", "--digests", "--format", "{{json .}}"])
        return _rpc("environments.docker_parse_catalog", {"raw": raw, "query": query})
    def _cancel(self):
        if getattr(self.runner, "cancelled", lambda: False)():
            raise EnvironmentError("cancelled", "Context operation cancelled before dispatch")
    def validate(self, actor, spec):
        self._cancel()
        result = _rpc("environments.docker_validate", {
            "project_root": actor.project_root, "spec": spec, "executable": self.runner.executable,
            "context_byte_limit": self.context_byte_limit, "context_file_limit": self.context_file_limit,
            "cwd": os.getcwd(),
        })
        self._cancel()
        return result
    def create_image(self, actor, spec, operation_id):
        return _rpc("environments.docker_image_tag", {"spec": spec, "operation_id": operation_id})
    def start_build(self, actor, spec, image_id, operation_id, *, admission):
        self._cancel()
        with tempfile.TemporaryDirectory(prefix="tofu-environment-context-") as staging:
            copy_limit = min(self.context_byte_limit, shutil.disk_usage(staging).free // 2)
            prepared = _rpc("environments.docker_prepare_build", {
                "project_root": actor.project_root, "spec": spec, "staging_dir": staging,
                "expected_sha256": admission["context_sha256"], "copy_limit": copy_limit,
                "context_byte_limit": self.context_byte_limit, "context_file_limit": self.context_file_limit,
                "operation_id": operation_id, "owner_scope": actor.scope, "image_id": image_id,
                "cwd": os.getcwd(),
            })
            self._cancel()
            self.runner.run(prepared["argv"], input_bytes=prepared["dockerfile"].encode("utf-8"), mutation=True)
    def _inspect(self, kind, identity):
        return json.loads(self.runner.run([kind, "inspect", identity]))[0]
    def image_status(self, actor, spec, image_id, operation_id):
        _rpc("environments.docker_check_owned_labels", {
            "item": self._inspect("image", image_id), "owner_scope": actor.scope,
            "operation_id": operation_id, "error_message": "Image does not match approved owner/operation",
        })
        return Snapshot("ready")
    def create_workspace(self, actor, spec, image_id, operation_id):
        args = _rpc("environments.docker_workspace_argv", {
            "image": self._inspect("image", image_id), "spec": spec,
            "owner_scope": actor.scope, "operation_id": operation_id, "cwd": os.getcwd(),
        })["argv"]
        resource = self.runner.run(args, mutation=True).strip()
        if not resource:
            raise EnvironmentError("provider_protocol", "Workspace identifier missing", uncertain=True)
        return resource
    def activate_workspace(self, actor, spec, workspace_id, operation_id):
        _rpc("environments.docker_check_owned_labels", {
            "item": self._inspect("container", workspace_id), "owner_scope": actor.scope,
            "operation_id": operation_id, "error_message": "Workspace ownership does not match",
        })
        self.runner.run(["start", workspace_id], mutation=True)
        return True
    def workspace_status(self, actor, spec, workspace_id, operation_id):
        parsed = _rpc("environments.docker_parse_workspace_status", {
            "item": self._inspect("container", workspace_id), "spec": spec,
            "workspace_id": workspace_id, "owner_scope": actor.scope, "operation_id": operation_id,
        })
        if parsed["state"] == "needs_probe":
            if getattr(self.runner, "cancelled", lambda: False)():
                raise EnvironmentError("cancelled", "Readiness probe cancelled")
            if not self.readiness_probe(parsed["probe_url"]):
                return Snapshot("waiting")
            return Snapshot("ready", parsed["connection"])
        return Snapshot(parsed["state"], parsed.get("connection") or {})
    def _probe(self, url):
        class NoRedirect(urllib.request.HTTPRedirectHandler):
            def redirect_request(self, *args, **kwargs): return None
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
        try:
            with opener.open(url, timeout=min(5, self.runner.timeout)) as response:
                raw = response.read(65537)
            return bool(_rpc("environments.docker_validate_probe_payload",
                             {"raw_b64": base64.b64encode(raw).decode("ascii")}))
        except (OSError, ValueError):
            return False
    def reconcile(self, actor, record):
        plan = _rpc("environments.docker_reconcile_phase", {"mode": "plan", "record": record})
        if plan is None:
            return None
        try:
            item = self._inspect(plan["kind"], plan["identity"])
        except EnvironmentError:
            return None
        return _rpc("environments.docker_reconcile_phase", {
            "mode": "evaluate", "origin": plan["origin"], "item": item,
            "owner_scope": actor.scope, "operation_id": record["operation_id"], "identity": plan["identity"],
        })
