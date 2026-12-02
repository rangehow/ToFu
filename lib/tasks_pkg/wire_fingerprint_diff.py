"""Pure comparisons for canonical and byte-level provider fingerprints (single-path Rust)."""
from __future__ import annotations

from lib.tasks_pkg._core_rust_bridge import call as _rust_call


def _validate_field_maps(items: list) -> None:
    for item in items:
        if item:
            fields = item.get('fields')
            if fields is not None and not hasattr(fields, 'get'):
                raise AttributeError(
                    f"'{type(fields).__name__}' object has no attribute 'get'"
                )


def diff_canonical(old: list, new: list, max_report: int = 8) -> list[str]:
    _validate_field_maps(old[:len(new)])
    _validate_field_maps(new[:len(old)])
    return _rust_call(
        'wire_fingerprint.diff_canonical',
        {'old': list(old), 'new': list(new), 'max_report': int(max_report)},
        sanitize=True,
    )


def first_changed_index(old: list, new: list) -> int:
    return int(_rust_call(
        'wire_fingerprint.first_changed_index',
        {'old': list(old), 'new': list(new)},
        sanitize=True,
    ))


def first_changed_byte_index(old: list, new: list) -> int:
    return int(_rust_call(
        'wire_fingerprint.first_changed_byte_index',
        {'old': list(old), 'new': list(new)},
        sanitize=True,
    ))


def diff_byte_prefix(old: list, new: list, max_report: int = 8) -> list[str]:
    return _rust_call(
        'wire_fingerprint.diff_byte_prefix',
        {'old': list(old), 'new': list(new), 'max_report': int(max_report)},
        sanitize=True,
    )


def diff_byte_field_prefix(old: list, new: list, max_report: int = 8) -> list[str]:
    return _rust_call(
        'wire_fingerprint.diff_byte_field_prefix',
        {'old': list(old), 'new': list(new), 'max_report': int(max_report)},
        sanitize=True,
    )


def diff_byte_region(old: dict | None, new: dict | None) -> list[str]:
    return _rust_call(
        'wire_fingerprint.diff_byte_region',
        {'old': old, 'new': new},
        sanitize=True,
    )


def diff_routing(old: dict | None, new: dict | None) -> list[str]:
    return _rust_call(
        'wire_fingerprint.diff_routing',
        {'old': old, 'new': new},
        sanitize=True,
    )
