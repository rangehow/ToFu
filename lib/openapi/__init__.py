"""lib/openapi/ — OpenAPI 3.1 spec generation (facade package)."""

from __future__ import annotations

from lib.log import get_logger
from lib.openapi._docs import redoc_html, swagger_html
from lib.openapi._meta import api_meta
from lib.openapi._paths import (
    _FLASK_VAR_RE,
    _SKIP_PATTERNS,
    _auto_tags,
    _default_description,
    _flask_to_openapi_path,
    _path_parameters,
    _skip_rule,
)
from lib.openapi._schema import (
    _components,
    _default_responses,
    _tofu_config_schema,
    media_responses,
)
from lib.openapi._spec import build_spec
from lib.openapi._wire import inline_schema_definition, schema_definition

logger = get_logger(__name__)

__all__ = [
    'media_responses', 'api_meta', 'build_spec', 'inline_schema_definition',
    'schema_definition', 'swagger_html', 'redoc_html',
]
