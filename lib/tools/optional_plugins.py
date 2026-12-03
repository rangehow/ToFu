"""Bundled optional tool plugins, enabled through the ordinary plugin allow-list (pure-Rust backed)."""
from __future__ import annotations

from dataclasses import replace
from typing import Any

from lib.log import get_logger
from lib.tools import _rust_bridge as _bridge
from lib.tools.environment_capabilities import BROWSER, NODE  # noqa: F401
from lib.tools.registry._plugins import resolve_enabled_plugins
from lib.tools.registry._spec import ToolContext, ToolSpec, all_specs, spec_from_descriptor

logger = get_logger(__name__)

_BUNDLED_DISCOVERY_ALIASES: dict[str, tuple[str, ...]] = {
    k: tuple(v) for k, v in _bridge.call('registry_bundled_aliases', {}).items()
}


def bundled_plugin_search_availability(cfg: dict, query: Any, namespace: Any,
                                       usable_tool_names) -> list[dict]:
    """Explain dormant bundled plugins a search names but this task cannot call."""
    enabled = resolve_enabled_plugins(cfg if isinstance(cfg, dict) else {})
    specs_payload = [
        {
            'key': s.key, 'source': s.source, 'plugin_name': s.plugin_name,
            'gate': s.gate, 'provides': sorted(s.provides),
        }
        for s in all_specs()
    ]
    return list(_bridge.call(
        'registry_bundled_plugin_availability',
        {
            'specs': specs_payload,
            'enabled': None if enabled is None else sorted(enabled),
            'query': str(query or ''),
            'namespace': str(namespace or ''),
            'usable_tool_names': [str(v) for v in (usable_tool_names or ())],
        },
        sanitize=True,
    ))


def _build_image_gen(ctx: ToolContext) -> list[dict]:
    from lib.tools.image_gen import GENERATE_IMAGE_TOOL
    logger.debug('[Task %s] 🎨 Image generation tool available', ctx.tid)
    return [GENERATE_IMAGE_TOOL]


def _build_motion_video(ctx: ToolContext) -> list[dict]:
    if not ctx.durable_state_available or not ctx.project_ready:
        return []
    from lib.tools.motion_video import MOTION_VIDEO_TOOLS
    logger.debug('[Task %s] Motion-video tools enabled (%d)', ctx.tid, len(MOTION_VIDEO_TOOLS))
    return list(MOTION_VIDEO_TOOLS)


def _build_produce(ctx: ToolContext) -> list[dict]:
    if not ctx.durable_state_available:
        return []
    from lib.tools.produce import (
        PRODUCE_REPORT_TOOL, PRODUCE_RESEARCH_TOOL, PRODUCE_SLIDES_TOOL, PRODUCE_VIDEO_TOOL,
    )
    logger.debug('[Task %s] produce_video/produce_report/produce_research/produce_slides tools enabled', ctx.tid)
    return [PRODUCE_VIDEO_TOOL, PRODUCE_REPORT_TOOL, PRODUCE_RESEARCH_TOOL, PRODUCE_SLIDES_TOOL]


def _build_produce_edits(ctx: ToolContext) -> list[dict]:
    if not ctx.durable_state_available:
        return []
    from lib.tools.produce import (
        EDIT_SLIDES_TOOL, EDIT_VIDEO_TOOL, PATCH_SLIDES_TOOL,
        RESTYLE_SLIDES_TOOL, REVERT_SLIDES_TOOL, REVERT_VIDEO_TOOL,
    )
    logger.debug('[Task %s] edit/revert tools for produced artifacts enabled', ctx.tid)
    return [EDIT_SLIDES_TOOL, EDIT_VIDEO_TOOL, PATCH_SLIDES_TOOL,
            RESTYLE_SLIDES_TOOL, REVERT_SLIDES_TOOL, REVERT_VIDEO_TOOL]


