"""Launch-derived budgets for classic local PDF extraction (pure-Rust bounds)."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from functools import lru_cache
import os
import sys

from lib.billing import _rust_bridge
from runtime_guards import resolve_resource_budget

PDF_WORKER_IDLE_HARD_MAX_SECONDS = 86_400
PDF_IMAGE_WIDTH_DEFAULT = 1_024
_CLASSIC_PDF_ENVIRONMENT_NAMES = (
    'TOFU_DEPLOYMENT_MODE',
    'TOFU_PDF_PROCESSES',
    'TOFU_PDF_PARSE_TIMEOUT',
    'TOFU_PDF_WORKER_IDLE_SECONDS',
)


@dataclass(frozen=True, slots=True)
class ClassicPdfBudget:
    """Idle process reuse, complete-text default and execution timing."""

    processes: int
    max_pages: int
    max_text_chars: int
    timeout_seconds: int
    worker_idle_seconds: int


def resolve_classic_pdf_budget(
    environment: Mapping[str, str] | None = None,
) -> ClassicPdfBudget:
    if environment is None:
        fingerprint = tuple(os.environ.get(name, '') for name in _CLASSIC_PDF_ENVIRONMENT_NAMES)
        return _resolve_cached_classic_pdf_budget(fingerprint)
    return _resolve_classic_pdf_budget_from_environment(environment)


@lru_cache(maxsize=64)
def _resolve_cached_classic_pdf_budget(fingerprint: tuple[str, ...]) -> ClassicPdfBudget:
    environment = {
        name: value for name, value in zip(_CLASSIC_PDF_ENVIRONMENT_NAMES, fingerprint) if value != ''
    }
    return _resolve_classic_pdf_budget_from_environment(environment)


def _resolve_classic_pdf_budget_from_environment(environment: Mapping[str, str]) -> ClassicPdfBudget:
    processes = resolve_resource_budget(
        'TOFU_PDF_PROCESSES', environment, minimum=1, maximum=2**31 - 1,
    )
    raw_timeout = environment.get('TOFU_PDF_PARSE_TIMEOUT', '')
    if raw_timeout is not None and not isinstance(raw_timeout, (str, int)):
        raise ValueError('TOFU_PDF_PARSE_TIMEOUT must be a nonnegative integer')
    timeout_seconds = int(_rust_bridge.call('pdf_policy_parse_timeout', {
        'raw': '' if raw_timeout is None else str(raw_timeout),
    }))
    if str(environment.get('TOFU_PDF_WORKER_IDLE_SECONDS', '')).strip() == '0':
        worker_idle_seconds = 0
    else:
        worker_idle_seconds = resolve_resource_budget(
            'TOFU_PDF_WORKER_IDLE_SECONDS', environment, maximum=PDF_WORKER_IDLE_HARD_MAX_SECONDS,
        )
    return ClassicPdfBudget(
        processes=processes,
        max_pages=0,
        max_text_chars=sys.maxsize,
        timeout_seconds=timeout_seconds,
        worker_idle_seconds=worker_idle_seconds,
    )


def classic_pdf_worker_idle_seconds(environment: Mapping[str, str] | None = None) -> float:
    return float(resolve_classic_pdf_budget(environment).worker_idle_seconds)


def bounded_pdf_pages(requested: object, budget: ClassicPdfBudget) -> int:
    del budget
    return int(_rust_bridge.call('pdf_policy_bounds', {'kind': 'pages', 'requested': requested}, sanitize=True))


def bounded_pdf_text_chars(requested: object, budget: ClassicPdfBudget) -> int:
    res = _rust_bridge.call('pdf_policy_bounds', {'kind': 'text_chars', 'requested': requested}, sanitize=True)
    return budget.max_text_chars if res is None else int(res)


def bounded_pdf_image_count(requested: object) -> int | None:
    res = _rust_bridge.call('pdf_policy_bounds', {'kind': 'image_count', 'requested': requested}, sanitize=True)
    return None if res is None else int(res)


def bounded_pdf_image_width(requested: object) -> int:
    return int(_rust_bridge.call('pdf_policy_bounds', {'kind': 'image_width', 'requested': requested}, sanitize=True))


__all__ = [
    'ClassicPdfBudget',
    'PDF_IMAGE_WIDTH_DEFAULT',
    'PDF_WORKER_IDLE_HARD_MAX_SECONDS',
    'bounded_pdf_image_count',
    'bounded_pdf_image_width',
    'bounded_pdf_pages',
    'bounded_pdf_text_chars',
    'classic_pdf_worker_idle_seconds',
    'resolve_classic_pdf_budget',
]
