# HOT_PATH
"""Search/fetch primitives: single-query search and single-URL fetch."""

from __future__ import annotations

import hashlib
import hmac
import mimetypes
import os
import re
import uuid
from urllib.parse import urlparse

from lib.browser.log_safety import text_for_log, url_for_log
from lib.log import get_logger
from lib.search.browser_scope import WITHHELD_BROWSER_NEXT_ACTION, withheld_browser_notice
from lib.search.search_runtime import ensure_search_runtime, submit_search_worker
from lib.tasks_pkg.segments import _rust_bridge

ensure_search_runtime()

from tofu_search import (
    fetch_page_content,
    fetch_url_bytes,
    get_config,
    looks_like_text_asset,
    perform_web_search,
)
from tofu_search.search.vertical import (
    detect_vertical_intent, list_domains, search_vertical, search_vertical_domain,
)

logger = get_logger(__name__)


def _is_textual_content_type(ct: str) -> bool:
    return bool(_rust_bridge.call('handlers.is_textual_content_type',
                                  {'ct': str(ct or '')}, sanitize=True))


def _looks_soft_blocked(text: str) -> bool:
    return bool(_rust_bridge.call('handlers.looks_soft_blocked',
                                  {'text': str(text or '')}, sanitize=True))


def resolve_vertical(query: str, vertical: str = 'auto'):
    v = (vertical or 'auto').strip().lower()
    if v == 'off':
        return None
    if v == 'auto':
        intent = detect_vertical_intent(query)
        if not intent:
            return None
        t, identifier, params = intent
        logger.info('[Search] Vertical auto-intent: type=%s ident=%s for query=%r',
                    t, identifier, query[:60])
        return lambda: search_vertical(t, identifier, params)
    if v in list_domains():
        logger.info('[Search] Vertical explicit domain=%s for query=%r', v, query[:60])
        return lambda: search_vertical_domain(v, query)
    logger.warning('[Search] Unknown vertical=%r — falling back to auto', vertical)
    intent = detect_vertical_intent(query)
    if not intent:
        return None
    t, identifier, params = intent
    return lambda: search_vertical(t, identifier, params)


def _web_search_one(query: str, user_question: str, freshness: str = '',
                    vertical: str = 'auto', ui_language: str = '',
                    depth: str = 'standard'):
    search_config = {}
    if ui_language:
        config = get_config()
        if 'search_language' in getattr(type(config), '__dataclass_fields__', {}):
            search_config['config'] = config.copy(search_language=str(ui_language))
    depth_mode = str(depth or 'standard').strip().lower()
    if depth_mode == 'scan':
        search_config['fetch_pages'] = False
    elif depth_mode == 'deep':
        search_config['deepen'] = True
    from concurrent.futures import ThreadPoolExecutor
    from contextlib import ExitStack

    vertical_result = None
    plan = resolve_vertical(query, vertical)
    with ExitStack() as stack:
        vertical_future = None
        if plan is not None:
            pool = stack.enter_context(ThreadPoolExecutor(max_workers=1))
            vertical_future = submit_search_worker(pool, plan)

        try:
            results = perform_web_search(
                query, user_question=user_question, freshness=freshness,
                **search_config)
        except Exception as e:
            logger.error('[Executor] web_search failed for query=%r: %s', query, e, exc_info=True)
            results = []
            search_diag = {
                'reason': 'exception',
                'reason_detail': 'Search failed due to an internal error: %s' % str(e)[:200],
                'engine_errors': {}, 'engine_empty': [], 'engine_ok': [],
            }
            engine_breakdown = None
        else:
            search_diag = getattr(results, '_search_diag', None)
            engine_breakdown = getattr(results, '_engine_breakdown', None)

        if vertical_future is not None:
            try:
                vertical_result = vertical_future.result()
            except Exception as error:
                logger.warning('[Search] Vertical query failed: %s', error)

        withheld = '' if results else withheld_browser_notice()
        if withheld:
            search_diag = dict(search_diag or {})
            search_diag['reason_detail'] = ' '.join(
                part for part in (search_diag.get('reason_detail'), withheld) if part)
        return results, search_diag, engine_breakdown, vertical_result


