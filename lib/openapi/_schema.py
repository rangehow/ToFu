"""lib/openapi/_schema.py — OpenAPI ``components`` + response templates (Rust-backed)."""

from __future__ import annotations

from lib.error_envelope import typed_error_envelope_schema
from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def _default_responses() -> dict:
    return _tail_call('openapi.default_responses')


def media_responses(*media_types: str, conditional: bool = False) -> dict:
    """Declare success media without guessing product/file shape from a MIME."""
    return _tail_call('openapi.media_responses', {
        'media_types': list(media_types),
        'conditional': bool(conditional),
    })


def _tofu_config_schema() -> dict:
    from lib.agent_loop.agent_options import TofuOptions
    return TofuOptions.openapi_schema()


def _components() -> dict:
    from lib.generated_api_v4 import OPENAPI_DOCUMENT
    return _tail_call('openapi.components', {
        'typed_error_envelope': typed_error_envelope_schema(),
        'tofu_config': _tofu_config_schema(),
        'generated_components': OPENAPI_DOCUMENT['components'],
    })
