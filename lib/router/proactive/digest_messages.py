"""Owner-facing copy for the deterministic daily digest, in every UI language (Rust cutover)."""
from __future__ import annotations

import json
import os

from lib.agent_core.storage_errors import StorageError
from lib.channels._rust_bridge import call as _rust
from lib.http_transport.ui_languages import (
    DEFAULT_UI_LANGUAGE,
    UI_LANGUAGE_MANIFEST_PATH,
    UI_LANGUAGES,
)
from lib.log import get_logger

LANGUAGE_UNAVAILABLE = 'language_unavailable'


class UiLanguageUnavailable(StorageError):
    """The stored UI-language mirror could not be read; it is not absent."""

    def __init__(self, error: StorageError):
        super().__init__(
            error.code, 'UI language storage operation failed',
            retryable=error.retryable, retry_after_ms=error.retry_after_ms,
            operation_id=error.operation_id,
            request_not_dispatched=error.request_not_dispatched,
            wire_code=error.wire_code)


logger = get_logger(__name__)

_LOCALES_DIR = os.path.join(
    os.path.dirname(UI_LANGUAGE_MANIFEST_PATH), 'locales')


def normalize_language(language: str | None) -> str:
    """Normalize explicit and stored choices to the manifest-supported code."""
    return str(_rust('router.digest_messages.normalize_language', {
        'language': None if language is None else str(language),
    })['language'])


def messages(language: str | None) -> dict[str, str]:
    """The digest copy for ``language``; an unknown code gets the manifest default."""
    return dict(_rust('router.digest_messages.messages', {
        'language': None if language is None else str(language),
    })['messages'])


def error_titles(language: str | None) -> dict[str, str]:
    """The shipped UI catalog's ``err.k.<kind>.title`` entries for ``language``."""
    code = normalize_language(language)
    try:
        with open(os.path.join(_LOCALES_DIR, f'{code}.json'), encoding='utf-8') as handle:
            catalog = json.load(handle)
    except (OSError, ValueError) as error:
        logger.warning('[Digest] UI catalog %s unavailable: %s', code, error)
        return {}
    if not isinstance(catalog, dict):
        return {}
    return {key: value for key, value in catalog.items()
            if key.startswith('err.k.') and key.endswith('.title') and isinstance(value, str)}


def resolve_ui_language(owner: int, *, client=None) -> str:
    """Read the owner's confirmed UI-language mirror at assembly start."""
    from lib.ui_language_settings import read_ui_language

    try:
        return read_ui_language(owner, client=client)['language'] or DEFAULT_UI_LANGUAGE
    except StorageError as error:
        raise UiLanguageUnavailable(error) from None


__all__ = ['LANGUAGE_UNAVAILABLE', 'UI_LANGUAGES', 'UiLanguageUnavailable', 'error_titles',
           'messages', 'normalize_language', 'resolve_ui_language']
