"""Request-shape contract for slide production jobs (single-path pure Rust)."""

from __future__ import annotations

from itertools import islice

from lib.slides._rust_bridge import call as _rust_call

DEFAULT_SLIDE_PAGES = 12
MIN_SLIDE_PAGES = 3
MAX_SLIDE_PAGES = 20
DEFAULT_SLIDE_SIZE = (1280, 720)
ALLOWED_SLIDE_SIZES = (
    DEFAULT_SLIDE_SIZE,
    (960, 540),
    (720, 540),
)
MAX_SLIDE_TOPIC_CHARS = 4000
MAX_SLIDE_STYLE_CHARS = 2000
MAX_SLIDE_MODEL_CHARS = 256
MAX_SLIDE_IMAGE_REFERENCES = 64
MAX_SLIDE_IMAGE_REFERENCE_CHARS = 4096

__all__ = [
    'ALLOWED_SLIDE_SIZES',
    'DEFAULT_SLIDE_PAGES',
    'DEFAULT_SLIDE_SIZE',
    'MAX_SLIDE_PAGES',
    'MAX_SLIDE_MODEL_CHARS',
    'MAX_SLIDE_IMAGE_REFERENCES',
    'MAX_SLIDE_STYLE_CHARS',
    'MAX_SLIDE_TOPIC_CHARS',
    'MIN_SLIDE_PAGES',
    'normalise_slide_page_count',
    'normalise_slide_briefs',
    'normalise_slide_image_references',
    'normalise_slide_model',
    'normalise_slide_size',
    'normalise_slide_style',
    'normalise_slide_topic',
    'normalise_slide_material',
]


def normalise_slide_page_count(value) -> int:
    """Clamp caller page count to the product's finite 3..20 contract."""
    return int(_rust_call(
        'slides_contracts_normalise_page_count', {'value': value}, sanitize=True))


def normalise_slide_size(value) -> tuple[int, int]:
    """Return one supported geometry or reject before allocating a browser."""
    res = _rust_call(
        'slides_contracts_normalise_size', {'value': value}, sanitize=True)
    return (int(res[0]), int(res[1]))


def _bounded_request_text(value, *, name: str, maximum: int,
                          required: bool = False) -> str:
    return str(_rust_call(
        'slides_contracts_bounded_request_text',
        {'value': value, 'name': name, 'maximum': maximum, 'required': required},
        sanitize=True,
    ))


def normalise_slide_topic(value) -> str:
    return str(_rust_call(
        'slides_contracts_normalise_topic', {'value': value}, sanitize=True))


def normalise_slide_material(value) -> str:
    """Caller-supplied evidence a deck must be grounded in, whole."""
    return str(_rust_call(
        'slides_contracts_normalise_material', {'value': value}, sanitize=True))


def normalise_slide_style(value) -> str:
    return str(_rust_call(
        'slides_contracts_normalise_style', {'value': value}, sanitize=True))


def normalise_slide_model(value) -> str:
    return str(_rust_call(
        'slides_contracts_normalise_model', {'value': value}, sanitize=True))


def normalise_slide_briefs(values, *, maximum: int) -> list[dict]:
    """Bound model-authored page fields before per-page prompt fan-out."""
    return list(_rust_call(
        'slides_contracts_normalise_briefs',
        {'values': values, 'maximum': int(maximum)},
        sanitize=True,
    ))


def normalise_slide_image_references(values) -> tuple[list[str], list[str]]:
    """Copy only a finite caller-reference prefix into durable task context."""
    if values is None:
        sampled = None
    elif isinstance(values, bytes):
        sampled = [str(values)]
    elif isinstance(values, str):
        sampled = [values]
    else:
        try:
            sampled = [
                str(item) if isinstance(item, bytes) else item
                for item in islice(iter(values), MAX_SLIDE_IMAGE_REFERENCES + 1)
            ]
        except TypeError as exc:
            raise ValueError('slide image references must be iterable') from exc
    res = _rust_call(
        'slides_contracts_normalise_image_references',
        {'values': sampled},
        sanitize=True,
    )
    return list(res['references']), list(res['findings'])