def _ext_for_asset(target_url: str, content_type: str) -> str:
    base_ct = (content_type or '').split(';')[0].strip().lower()
    guessed = (mimetypes.guess_extension(base_ct) or '') if base_ct else ''
    return str(_rust_bridge.call(
        'handlers.ext_for_asset',
        {'target_url': str(target_url or ''), 'content_type': str(content_type or ''),
         'guessed_ext': guessed},
        sanitize=True,
    ))


def _safe_filename(target_url: str, ext: str) -> str:
    return str(_rust_bridge.call(
        'handlers.safe_filename',
        {'target_url': str(target_url or ''), 'ext': str(ext or '')},
        sanitize=True,
    ))


def _stage_binary_asset(target_url: str, *, browser_claim_url: str = ''):
    try:
        from lib.search.search_bridge import claim_bound_browser_file
        browser_receipt = claim_bound_browser_file(browser_claim_url or target_url)
    except Exception as exc:
        logger.info('[Fetch] completed browser file claim failed for %s: %s',
                    url_for_log(target_url), text_for_log(exc))
        browser_receipt = None
    if browser_claim_url and not browser_receipt:
        logger.warning('[Fetch] exact browser file handoff was unavailable; '
                       'failing closed — %s', url_for_log(target_url))
        return None
    got = None if browser_receipt else fetch_url_bytes(target_url)
    if got:
        raw, ct = got
    elif not browser_receipt:
        try:
            from lib.search.search_bridge import fetch_bound_browser_file
            config = get_config()
            browser_receipt = fetch_bound_browser_file(
                target_url, max_bytes=config.fetch_max_bytes, timeout=config.fetch_timeout)
        except Exception as exc:
            logger.info('[Fetch] browser file-transfer seam failed for %s: %s',
                        url_for_log(target_url), text_for_log(exc))
            browser_receipt = None
        if not browser_receipt:
            return None
        raw = None
        ct = str(browser_receipt.get('contentType') or '')
    else:
        raw = None
        ct = str(browser_receipt.get('contentType') or '')

    browser_attachment = bool(
        browser_receipt and (browser_receipt.get('isAttachment')
                             or browser_receipt.get('hasFilename')))
    if _is_textual_content_type(ct) and not browser_attachment:
        logger.info('[Fetch] refusing to stage textual body as asset (ct=%s, %d bytes) — %s',
                    ct,
                    len(raw) if raw is not None else int(browser_receipt.get('sizeBytes') or 0),
                    url_for_log(target_url))
        if browser_receipt:
            _delete_browser_staging_receipt(browser_receipt)
        return None

    if browser_receipt:
        dest = _validated_browser_staging_path(browser_receipt)
        if not dest:
            return None
        size_bytes = int(browser_receipt.get('sizeBytes') or 0)
        transport = 'browser_authenticated'
        sha256 = str(browser_receipt.get('sha256') or '')
    else:
        from lib.config_dir import fetched_path
        dest = fetched_path(_safe_filename(target_url, _ext_for_asset(target_url, ct)))
        temporary = f'{dest}.{uuid.uuid4().hex}.part'
        try:
            with open(temporary, 'xb') as stream:
                os.chmod(temporary, 0o600)
                stream.write(raw)
                stream.flush()
                os.fsync(stream.fileno())
            os.replace(temporary, dest)
        except Exception as e:
            try:
                os.unlink(temporary)
            except OSError:
                pass
            logger.error('[Fetch] failed to stage asset to %s: %s', dest, e, exc_info=True)
            return None
        size_bytes = len(raw)
        transport = 'server_direct'
        sha256 = hashlib.sha256(raw).hexdigest()

    logger.info('[Fetch] staged binary asset %d bytes (ct=%s) → %s', size_bytes, ct or '?', dest)
    return _rust_bridge.call(
        'handlers.build_staged_asset_payload',
        {'dest': dest, 'ct': ct, 'size_bytes': size_bytes,
         'transport': transport, 'sha256': sha256},
        sanitize=True,
    )


