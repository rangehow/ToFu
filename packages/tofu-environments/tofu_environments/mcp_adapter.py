"""Actor-bound MCP adapter over the existing environment and job services."""
from __future__ import annotations
from dataclasses import dataclass
import json
from pathlib import Path
from typing import Callable
from .contracts import Actor, EnvironmentError, canonical, _rpc, _rpc_json

EXTERNAL_WRITES = frozenset({'environment_apply', 'compute_submit', 'compute_cancel'})


@dataclass(frozen=True)
class MCPBinding:
    actor: Actor
    environment_service: object | None = None
    job_service: object | None = None
    authorize: Callable[[Actor, str, dict], bool] | None = None
    close: Callable[[], None] | None = None

    def schemas(self) -> list[dict]:
        return _rpc('environments.mcp_filter_schemas', {
            'has_env_service': self.environment_service is not None,
            'has_job_service': self.job_service is not None,
            'has_project_root': bool(self.actor.project_root),
        })

    def invoke(self, name: str, arguments: dict) -> dict:
        plan = _rpc_json('environments.mcp_validate_invoke', {
            'name': name, 'arguments': arguments,
            'has_env_service': self.environment_service is not None,
            'has_job_service': self.job_service is not None,
            'has_project_root': bool(self.actor.project_root),
        })
        args = plan['args']
        service = self.job_service if plan['service_kind'] == 'job' else self.environment_service
        if plan['is_write']:
            approved = lambda actor, digest: (
                actor == self.actor and digest == args['plan_hash']
                and self.authorize is not None
                and self.authorize(actor, name, json.loads(canonical(args))) is True)
            if name == 'environment_apply':
                result = service.apply(self.actor, args['operation_id'], args['plan_hash'], approved,
                                       approved_plan=args['plan'])
            else:
                command = service.submit if name == 'compute_submit' else service.cancel
                result = command(self.actor, args['operation_id'], args['plan_hash'], approved)
        elif name.endswith('_catalog'):
            result = (service.catalog(self.actor, args['provider']) if name == 'compute_catalog'
                      else service.catalog(self.actor, args['provider'], args['project'], args.get('query', '')))
        elif name.endswith('_plan'):
            result = service.plan(self.actor, args['provider'], args['spec'], args['request_id'])
        elif name.endswith('_status'):
            result = service.status(self.actor, args['operation_id'])
        elif name == 'compute_collect':
            try:
                destination = Path(self.actor.project_root).resolve(strict=True)
            except OSError as exc:
                raise EnvironmentError('project_required', 'Bound project directory is unavailable') from exc
            if not destination.is_dir():
                raise EnvironmentError('project_required', 'Collection requires the bound project directory')
            result = service.collect(self.actor, args['operation_id'], destination)
        else:
            raise EnvironmentError('tool_unavailable', 'Operation is not configured')
        canonical(result)
        return result