def _build_paper_build(ctx: ToolContext) -> list[dict]:
    if not ctx.durable_state_available or not ctx.project_ready:
        return []
    from lib.tools.paper_build import PAPER_ARXIV_IMPORT_TOOL, PAPER_BUILD_TOOL, PAPER_LAYOUT_TOOL
    from lib.tools.paper_edits import PAPER_PROPOSE_EDITS_TOOL
    return [PAPER_BUILD_TOOL, PAPER_LAYOUT_TOOL, PAPER_ARXIV_IMPORT_TOOL, PAPER_PROPOSE_EDITS_TOOL]


def _build_paper_citations(ctx: ToolContext) -> list[dict]:
    if not ctx.durable_state_available or not ctx.project_ready:
        return []
    from lib.tools.paper_citations import (
        PAPER_CITATION_AUDIT_TOOL, PAPER_CITE_INSERT_TOOL, PAPER_CITE_SEARCH_TOOL,
    )
    return [PAPER_CITE_SEARCH_TOOL, PAPER_CITE_INSERT_TOOL, PAPER_CITATION_AUDIT_TOOL]


def _build_paper_quality(ctx: ToolContext) -> list[dict]:
    if not ctx.durable_state_available or not ctx.project_ready:
        return []
    from lib.tools.paper_quality import PAPER_CHECK_TOOL, PAPER_REVIEW_TOOL, PAPER_SCAFFOLD_TOOL
    return [PAPER_CHECK_TOOL, PAPER_REVIEW_TOOL, PAPER_SCAFFOLD_TOOL]


def _build_local_serve(ctx: ToolContext) -> list[dict]:
    if not ctx.durable_state_available or ctx.lean or not ctx.has_base_tools:
        return []
    import os
    if os.environ.get('TOFU_LOCAL_SERVE', '1').strip().lower() in ('0', 'false', 'no', 'off'):
        return []
    from lib.local_serve.tool_defs import LOCAL_SERVE_TOOLS
    logger.debug('[Task %s] 🖥️ Local-serve tools enabled (%d tools)', ctx.tid, len(LOCAL_SERVE_TOOLS))
    return list(LOCAL_SERVE_TOOLS)


_BUILDERS = {
    'image_gen': _build_image_gen,
    'motion_video': _build_motion_video,
    'produce': _build_produce,
    'produce_edits': _build_produce_edits,
    'paper_build': _build_paper_build,
    'paper_citations': _build_paper_citations,
    'paper_quality': _build_paper_quality,
    'local_serve': _build_local_serve,
}

_EXPOSURE_GATES = {
    'image_gen': lambda ctx: ctx.image_gen_enabled,
    'produce': lambda ctx: ctx.search_mode in ('single', 'multi') or ctx.search_enabled,
    'paper_build': lambda ctx: ctx.project_ready,
    'paper_citations': lambda ctx: ctx.project_ready,
    'paper_quality': lambda ctx: ctx.project_ready,
}


def build_optional_specs() -> list[ToolSpec]:
    descriptors = _bridge.call('registry_optional_specs', {})
    specs: list[ToolSpec] = []
    for desc in descriptors:
        key = desc['key']
        overrides: dict[str, Any] = {}
        if key in _EXPOSURE_GATES:
            overrides['exposure_gate'] = _EXPOSURE_GATES[key]
        specs.append(spec_from_descriptor(desc, _BUILDERS[key], **overrides))
    return specs


def register_bundled_plugins(register):
    """Use the same stamped ToolSpec registry and per-request plugin gate."""
    owners = {
        'image_gen': 'image_generation', 'motion_video': 'production',
        'produce': 'production', 'produce_edits': 'production',
        'paper_build': 'papers', 'paper_citations': 'papers',
        'paper_quality': 'papers', 'local_serve': 'local_models',
    }
    for spec in build_optional_specs():
        changes: dict[str, Any] = dict(source='plugin', plugin_name=owners[spec.key], host_owned=True)
        if spec.key in {'produce', 'produce_edits'}:
            changes.update(exposure_gate=None, gate='config.plugins: production')
        elif spec.key == 'image_gen':
            changes.update(gate='图片生成开关或 config.plugins: image_generation',
                           exposure_gate=None, pin_on_exposure=False)
        else:
            changes.update(gate='config.plugins: ' + owners[spec.key])
        register(replace(spec, **changes))