def _validated_browser_staging_path(receipt: dict) -> str | None:
    from lib.browser.file_transfer import STAGING_FILENAME_PREFIX
    from lib.config_dir import fetched_path

    root = os.path.realpath(os.path.dirname(fetched_path('path-probe')))
    candidate = os.path.realpath(str(receipt.get('path') or ''))
    try:
        in_root = os.path.commonpath((root, candidate)) == root
    except ValueError:
        in_root = False
    if (not candidate or not in_root
            or not os.path.basename(candidate).startswith(STAGING_FILENAME_PREFIX)
            or not os.path.isfile(candidate)):
        logger.error('[Fetch] invalid browser staging receipt (transfer=%s)',
                     str(receipt.get('transferId') or '')[:12])
        return None
    try:
        actual_size = os.path.getsize(candidate)
        declared_size = int(receipt.get('sizeBytes'))
    except (OSError, TypeError, ValueError):
        actual_size, declared_size = -1, -2
    if actual_size != declared_size:
        logger.error('[Fetch] browser staging receipt size mismatch (transfer=%s declared=%s actual=%s)',
                     str(receipt.get('transferId') or '')[:12], declared_size, actual_size)
        _delete_browser_staging_receipt(receipt)
        return None
    expected_sha256 = str(receipt.get('sha256') or '').strip().lower()
    try:
        digest = hashlib.sha256()
        with open(candidate, 'rb') as stream:
            for chunk in iter(lambda: stream.read(1024 * 1024), b''):
                digest.update(chunk)
        actual_sha256 = digest.hexdigest()
    except OSError:
        actual_sha256 = ''
    if (not re.fullmatch(r'[0-9a-f]{64}', expected_sha256)
            or not hmac.compare_digest(expected_sha256, actual_sha256)):
        logger.error('[Fetch] browser staging receipt digest mismatch (transfer=%s)',
                     str(receipt.get('transferId') or '')[:12])
        _delete_browser_staging_receipt(receipt)
        return None
    return candidate


def _delete_browser_staging_receipt(receipt: dict) -> None:
    from lib.browser.file_transfer import STAGING_FILENAME_PREFIX
    from lib.config_dir import fetched_path

    root = os.path.realpath(os.path.dirname(fetched_path('path-probe')))
    candidate = os.path.realpath(str(receipt.get('path') or ''))
    try:
        if (candidate and os.path.commonpath((root, candidate)) == root
                and os.path.basename(candidate).startswith(STAGING_FILENAME_PREFIX)):
            os.unlink(candidate)
    except (FileNotFoundError, OSError, ValueError):
        pass


def _download_failure(code: str, message: str, *, retryable: bool, next_action: str) -> dict:
    from lib.tools.result_envelope import tool_error_next_action
    return {
        'location': None, 'saved_path': None, 'is_asset': False,
        'error_code': str(code or 'server_download_failed')[:96],
        'error_msg': str(message or 'The URL could not be downloaded.')[:500],
        'retryable': bool(retryable),
        'next_action': tool_error_next_action(next_action),
    }


def _looks_like_html_download(content_type: str, head: bytes = b'') -> bool:
    head_text = bytes(head or b'')[:1024].decode('latin-1', errors='ignore')
    return bool(_rust_bridge.call(
        'handlers.looks_like_html_download',
        {'content_type': str(content_type or ''), 'head_text': head_text},
        sanitize=True,
    ))


