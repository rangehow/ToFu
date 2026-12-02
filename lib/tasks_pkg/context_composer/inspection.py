"""Read-only source attribution for exported context and provider requests (Rust-backed)."""
from __future__ import annotations

from ._lineage_inspection import inspect_lineage, request_document
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call
from lib.tasks_pkg.wire_fingerprint import (
    cache_relevant_controls, capture_wire_message_evidence, marker_signature, wire_byte_region,
)


def _request_parts(document: dict, wire: bool) -> tuple[list[dict], object, list[dict]]:
    if not isinstance(document, dict):
        raise ValueError('Expected a JSON object containing messages or input')
    keys = [key for key in ('messages', 'input') if key in document]
    if len(keys) != 1:
        raise ValueError('Provide exactly one complete messages or input field')
    messages = document[keys[0]]
    if keys[0] == 'input' and isinstance(messages, str):
        messages = [{'role': 'user', 'content': messages}]
    if not isinstance(messages, list) or any(not isinstance(m, dict) for m in messages):
        raise ValueError('messages/input must be an array of message objects')
    manifest = document.get('contextManifest', [])
    if not isinstance(manifest, list) or any(not isinstance(row, dict) for row in manifest):
        raise ValueError('contextManifest must be an array of receipt objects')
    observed = messages if wire else [
        {key: value for key, value in message.items()
         if not key.startswith('_') and key != 'carrier'} for message in messages]
    system = document.get('instructions') if keys[0] == 'input' else document.get('system')
    return observed, system, manifest


def inspect_context(document: dict, *, wire: bool = False) -> dict:
    """Describe all observed carriers without copying prompt bodies or mutating input."""
    request = request_document(document)
    observed, system, manifest = _request_parts(request, wire)
    original = request.get('messages', request.get('input'))
    if isinstance(original, str):
        original = observed
    mapped, lineage, cache_observation = inspect_lineage(document, request, wire=wire)
    return dict(_rust_call('context.inspect_context_build', {
        'original': original,
        'system': system,
        'manifest': manifest,
        'wire': bool(wire),
        'mapped': mapped,
        'lineage': lineage,
        'cache_observation': cache_observation,
    }))


def compare_context(before: dict, after: dict, *, wire: bool = False) -> dict:
    """Locate the first changed prior message and separately compare prefix regions."""
    old_report, new_report = inspect_context(before, wire=wire), inspect_context(after, wire=wire)
    before, after = request_document(before), request_document(after)
    old_messages, old_system, _ = _request_parts(before, wire)
    new_messages, new_system, _ = _request_parts(after, wire)
    old, new = (capture_wire_message_evidence(messages)
                for messages in (old_messages, new_messages))
    old_regions, new_regions = (
        wire_byte_region(system, doc.get('tools'), cache_relevant_controls(doc))
        for doc, system in ((before, old_system), (after, new_system)))
    return dict(_rust_call('context.compare_context_finalize', {
        'old_report': old_report,
        'new_report': new_report,
        'old_message_bytes': old.message_bytes,
        'new_message_bytes': new.message_bytes,
        'old_field_bytes': old.field_bytes,
        'new_field_bytes': new.field_bytes,
        'old_canonical': old.canonical,
        'new_canonical': new.canonical,
        'old_message_count': len(old_messages),
        'new_message_count': len(new_messages),
        'old_regions': old_regions,
        'new_regions': new_regions,
        'model_changed': before.get('model') != after.get('model'),
        'params_changed': (not wire) and (before.get('params') != after.get('params')),
        'shape_changed': (
            ('messages' in before) != ('messages' in after)
            or isinstance(before.get('input'), str) != isinstance(after.get('input'), str)
        ),
        'cache_markers_changed': marker_signature(before) != marker_signature(after),
    }))
