"""Canonical process and extraction budgets for local knowledge."""

from __future__ import annotations

import os
from collections.abc import Mapping
from dataclasses import dataclass

from runtime_guards import resolve_resource_budget

from . import _rust_bridge


@dataclass(frozen=True, slots=True)
class KnowledgeVisualBudget:
    """Per-image validation policy; no corpus page or asset quota."""

    max_asset_bytes: int
    max_image_pixels: int


def _bounded_environment_int(
    name: str, default: int, minimum: int, maximum: int,
    environment: Mapping[str, str],
) -> int:
    res = _rust_bridge.call('knowledge_bounded_env_int', {
        'raw': environment.get(name),
        'default': default, 'minimum': minimum, 'maximum': maximum,
    })
    return int(res['value'])


def resolve_knowledge_visual_budget(
    environment: Mapping[str, str] | None = None,
) -> KnowledgeVisualBudget:
    """Resolve per-image encoded/decoded validation without traversal quotas."""
    env = os.environ if environment is None else environment
    res = _rust_bridge.call('knowledge_resolve_visual_budget', {
        'max_asset_bytes_raw': env.get('TOFU_KNOWLEDGE_MAX_ASSET_BYTES'),
        'max_image_pixels_raw': env.get('TOFU_KNOWLEDGE_MAX_IMAGE_PIXELS'),
    })
    return KnowledgeVisualBudget(
        max_asset_bytes=int(res['max_asset_bytes']),
        max_image_pixels=int(res['max_image_pixels']),
    )


def knowledge_enrichment_workers() -> int:
    """Idle worker reuse target; independent owners run on demand."""
    return resolve_resource_budget(
        'TOFU_KNOWLEDGE_ENRICH_WORKERS', minimum=1, maximum=16)


def knowledge_enrichment_worker_idle_seconds() -> float:
    """Idle residency before a reconstructible enrichment worker retires."""
    if os.environ.get(
            'TOFU_KNOWLEDGE_ENRICH_WORKER_IDLE_SECONDS', '').strip() == '0':
        return 0.0
    return float(resolve_resource_budget(
        'TOFU_KNOWLEDGE_ENRICH_WORKER_IDLE_SECONDS', maximum=86_400))


__all__ = [
    'KnowledgeVisualBudget',
    'knowledge_enrichment_worker_idle_seconds',
    'knowledge_enrichment_workers',
    'resolve_knowledge_visual_budget',
]