def _stage_direct_server_download(target_url: str, raw: bytes, content_type: str,
                                  *, owner_user_id) -> dict:
    from lib.browser.file_transfer import MAX_TRANSFER_BYTES
    if len(raw) > MAX_TRANSFER_BYTES:
        return _download_failure(
            'server_download_too_large',
            'The remote response exceeds the 500 MiB file download limit.',
            retryable=False,
            next_action='Stop: this file exceeds the supported 500 MiB download ceiling.',
        )
    try:
        from lib.browser.file_transfer import file_transfer_store
        receipt = file_transfer_store.stage_server_response(
            owner_user_id=owner_user_id, source_url=target_url, body=raw,
            content_type=content_type,
            suggested_filename=_safe_filename(target_url, _ext_for_asset(target_url, content_type)),
        )
    except Exception as exc:
        logger.error('[Download] direct staging failed for %s: %s',
                     url_for_log(target_url), text_for_log(exc))
        code = str(getattr(exc, 'code', '') or 'server_download_staging_failed')
        retryable = code in {
            'server_download_disk_headroom', 'server_download_staging_capacity',
            'server_download_storage_error',
        }
        return _download_failure(
            code,
            text_for_log(exc, max_chars=300) or (
                'The response was fetched but could not be committed to server staging.'),
            retryable=retryable,
            next_action=('Retry once; if it repeats, report a server staging capacity/storage failure.'
                         if retryable else 'Report the server staging rejection.'),
        )
    return {
        'location': 'server_staging', 'saved_path': receipt['path'], 'is_asset': True,
        'transport': 'server_direct',
        'content_type': str(receipt.get('contentType') or content_type or ''),
        'size_bytes': int(receipt.get('sizeBytes') or 0),
        'sha256': str(receipt.get('sha256') or ''),
        'error_code': None, 'error_msg': None,
    }


def _accept_browser_server_download(target_url: str, receipt: dict) -> dict:
    destination = _validated_browser_staging_path(receipt)
    if not destination:
        return _download_failure(
            'browser_file_transfer_invalid_receipt',
            'The browser transfer completed without a valid server staging receipt.',
            retryable=True,
            next_action='Retry the exact download once; report a transfer integrity failure if it repeats.',
        )
    content_type = str(receipt.get('contentType') or '')
    attachment = bool(receipt.get('isAttachment') or receipt.get('hasFilename'))
    try:
        with open(destination, 'rb') as stream:
            head = stream.read(1024)
    except OSError:
        head = b''
    if not attachment and _looks_like_html_download(content_type, head):
        _delete_browser_staging_receipt(receipt)
        return _download_failure(
            'download_response_not_file',
            'The selected browser received an HTML/login page instead of the requested file.',
            retryable=True,
            next_action=(
                'Open and finish login for this site in the selected browser, '
                'then retry browser_download_url_to_server with the same URL.'),
        )
    size_bytes = int(receipt.get('sizeBytes') or 0)
    logger.info('[Download] browser-authenticated file staged (%d bytes, ct=%s) for %s',
                size_bytes, content_type or '?', url_for_log(target_url))
    return {
        'location': 'server_staging', 'saved_path': destination, 'is_asset': True,
        'transport': 'browser_authenticated', 'content_type': content_type,
        'size_bytes': size_bytes, 'sha256': str(receipt.get('sha256') or ''),
        'transfer_id': str(receipt.get('transferId') or ''),
        'error_code': None, 'error_msg': None,
    }


