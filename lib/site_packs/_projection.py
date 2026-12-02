"""Project pack manifests onto the browser adapter registry."""

from __future__ import annotations

from lib.browser.adapters import AdapterCommand, SiteAdapter

from ._interpreter import operation_capabilities, operation_handler
from ._manifest import PackManifest


def pack_to_adapter(pack: PackManifest) -> SiteAdapter:
    commands = tuple(
        AdapterCommand(
            op.name, op.description, access=op.access, input_schema=op.input_schema,
            output_schema=op.output_schema, required_capabilities=operation_capabilities(op),
            min_interval_s=op.min_interval_s, cooldown_s=op.cooldown_s, session=op.session,
            window_mode=op.window_mode, timeout=op.timeout, handler=operation_handler(pack, op),
        )
        for op in pack.operations
    )
    return SiteAdapter(
        id=pack.id, name=pack.name, domains=pack.domains, aliases=pack.aliases, commands=commands,
        login_url=pack.auth.login_url if pack.auth else '',
        risk_notice=pack.auth.risk_notice if pack.auth else '',
        builtin=False, version=pack.version, routing_hint=pack.routing_hint,
    )
