"""Native Quart HTTP application assembly backed by Rust validation policy."""
from __future__ import annotations

import asyncio
from collections.abc import Callable, Mapping, Sequence
from logging import Logger
import os
from typing import Any

from lib.api_v4 import configure_api_version_policy, legacy_api_upgrade_before_request
from lib.app.app_factory import create_base_app
from lib.app.app_lifecycle import add_shutdown_handler, add_startup_handler
from lib.http_transport.body_policy import HttpBodyPolicy, build_http_body_policy, register_http_body_policy
from lib.http_transport.compat_middleware import register_method_override, register_static_cache_headers
from lib.http_transport.compression import register_http_compression
from lib.http_transport.error_handlers import register_http_error_handlers
from lib.http_transport.plugin_frontend import register_plugin_frontend
from lib.http_transport.request_lifecycle import register_request_lifecycle
from lib.server_boot._tail_bridge import call as _tail_call
from lib.static_serving import (
    RangeGate, StaticOffload, TimeoutProvider, if_range_allows, load_static_bytes, register_static_route,
)

LifecycleRegistration = tuple[str, Callable[[], Any]]
StaticTimeout = float | TimeoutProvider
DEFAULT_MAX_CONTENT_LENGTH = None


def _default_static_offload(static_dir: str) -> StaticOffload:
    async def offload(loop: asyncio.AbstractEventLoop, filename: str):
        return await loop.run_in_executor(None, load_static_bytes, static_dir, filename)
    return offload


def configure_application(
    app: Any, *, static_dir: str, logger: Logger, secret_key: str,
    body_policy: HttpBodyPolicy | None = None, max_content_length: int | None = DEFAULT_MAX_CONTENT_LENGTH,
    static_timeout: StaticTimeout = 12, static_offload: StaticOffload | None = None,
    static_range_allows: RangeGate = if_range_allows, startup_handlers: Sequence[LifecycleRegistration] = (),
    shutdown_handlers: Sequence[LifecycleRegistration] = (), distributed_preview_read_only: bool = False,
    native_image: Any = None, native_root: Any = None, native_token_count: bool = False,
    native_html_factory: Callable | None = None,
) -> bool:
    marker = 'tofu_http_application_assembled'
    root_valid = False
    if native_root is not None:
        from lib.tasks_pkg.native_application import NativeRootConfiguration
        root_valid = isinstance(native_root, NativeRootConfiguration)
    html_o, host_o, root_o = (app.extensions.get(k) for k in ('tofu_html_projection', 'tofu_native_host', 'tofu_native_application'))
    plan = _tail_call('app.assembly_validate', {
        'native_token_count_is_bool': type(native_token_count) is bool,
        'native_token_count': bool(native_token_count), 'has_native_image': native_image is not None,
        'has_native_html_factory': native_html_factory is not None,
        'native_html_factory_callable': callable(native_html_factory),
        'has_native_root': native_root is not None, 'native_root_valid': root_valid,
        'already_assembled': bool(app.extensions.get(marker)),
        'html_factory_matches': html_o is not None and html_o.factory is native_html_factory,
        'native_image_matches': host_o is not None and host_o.image is native_image and host_o.token_count_enabled == native_token_count,
        'native_root_matches': root_o is not None and root_o.configuration is native_root,
        'discover_plugins_env': os.environ.get('TOFU_DISCOVER_PLUGINS', ''),
    })
    if plan['already_assembled']:
        return False
    if not app.secret_key:
        app.secret_key = secret_key
    if app.config.get('MAX_CONTENT_LENGTH') is None:
        app.config['MAX_CONTENT_LENGTH'] = max_content_length
    for name, handler in startup_handlers:
        add_startup_handler(app, handler, name=name)
    for name, handler in shutdown_handlers:
        add_shutdown_handler(app, handler, name=name)
    if native_image is not None:
        from lib.tasks_pkg.native_host import register_native_host
        register_native_host(app, image=native_image, token_count=native_token_count)
        if native_root is not None:
            from lib.tasks_pkg.native_application import register_native_application
            register_native_application(app, configuration=native_root)
    if native_html_factory is not None:
        from lib.knowledge.html_application import register_html_projection
        register_html_projection(app, factory=native_html_factory)
    from routes.api_v1.auth import (
        attach_rate_headers, auth_before_request, local_kernel_host_fence, release_browser_poll_admission_on_teardown,
    )
    configure_api_version_policy(app)
    register_request_lifecycle(
        app, before_storage_write_fence=(local_kernel_host_fence, legacy_api_upgrade_before_request),
        distributed_preview_read_only=distributed_preview_read_only,
    )
    policy = body_policy or build_http_body_policy()
    register_http_body_policy(app, policy)
    register_http_compression(app)
    register_method_override(app)
    register_plugin_frontend(app)
    from routes import register_all
    register_all(app, discover_plugins=plan['discover_plugins'])
    from lib.router.owner_settings import register_settings_backend
    from routes.config import SettingsBackend
    register_settings_backend(SettingsBackend(app))
    app.before_request(auth_before_request)
    app.after_request(attach_rate_headers)
    app.teardown_request(release_browser_poll_admission_on_teardown)
    register_static_cache_headers(app)
    register_static_route(
        app, offload=static_offload or _default_static_offload(static_dir),
        timeout=static_timeout, logger=logger, range_allows=static_range_allows,
    )
    register_http_error_handlers(app)
    desc = _tail_call('app.assembly_descriptor', {'static_dir': static_dir, 'blueprints': list(app.blueprints)})
    app.extensions[marker] = True
    app.extensions['tofu_app_assembly'] = {
        'static_dir': desc['static_dir'], 'body_policy': policy, 'blueprints': tuple(desc['blueprints']),
    }
    return True


def create_application(
    import_name: str, *, static_dir: str, logger: Logger, secret_key: str,
    config: Mapping[str, Any] | None = None, **kwargs: Any,
):
    app = create_base_app(import_name, config)
    configure_application(app, static_dir=static_dir, logger=logger, secret_key=secret_key, **kwargs)
    return app


__all__ = ['DEFAULT_MAX_CONTENT_LENGTH', 'configure_application', 'create_application']
