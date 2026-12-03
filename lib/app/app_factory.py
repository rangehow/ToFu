"""Quart base-application construction, independent of route assembly."""
from __future__ import annotations

from collections.abc import Mapping
from typing import Any
from quart import Quart

from lib.app.app_lifecycle import owned_asgi_http_connection_class, register_app_lifecycle
from lib.http_transport.request_body import DemandRequest
from lib.server_boot._tail_bridge import call as _tail_call


class _TofuQuart(Quart):
    asgi_http_class = owned_asgi_http_connection_class()
    request_class = DemandRequest
    default_config = {**Quart.default_config, 'PROVIDE_AUTOMATIC_OPTIONS': True, 'MAX_CONTENT_LENGTH': None}

    async def shutdown(self) -> None:
        if not hasattr(self, 'shutdown_event'):
            self.shutdown_event = self.event_class()
        await super().shutdown()


def create_base_app(import_name: str, config: Mapping[str, Any] | None = None) -> Quart:
    app = _TofuQuart(import_name, static_folder=None)
    if config:
        app.config.update(dict(config))
    register_app_lifecycle(app)

    @app.errorhandler(PermissionError)
    async def _permission_error(exc: PermissionError):
        from quart import request
        from lib.api_v4 import is_api_v4_path, problem_response
        desc = _tail_call('app.permission_error_descriptor', {
            'path': request.path, 'detail': str(exc), 'is_v4': is_api_v4_path(request.path),
        })
        if desc['kind'] == 'v4':
            return problem_response(**{k: desc[k] for k in ('status', 'code', 'title', 'detail', 'instance')})
        from lib.api_response import api_typed_error
        return api_typed_error(desc['error_type'], status=desc['status'], message=desc['message'])

    return app


__all__ = ['create_base_app']
