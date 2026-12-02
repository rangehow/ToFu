"""Machine-readable fixed-source extraction contract and grounded projection.

The helper model proposes findings and unresolved requests; this owner validates
quotes against received evidence and computes offsets. It never proves semantic
entailment, website completeness or absence. No transport or persistent state.
"""

from lib.search import _rust_cli as _rc

EXTRACTION_SCHEMA = {
    'type': 'object', 'additionalProperties': False,
    'required': ['findings', 'unresolved'],
    'properties': {
        'findings': {'type': 'array', 'maxItems': 12, 'items': {
            'type': 'object', 'additionalProperties': False,
            'required': ['fact', 'quote'], 'properties': {
                'fact': {'type': 'string', 'minLength': 1, 'maxLength': 1000},
                'quote': {'type': 'string', 'minLength': 1, 'maxLength': 2000}}}},
        'unresolved': {'type': 'array', 'maxItems': 12,
                       'items': {'type': 'string', 'minLength': 1, 'maxLength': 1000}},
    },
}


def project_extraction(reply, *, source, excerpt, exhaustive):
    """Validate the bounded response and render only source-addressable findings (Rust-backed)."""
    return _rc.call('host_search', {
        'action': 'project_extraction',
        'reply': str(reply),
        'source': str(source),
        'excerpt': str(excerpt),
        'exhaustive': bool(exhaustive),
    })
