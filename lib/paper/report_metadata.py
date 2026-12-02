"""Cross-process report usage and recorded-cost projection — Rust-backed single path."""

from collections.abc import Mapping

from lib.paper._rust_bridge import call as _rust_call, sanitize_json


REPORT_TOKEN_FIELDS = {
    'prompt_tokens': 'promptTokens',
    'completion_tokens': 'completionTokens',
    'cache_read_tokens': 'cacheReadTokens',
    'cache_write_tokens': 'cacheWriteTokens',
    'reasoning_tokens': 'reasoningTokens',
}


def recorded_usage_integer(value) -> int:
    """Read stored integer usage without coercing strings, booleans or floats."""
    return int(_rust_call('recorded_usage_integer', {'value': sanitize_json(value)}))


def _project_metadata(metadata: Mapping) -> dict:
    projected: dict = {}
    for field in (*REPORT_TOKEN_FIELDS.values(), 'costCny', 'costUsd',
                  'totalCostCny', 'totalCostUsd'):
        if field in metadata:
            projected[field] = sanitize_json(metadata[field])
    passes = metadata.get('secondPasses')
    if isinstance(passes, Mapping):
        projected['secondPasses'] = {
            str(key): sanitize_json(dict(entry)) if isinstance(entry, Mapping) else sanitize_json(entry)
            for key, entry in passes.items()
        }
    return projected


def recompute_report_totals(metadata: dict) -> None:
    """Sum body and pass records; never look up current model prices."""
    res = _rust_call('recompute_report_totals', {'metadata': _project_metadata(metadata)})
    metadata['totalUsage'] = res['totalUsage']
    for total_field in ('totalCostCny', 'totalCostUsd'):
        if total_field in res:
            metadata[total_field] = res[total_field]


def merge_report_second_pass(metadata: dict, name: str, entry: dict) -> dict:
    """Replace one pass while retaining sibling metadata and recorded costs."""
    res = _rust_call(
        'merge_report_second_pass',
        {
            'metadata': _project_metadata(metadata),
            'name': name,
            'entry': sanitize_json(dict(entry) if isinstance(entry, Mapping) else entry),
        },
    )
    passes = metadata.get('secondPasses')
    if not isinstance(passes, dict):
        passes = {}
        metadata['secondPasses'] = passes
    passes[name] = entry
    metadata['totalUsage'] = res['totalUsage']
    for total_field in ('totalCostCny', 'totalCostUsd'):
        if total_field in res:
            metadata[total_field] = res[total_field]
    return metadata
