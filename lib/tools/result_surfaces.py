"""Unified result views and bounded audit (pure-Rust backed)."""
from __future__ import annotations

from collections.abc import Mapping

from lib.tools import _rust_bridge as _bridge
from lib.tools.result_surfaces_generated import CONTRACT

LIMITS = CONTRACT['limits']


def result_policy(tool_name):
    return dict(_bridge.call('result_policy', {'tool_name': str(tool_name or '')}))


def requires_canonical_budget(tool_name):
    """Some model projections require canonical retention in every wrapper mode."""
    return bool(_bridge.call('requires_canonical_budget', {'tool_name': str(tool_name or '')}))


def project_model_source(tool_name, source):
    if not isinstance(source, str):
        return source
    projected = str(
        _bridge.call(
            'project_model_source',
            {'tool_name': str(tool_name or ''), 'source': source},
        )
    )
    return source if projected == source else projected


def audit_model_result(content):
    return dict(_bridge.call('audit_model_result', {'content': content}, sanitize=True))


def inspect_tool_round(row, *, preview_chars=None):
    return dict(
        _bridge.call(
            'inspect_tool_round',
            {
                'row': dict(row) if isinstance(row, Mapping) else {},
                'preview_chars': int(preview_chars) if preview_chars is not None else None,
            },
            sanitize=True,
        )
    )


def inspect_swarm_notification(preview, *, preview_chars=None):
    return dict(
        _bridge.call(
            'inspect_swarm_notification',
            {
                'preview': dict(preview) if isinstance(preview, Mapping) else {},
                'preview_chars': int(preview_chars) if preview_chars is not None else None,
            },
            sanitize=True,
        )
    )


def inspect_result_document(document, *, tool_call_id=None, max_results=None, preview_chars=None):
    """One Turn-native observation interface for live, historical and synthetic calls."""
    return dict(
        _bridge.call(
            'inspect_result_document',
            {
                'document': dict(document) if isinstance(document, Mapping) else {},
                'tool_call_id': str(tool_call_id) if tool_call_id else None,
                'max_results': int(max_results) if max_results is not None else None,
                'preview_chars': int(preview_chars) if preview_chars is not None else None,
            },
            sanitize=True,
        )
    )
