"""Bounded, request-local tool API documentation for code-first experiments (pure-Rust backed)."""

from __future__ import annotations

import copy
import json

from lib.tools import _rust_bridge as _bridge

CODE_API_INLINE_TARGET_TOKENS = 1200
MAX_CODE_API_BYTES = 32768
MAX_CODE_API_METHODS = 64
MAX_CODE_API_INDEX_SUMMARY_CHARS = 120


def _json(value):
    return json.dumps(value, ensure_ascii=True, sort_keys=True, separators=(',', ':'), allow_nan=False)


def _type(schema, depth=0):
    """Render bounded convenience types via pure-Rust `tofu-tools`."""
    return str(_bridge.call('code_api_type', {'schema': schema, 'depth': int(depth)}, sanitize=True))


def _strict_catalog(catalog):
    """Verify catalog items are finite JSON before crossing the RPC boundary."""
    items = list(catalog or ())
    json.dumps(items, allow_nan=False)
    return items


def _compile_complete_code_api_action(catalog, action, *, count_tokens, excluded_names):
    try:
        items = _strict_catalog(catalog)
    except (TypeError, ValueError, RecursionError):
        return None, {'reason': 'code_api_invalid_schema'}
    prep = _bridge.call(
        'prepare_complete_code_api',
        {'catalog': items, 'excluded_names': sorted(str(n) for n in (excluded_names or ()))},
    )
    if not prep.get('ok'):
        return None, dict(prep.get('proof') or {'reason': 'code_api_invalid_schema'})
    documentation = prep['documentation']
    result = copy.deepcopy(action)
    result['function']['description'] += '\n' + documentation
    tokens = count_tokens([result])
    if tokens > CODE_API_INLINE_TARGET_TOKENS:
        return None, {'reason': 'code_api_token_bound', 'projectedTokens': tokens}
    return result, {
        'reason': 'code_api_compiled',
        'schemaTokens': tokens,
        'methodNames': list(prep['methodNames']),
        'schemaGroupCount': int(prep['schemaGroupCount']),
        'apiSha256': str(prep['apiSha256']),
    }


def compile_code_api_action(catalog, action, *, count_tokens, excluded_names,
                            discovery_result_chars):
    """Document small catalogs completely; discover larger catalogs on demand."""
    result, proof = _compile_complete_code_api_action(
        catalog, action, count_tokens=count_tokens, excluded_names=excluded_names)
    if result is not None or proof['reason'] not in {
            'code_api_metadata_bound', 'code_api_token_bound'}:
        return result, proof
    try:
        items = _strict_catalog(catalog)
    except (TypeError, ValueError, RecursionError):
        return None, {'reason': 'code_api_invalid_schema'}
    prep = _bridge.call(
        'prepare_discovery_code_api',
        {
            'catalog': items,
            'excluded_names': sorted(str(n) for n in (excluded_names or ())),
            'discovery_result_chars': int(discovery_result_chars),
        },
    )
    if not prep.get('ok'):
        return None, dict(prep.get('proof') or {'reason': 'code_api_invalid_schema'})
    documentation_head = prep['documentation']
    entries = list(prep['entries'])
    method_count = int(prep['methodCount'])
    result = copy.deepcopy(action)
    base_description = result['function']['description'] + '\n' + documentation_head

    def render_index(count):
        result['function']['description'] = (
            base_description + '\nMethod index (' + str(count) + '/' + str(method_count)
            + '; names and brief summaries only; unlisted methods remain searchable):\n['
            + ','.join(entries[:count]) + ']'
        )
        return count_tokens([result])

    lower, upper = 0, len(entries)
    while lower < upper:
        middle = (lower + upper + 1) // 2
        if render_index(middle) <= CODE_API_INLINE_TARGET_TOKENS:
            lower = middle
        else:
            upper = middle - 1
    tokens = render_index(lower)
    documentation = result['function']['description'][len(action['function']['description']) + 1:]
    api_sha256 = str(_bridge.call('sha256_hex', {'text': documentation}))
    return result, {
        'reason': 'code_api_discovery',
        'schemaTokens': tokens,
        'methodCount': method_count,
        'completeCatalogDocumented': False,
        'indexMethodCount': lower,
        'completeMethodIndex': lower == method_count,
        'exactSchemaDiscovery': True,
        'apiSha256': api_sha256,
    }
