"""Verified offline/online catalog download and installation service (Rust-backed)."""

from __future__ import annotations

import io
import sys
from typing import Any, Callable

from lib.identity import require_user_id
from lib.knowledge import _rust_bridge as _rb
from lib.log import get_logger
from lib.skills.catalog import get_catalog_entry
from lib.skills.installer import InstallerError, install_skill_package

logger = get_logger(__name__)

_DOWNLOAD_MAX_BYTES = 50 * 1024 * 1024
_DOWNLOAD_TIMEOUT_SECONDS = 60


class CatalogInstallError(InstallerError):
    """Typed catalog failure suitable for HTTP and model-tool adapters."""

    def __init__(self, message: str, *, code: str, http_status: int = 400):
        super().__init__(message)
        self.code = code
        self.http_status = http_status


def http_get(*args: Any, **kwargs: Any) -> Any:
    """Lazy HTTP transport wrapper preserving zero-HTTP startup boundaries."""
    from lib.http_transport.client import http_get as _http_get
    return _http_get(*args, **kwargs)


def _is_request_exception(exc: BaseException) -> bool:
    mod = sys.modules.get('requests')
    req_exc = getattr(mod, 'RequestException', None) if mod is not None else None
    return bool(req_exc is not None and isinstance(exc, req_exc))


def _approved_download_url(url: str) -> bool:
    return bool(_rb.call('skills_catalog_approved_url', {'url': str(url or '')}))


def _download_archive(entry: dict[str, Any], *, getter: Callable[..., Any]) -> bytes:
    catalog_id, response = str(entry['id']), None
    try:
        response = getter(str(entry['download_url']), timeout=_DOWNLOAD_TIMEOUT_SECONDS, stream=True)
        response.raise_for_status()
        headers = getattr(response, 'headers', None)
        declared = headers.get('Content-Length') if headers else None
        _rb.call('skills_catalog_validate_download_headers', {
            'final_url': str(getattr(response, 'url', '') or entry['download_url']),
            'content_length': str(declared) if declared else None, 'max_bytes': _DOWNLOAD_MAX_BYTES,
        })
        buf, total = io.BytesIO(), 0
        for chunk in response.iter_content(chunk_size=64 * 1024):
            if not chunk:
                continue
            total += len(chunk)
            if total > _DOWNLOAD_MAX_BYTES:
                raise CatalogInstallError(
                    f'Catalog archive exceeds {_DOWNLOAD_MAX_BYTES // (1024 * 1024)} MiB',
                    code='archive_too_large', http_status=413)
            buf.write(chunk)
        if total == 0:
            raise CatalogInstallError('Catalog download returned an empty archive',
                                      code='empty_download', http_status=502)
        return buf.getvalue()
    except CatalogInstallError:
        raise
    except Exception as exc:
        if not (_is_request_exception(exc) or isinstance(exc, (OSError, ValueError))):
            raise
        logger.warning('[Skills] catalog download failed for %s: %s', catalog_id, exc)
        raise CatalogInstallError('Catalog download failed; try again later.',
                                  code='download_failed', http_status=502) from exc
    finally:
        close = getattr(response, 'close', None)
        if callable(close):
            close()


def install_catalog_skill(catalog_id: str, *, owner_user_id: int,
                          source_revision: str | None = None, project_path: str | None = None,
                          scope: str = 'global', overwrite: bool = False,
                          http_get_fn: Callable[..., Any] | None = None) -> dict[str, Any]:
    """Download and install one exact sealed offline or ClawHub entry."""
    owner = require_user_id(owner_user_id, context='skill catalog install')
    _rb.call('skills_catalog_validate_scope', {'scope': scope, 'project_path': project_path})
    from lib.skills.online_catalog import (
        OnlineCatalogError, install_clawhub_skill, parse_clawhub_catalog_id,
    )
    try:
        clawhub_identity = parse_clawhub_catalog_id(catalog_id)
        if clawhub_identity is not None:
            return install_clawhub_skill(
                catalog_id, str(source_revision or ''), owner_user_id=owner,
                project_path=project_path, scope=scope, overwrite=bool(overwrite),
                http_get_fn=http_get_fn)
    except OnlineCatalogError as exc:
        raise CatalogInstallError(str(exc), code=exc.code, http_status=exc.http_status) from exc

    exact_id = str(catalog_id or '').strip()
    validated = _rb.call('skills_catalog_validate_sealed_entry', {
        'catalog_id': exact_id, 'entry': get_catalog_entry(exact_id),
        'source_revision': source_revision,
    }, sanitize=True)
    archive = _download_archive(validated['entry'], getter=http_get_fn or http_get)
    try:
        return install_skill_package(
            archive, scope=scope, project_path=project_path, owner_user_id=owner,
            overwrite=bool(overwrite), **validated['install_kwargs'])
    except CatalogInstallError:
        raise
    except InstallerError as exc:
        raise CatalogInstallError(str(exc), code='package_rejected', http_status=400) from exc


__all__ = ['CatalogInstallError', 'install_catalog_skill']