def download_url_to_server(target_url: str, *, owner_user_id) -> dict:
    if urlparse(target_url).scheme.lower() not in {'http', 'https'}:
        return _download_failure(
            'server_download_invalid_url',
            'browser_download_url_to_server requires an http:// or https:// URL.',
            retryable=False,
            next_action='Use read_files for a local path; otherwise provide the exact remote URL.',
        )
    direct_error = None
    try:
        direct = fetch_url_bytes(target_url)
    except Exception as exc:
        direct = None
        direct_error = text_for_log(exc)
        logger.debug('[Download] direct server transport failed for %s: %s',
                     url_for_log(target_url), direct_error)
    if direct:
        raw, content_type = direct
        if not _looks_like_html_download(content_type, raw[:1024]):
            return _stage_direct_server_download(
                target_url, raw, str(content_type or ''), owner_user_id=owner_user_id)
        logger.info('[Download] direct response looked like HTML/login; trying bound browser for %s',
                    url_for_log(target_url))

    try:
        from lib.browser.file_transfer import MAX_TRANSFER_BYTES, MAX_TRANSFER_COMMAND_TIMEOUT_SECONDS
        from lib.search.search_bridge import require_bound_browser_file
        receipt = require_bound_browser_file(
            target_url, max_bytes=MAX_TRANSFER_BYTES, timeout=MAX_TRANSFER_COMMAND_TIMEOUT_SECONDS)
    except Exception as exc:
        exc_kind, exc_code = 'other', ''
        try:
            from lib.browser.file_transfer import BrowserFileTransferError
            if isinstance(exc, BrowserFileTransferError):
                exc_kind, exc_code = 'browser_file_transfer', str(exc.code or '')
        except ImportError:
            pass
        if exc_kind == 'other':
            try:
                from lib.browser.protocol import BrowserProtocolRejected, BrowserUpgradeRequired
                if isinstance(exc, (BrowserProtocolRejected, BrowserUpgradeRequired)):
                    exc_kind = 'browser_protocol'
            except ImportError:
                pass
        if exc_kind == 'other':
            try:
                from lib.browser.access import BrowserAccessDenied
                if isinstance(exc, BrowserAccessDenied):
                    exc_kind = 'browser_access_denied'
            except ImportError:
                pass
        classified = _rust_bridge.call(
            'handlers.classify_download_exception',
            {'exc_kind': exc_kind, 'exc_code': exc_code,
             'detail': text_for_log(exc, max_chars=300),
             'direct_error': direct_error or '',
             'withheld_action': WITHHELD_BROWSER_NEXT_ACTION},
            sanitize=True,
        )
        return _download_failure(
            classified['code'], classified['message'],
            retryable=bool(classified['retryable']),
            next_action=classified['next_action'],
        )
    return _accept_browser_server_download(target_url, receipt)


