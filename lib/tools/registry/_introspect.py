"""lib/tools/registry/_introspect.py — Live tool-registry inventory (pure-Rust backed)."""

from __future__ import annotations

import time
from typing import Any

from lib.log import get_logger
from lib.tools import _rust_bridge as _bridge
from lib.tools.registry._spec import ToolContext, all_specs

logger = get_logger(__name__)


def _reference_context(*, owner_user_id: int = 0) -> ToolContext:
    feats: dict[str, Any] = {}
    try:
        import lib as _lib  # type: ignore
        saved = getattr(_lib, '_SAVED_CONFIG', None) or {}
        raw = saved.get('features')
        if isinstance(raw, dict):
            feats = raw
    except Exception as e:
        logger.debug('[ToolInventory] saved config unavailable: %s', e)
    return ToolContext(
        cfg={}, task_id='tool-inventory', project_path='', project_enabled=False,
        search_mode='multi', search_enabled=True, fetch_enabled=True, code_exec_enabled=False,
        browser_enabled=bool(feats.get('browserEnabled', False)),
        desktop_enabled=bool(feats.get('desktopEnabled', False)),
        image_gen_enabled=bool(feats.get('imageGenEnabled', False)),
        human_guidance_enabled=bool(feats.get('humanGuidanceEnabled', False)),
        scheduler_enabled=True, messages=[], enabled_plugins=set(),
        owner_user_id=int(owner_user_id), schema_preview=True,
    )


def _schema_name(schema: dict) -> str:
    fn = schema.get('function') if isinstance(schema, dict) else None
    if isinstance(fn, dict) and fn.get('name'):
        return str(fn['name'])
    return str(schema.get('name') or '') if isinstance(schema, dict) else ''


def _schema_description(schema: dict) -> str:
    fn = schema.get('function') if isinstance(schema, dict) else None
    if isinstance(fn, dict):
        return str(fn.get('description') or '')
    return str(schema.get('description') or '') if isinstance(schema, dict) else ''


def _required_params(schema: dict) -> list[str]:
    fn = schema.get('function') if isinstance(schema, dict) else None
    params = (fn or {}).get('parameters') if isinstance(fn or {}, dict) else None
    if isinstance(params, dict) and isinstance(params.get('required'), list):
        return [str(p) for p in params['required']]
    return []


def _handler_coverage() -> tuple[set[str], set[str]]:
    bound: set[str] = set()
    writes: set[str] = set()
    try:
        import lib.tasks_pkg.handlers  # noqa: F401
        from lib.tasks_pkg.executor import tool_registry
        bound = {name for name, _c, _d in tool_registry.list_tools()}
    except Exception as e:
        logger.debug('[ToolInventory] dispatch registry unavailable: %s', e)
    try:
        from lib.tasks_pkg.tool_dispatch._flags import _WRITE_TOOLS
        writes = set(_WRITE_TOOLS)
    except Exception as e:
        logger.debug('[ToolInventory] write partition unavailable: %s', e)
    return bound, writes


def _mcp_rows(owner_user_id) -> list[dict]:
    rows: list[dict] = []
    try:
        from lib.mcp import get_bridge
        bridge = get_bridge(owner_user_id)
        if not bridge or not bridge.connected:
            return []
        safety: dict[str, bool] = {}
        try:
            safety = bridge.get_tool_safety()
        except Exception as e:
            logger.debug('[ToolInventory] mcp safety map failed: %s', e)
        for ns, info, disabled in bridge.tool_index_rows():
            odef = info.get('openai_def') or {}
            rows.append({
                'name': ns, 'description': _schema_description(odef)[:300],
                'required': _required_params(odef), 'write': not safety.get(ns, False),
                'handler': True, 'enabled': not disabled, 'server': info.get('server_name', ''),
            })
    except Exception as e:
        logger.debug('[ToolInventory] MCP enumeration failed: %s', e)
    return rows


def _mcp_servers(owner_user_id) -> list[dict]:
    try:
        from lib.mcp import get_bridge
        bridge = get_bridge(owner_user_id)
        return bridge.list_servers() if bridge else []
    except Exception as e:
        logger.debug('[ToolInventory] MCP server list failed: %s', e)
        return []


