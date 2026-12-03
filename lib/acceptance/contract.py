"""Owner review wire authority; lazy schema validation and OpenAPI projection (Rust-backed)."""

from functools import lru_cache
import json
from pathlib import Path

from lib.error_envelope import BadRequest
from lib.server_boot._tail_bridge import call as _tail_call


@lru_cache(maxsize=1)
def contract() -> dict:
    return json.loads((Path(__file__).resolve().parents[2] /
                       'contracts/artifact_review_v1.schema.json').read_text())


def validate(value, name='ArtifactReviewCommand'):
    res = _tail_call('acceptance.validate_schema', {
        'schema': contract(), 'name': name, 'value': value,
    }, sanitize=True, strict=False)
    if not res['valid']:
        if res['is_command']:
            raise BadRequest(res['error_message'])
        raise ValueError(res['error_message'])
    return value