def _fetch_url_one(target_url: str, user_question: str, fetch_reason: str = ''):
    scheme = urlparse(target_url).scheme.lower()
    if scheme and scheme not in ('http', 'https', ''):
        logger.warning('[Fetch] Rejected non-HTTP scheme=%r: %s', scheme, url_for_log(target_url))
        return {
            'url': target_url, 'page_content': None, 'is_pdf': False,
            'raw_chars': 0, 'filtered_chars': 0,
            'error_msg': f'Rejected: {scheme}:// scheme (use read_files for local paths)',
            'saved_path': None, 'is_asset': False, 'reason': 'rejected',
        }

    _fetch_diag = {}
    browser_claim_url = ''
    from lib.search.search_bridge import BrowserFileHandoffReady, browser_file_handoff_boundary
    try:
        with browser_file_handoff_boundary():
            page_content = fetch_page_content(target_url, max_chars=0, diag=_fetch_diag)
    except BrowserFileHandoffReady as handoff:
        page_content = None
        browser_claim_url = handoff.source_url
        _fetch_diag = {'reason': 'browser_file_handoff',
                       'detail': 'Authenticated browser file response is ready.'}
    except Exception as e:
        logger.error('[Executor] fetch_url failed for url=%s: %s',
                     url_for_log(target_url), text_for_log(e))
        page_content = None
        _fetch_diag = {'reason': type(e).__name__,
                       'detail': '%s: %s' % (type(e).__name__, text_for_log(e))}

    page_image_contents = tuple(getattr(page_content, 'image_contents', ()) or ())
    fetched_source = page_content
    is_pdf = (target_url.lower().rstrip('/').endswith('.pdf')
              or (page_content and page_content.startswith('[Page ')))
    raw_chars = len(page_content) if page_content else 0

    if page_content and _looks_soft_blocked(page_content):
        sb = _rust_bridge.call(
            'handlers.build_fetch_soft_block_result',
            {'target_url': target_url, 'is_pdf': bool(is_pdf), 'raw_chars': raw_chars},
            sanitize=True,
        )
        logger.warning('[Fetch] soft block (HTTP 200 unavailability shell) host=%s — %s',
                       sb['host'], url_for_log(target_url))
        return sb['result']

    is_text_asset = looks_like_text_asset(target_url)
    irrelevant = False
    if page_content and not is_pdf and not is_text_asset:
        from tofu_search.fetch.content_filter import IRRELEVANT_SENTINEL
        filtered = filter_web_content(
            page_content, url=target_url, query=fetch_reason, user_question=user_question)
        if filtered == IRRELEVANT_SENTINEL:
            logger.info('[Executor] fetch_url IRRELEVANT: %s', url_for_log(target_url))
            page_content, page_image_contents, irrelevant = None, (), True
        else:
            page_content = filtered

    saved_path = asset_location = asset_transport = asset_sha256 = error_msg = http_failure = None
    is_asset = False
    browser_status_unknown = bool(_fetch_diag.get('browser_status_unknown'))
    reason = 'extracted_ok' if page_content else 'fetch_failed'

    if irrelevant:
        reason = 'irrelevant'
        error_msg = (
            'Fetched successfully, but the content filter judged this page '
            'irrelevant to the query. The page was readable — re-fetching it '
            'will not change the verdict; refine the query or try another source.'
        )
    elif (not page_content and type(_fetch_diag.get('http_status')) is int
          and 400 <= _fetch_diag['http_status'] <= 599):
        from lib.tasks_pkg.executor._effects import http_retry_after_action
        page_image_contents = ()
        status = _fetch_diag['http_status']
        detail = _fetch_diag.get('detail') or f'Server returned HTTP {status}.'
        if _fetch_diag.get('browser_body'):
            detail = f"{detail} Browser response body: {text_for_log(_fetch_diag['browser_body'])}"
        retry_after = _fetch_diag.get('retry_after')
        if retry_after is not None:
            detail = f"{detail} Retry-After: {text_for_log(retry_after, max_chars=64)}"
        http_failure = {'status': status, 'retry_after': retry_after, 'detail': detail}
        reason = f'fetch_failed:http_{status}'
        error_msg = detail + (f' {http_retry_after_action(retry_after)}' if retry_after is not None else '')
    elif not page_content and _fetch_diag.get('reason') == 'skip_domain':
        reason = 'rejected'
        error_msg = _fetch_diag.get('detail')
    elif not page_content:
        page_image_contents = ()
        asset = _stage_binary_asset(target_url, browser_claim_url=browser_claim_url)
        if asset:
            page_content = asset.get('page_content')
            raw_chars = asset.get('raw_chars', raw_chars)
            saved_path = asset.get('saved_path')
            is_asset = bool(asset.get('is_asset'))
            asset_location = asset.get('location')
            asset_transport = asset.get('transport')
            asset_sha256 = asset.get('sha256')
            reason = 'asset'
        else:
            if (_fetch_diag or {}).get('reason'):
                reason = 'fetch_failed:%s' % _fetch_diag['reason']
            if (_fetch_diag or {}).get('detail'):
                error_msg = _fetch_diag['detail']

    withheld = '' if page_content or irrelevant else withheld_browser_notice()
    if withheld:
        error_msg = f'{error_msg} {withheld}' if error_msg else withheld
        if http_failure is not None:
            http_failure['detail'] = f"{http_failure['detail']} {withheld}"

    return {
        'url': target_url, 'page_content': page_content, 'is_pdf': is_pdf,
        'raw_chars': raw_chars, 'filtered_chars': len(page_content) if page_content else 0,
        'error_msg': error_msg, 'saved_path': saved_path, 'is_asset': is_asset,
        'reason': reason, 'http_failure': http_failure,
        'location': asset_location, 'transport': asset_transport, 'sha256': asset_sha256,
        'image_contents': page_image_contents,
        'source_truncated': bool(_fetch_diag.get('truncated')),
        'browser_status_unknown': browser_status_unknown,
        'fetched_source': (fetched_source if fetched_source and fetched_source != page_content
                           else (page_content if browser_status_unknown else None)),
    }


from tofu_search.fetch.content_filter import filter_web_content  # noqa: E402