def build_tool_inventory(*, owner_user_id: int = 0) -> dict:
    """Assemble the full live inventory via pure-Rust grouping & row builder."""
    ctx = _reference_context(owner_user_id=owner_user_id)
    bound, writes = _handler_coverage()
    try:
        from lib.tools.registry._plugins import available_plugins
        installed_plugins = available_plugins()
    except Exception as e:
        logger.debug('[ToolInventory] plugin list failed: %s', e)
        installed_plugins = []

    specs = all_specs()
    contributions: dict[str, list[dict]] = {}
    build_errors: dict[str, str] = {}
    running_count = 0
    for phase in ('base', 'capability'):
        for spec in specs:
            if spec.phase != phase or (spec.source == 'plugin' and not ctx.plugin_allowed(spec.plugin_name)):
                continue
            ctx.current_count = running_count
            try:
                schemas = spec.build(ctx) or []
            except Exception as e:
                logger.warning('[ToolInventory] spec %s build failed during inventory: %s', spec.key, e)
                schemas = []
                build_errors[spec.key] = str(e)
            contributions[spec.key] = schemas
            running_count += len(schemas)
        if phase == 'base':
            ctx.has_base_tools = running_count > 0

    entries: list[dict] = []
    for spec in specs:
        schemas = contributions.get(spec.key, [])
        gate_state, gate_reason = 'on', ''
        if spec.source == 'plugin' and not ctx.plugin_allowed(spec.plugin_name):
            gate_state, gate_reason = 'off', 'plugin_not_allowlisted'
            try:
                schemas = spec.build(ctx) or []
            except Exception as e:
                logger.warning('[ToolInventory] plugin spec %s catalogue build failed: %s', spec.key, e)
                schemas = []
                gate_reason = f'catalog_build_error: {e}'
        elif spec.key in build_errors:
            gate_state, gate_reason = 'error', f'build_error: {build_errors[spec.key]}'
        entries.append({
            'key': spec.key, 'category': spec.category, 'phase': spec.phase,
            'source': spec.source, 'plugin_name': spec.plugin_name,
            'description': spec.description, 'gate': getattr(spec, 'gate', ''),
            'provides': sorted(spec.provides),
            'compatibility_tools': sorted(getattr(spec, 'compatibility_tools', frozenset())),
            'contextual_tools': sorted(getattr(spec, 'contextual_tools', frozenset())),
            'write_tools': sorted(spec.write_tools),
            'confirmation_tools': sorted(spec.confirmation_tools),
            'auto_approval_tools': sorted(spec.auto_approval_tools),
            'has_handler': spec.handler is not None,
            'catalog_active_only': bool(spec.catalog_active_only),
            'gate_state': gate_state, 'gate_reason': gate_reason,
            'schemas': schemas,
        })

    built = _bridge.call(
        'registry_build_inventory_rows',
        {
            'entries': entries,
            'bound_names': sorted(bound),
            'write_names': sorted(writes),
            'mcp_rows': _mcp_rows(owner_user_id),
            'mcp_servers': _mcp_servers(owner_user_id),
        },
        sanitize=True,
    )
    groups = built['groups']
    return {
        'scope': 'global_registry',
        'generated_at': time.strftime('%Y-%m-%dT%H:%M:%S%z'),
        'reference': {
            'search_mode': ctx.search_mode,
            'project_attached': bool(ctx.project_enabled),
            'browser_enabled': ctx.browser_enabled,
            'desktop_enabled': ctx.desktop_enabled,
            'image_gen_enabled': ctx.image_gen_enabled,
            'human_guidance_enabled': ctx.human_guidance_enabled,
            'mcp_enabled': ctx.cfg.get('mcpEnabled', True),
            'note': ('Gates evaluated against server defaults for a plain '
                     'chat turn (no project attached). Per-request states '
                     '(conv-ref @-mention, per-request plugin allow-lists, '
                     'project tools) are shown as registered-but-gated.'),
        },
        'installed_plugins': installed_plugins,
        'totals': {
            'families': sum(len(g['families']) for g in groups),
            'tools': int(built['total_tools']),
            'active': int(built['active_tools']),
        },
        'groups': groups,
    }


__all__ = ['build_tool_inventory']
