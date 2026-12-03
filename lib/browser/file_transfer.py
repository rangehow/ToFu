"""Authenticated browser-to-server file transfer (Rust-backed state machine)."""

from __future__ import annotations

from functools import lru_cache
import hashlib
import mimetypes
import os
import shutil
import threading
import time
from types import SimpleNamespace
import uuid

from lib.browser import _rust_bridge
from lib.config_dir import fetched_path
from lib.log import audit_log, get_logger

logger = get_logger(__name__)

TRANSFER_TTL_SECONDS, MAX_TRANSFER_COMMAND_TIMEOUT_SECONDS = 180, 120
MAX_TRANSFER_BYTES, MAX_CHUNK_BYTES, MIN_TRANSFER_CHUNK_BYTES = 500 * 1024 * 1024, 256 * 1024, 16 * 1024
MAX_STAGING_ARTIFACTS, STAGING_HANDOFF_GRACE_SECONDS = 2048, 10 * 60
STAGING_FILENAME_PREFIX, SERVER_DOWNLOAD_FILENAME_PREFIX = 'browser-transfer-', 'server-download-'
_STAGING_PART_PREFIX, _SERVER_DOWNLOAD_PART_PREFIX = f'.{STAGING_FILENAME_PREFIX}', f'.{SERVER_DOWNLOAD_FILENAME_PREFIX}'
_BROWSER_STAGING_TTL_HOURS, _MAX_TRANSFER_URL_CHARS = 7 * 24, 8192


class BrowserFileTransferError(RuntimeError):
    """Typed failure raised by the transfer owner and projected by routes."""

    def __init__(self, code: str, message: str, *, status: int = 400):
        self.code, self.status = str(code), int(status)
        super().__init__(message)


_str = lambda value: '' if value is None else str(value)
_positive_owner = lambda value: str(_rust_bridge.call('ft_positive_owner', {'raw': _str(value)}))
_token_matches = lambda expected, candidate: bool(_rust_bridge.call('ft_token_matches', {'expected': _str(expected), 'candidate': _str(candidate)}))
_http_url = lambda value, *, field_name: str(_rust_bridge.call('ft_validate_http_url', {'value': _str(value), 'field_name': field_name}))
_bounded_text = lambda value, limit: str(_rust_bridge.call('ft_bounded_text', {'value': _str(value), 'limit': int(limit)}))
_content_disposition_filename = lambda value: str(_rust_bridge.call('ft_content_disposition_filename', {'value': _str(value)}))


def _guess_ext(content_type: str) -> str | None:
    ct = str(content_type or '').split(';', 1)[0].strip().lower()
    guessed = (mimetypes.guess_extension(ct) or '') if ct else ''
    return None if not guessed else ('.jpg' if guessed == '.jpe' else guessed)


def _safe_server_download_filename(source_url: str, suggested_filename: str, content_type: str) -> str:
    return str(_rust_bridge.call('ft_safe_filename_core', {
        'prefix': SERVER_DOWNLOAD_FILENAME_PREFIX, 'id': uuid.uuid4().hex,
        'hint_primary': str(suggested_filename or ''), 'fallback_url': str(source_url or ''),
        'content_type': str(content_type or ''), 'default_stem': 'server-file',
        'guessed_ext_override': _guess_ext(content_type),
    }))


def _browser_staging_budget_bytes() -> int:
    from runtime_guards import resolve_resource_budget
    return resolve_resource_budget('TOFU_BROWSER_STAGING_MAX_MIB', minimum=16, maximum=4096) * 1024 * 1024


def _browser_staging_ttl_seconds() -> int:
    try:
        hours = int(os.environ.get('TOFU_BROWSER_STAGING_TTL_HOURS', _BROWSER_STAGING_TTL_HOURS))
    except (TypeError, ValueError, OverflowError):
        hours = _BROWSER_STAGING_TTL_HOURS
    return max(1, min(30 * 24, hours)) * 3600


@lru_cache(maxsize=1)
def _storage_min_free_bytes() -> int:
    from runtime_guards import resolve_resource_budget
    return resolve_resource_budget('TOFU_STORAGE_MIN_FREE_BYTES', minimum=64 * 1024 * 1024, maximum=1024 * 1024 * 1024 * 1024)


def _live_staging_headroom(growth_bytes: int) -> bool:
    try:
        free_bytes = int(shutil.disk_usage(os.path.dirname(fetched_path('path-probe'))).free)
    except (OSError, ValueError) as exc:
        logger.warning('[BrowserFileTransfer] disk headroom probe failed: %s', exc)
        return False
    return int(growth_bytes) <= max(0, free_bytes - _storage_min_free_bytes())


class BrowserFileTransferStore:
    """Lifecycle-owned transfer registry (Rust state machine) plus atomic blob writer."""

    def __init__(self, *, ttl_seconds: int = TRANSFER_TTL_SECONDS, max_active: int | None = None,
                 max_per_owner: int | None = None, clock=time.time):
        self.ttl_seconds, self._clock, self._lock = max(1, int(ttl_seconds)), clock, threading.RLock()
        self._handle: int = int(_rust_bridge.call('ft_store_create', {'ttl_seconds': self.ttl_seconds})['handle'])
        self._digests: dict[str, hashlib._Hash] = {}
        self._transfers: dict[str, SimpleNamespace] = {}

    def __del__(self) -> None:
        h, bridge = getattr(self, '_handle', 0), _rust_bridge
        if h and bridge is not None:
            bridge.queue_drop('ft_store_drop', {'handle': h})

    @staticmethod
    def _delete_path(path: str) -> bool:
        if not path:
            return True
        try:
            os.unlink(path)
            return True
        except FileNotFoundError:
            return True
        except OSError as exc:
            logger.warning('[BrowserFileTransfer] staging cleanup failed (errno=%s)', getattr(exc, 'errno', None))
            return False

    def _delete_paths(self, paths) -> None:
        for path in paths or ():
            self._delete_path(str(path))

    def _drop_local(self, tid: str) -> None:
        self._digests.pop(tid, None)
        self._transfers.pop(tid, None)

    def _call(self, op: str, sanitize: bool = False, **kw):
        return _rust_bridge.call(op, {'handle': self._handle, **kw}, sanitize=sanitize)

    def _unwrap(self, op: str, sanitize: bool = False, **kw) -> dict:
        res = self._call(op, sanitize=sanitize, **kw)
        if res.get('ok'):
            return res['data']
        self._delete_paths(res.get('unlink_paths'))
        _rust_bridge.raise_rpc_error(res['error'], op)
        raise RuntimeError(f'unreachable {op}')

    @staticmethod
    def _require_read_policy(owner_user_id: str, client_id: str, profile: str, *urls: str) -> None:
        from lib.browser.access import require_access
        for url in urls:
            try:
                require_access(owner_user_id, url, access='read', client_id=client_id, profile=profile)
            except Exception as exc:
                raise BrowserFileTransferError('browser_file_transfer_redirect_denied',
                                               'Browser file transfer redirect is not allowed by read policy', status=403) from exc

    def _reclaim_staging(self, additional_bytes: int, additional_files: int) -> None:
        root = os.path.dirname(fetched_path('path-probe'))
        protected = [os.path.realpath(p) for p in self._call('ft_store_protected_paths') if p]
        entries, size_by_path = [], {}
        try:
            with os.scandir(root) as scanned:
                for entry in scanned:
                    if not entry.is_file(follow_symlinks=False):
                        continue
                    try:
                        st = entry.stat(follow_symlinks=False)
                    except OSError:
                        continue
                    real = os.path.realpath(entry.path)
                    size_by_path[real] = int(st.st_size)
                    entries.append({'name': entry.name, 'path': real, 'mtime': float(st.st_mtime), 'size': int(st.st_size)})
        except OSError as exc:
            logger.warning('[BrowserFileTransfer] staging scan failed: %s', exc)
            return
        plan = _rust_bridge.call('ft_plan_reclaim_staging', {
            'entries': entries, 'protected': protected, 'now': float(self._clock()),
            'partial_ttl': float(self.ttl_seconds), 'committed_ttl': float(_browser_staging_ttl_seconds()),
            'budget_bytes': int(_browser_staging_budget_bytes()),
            'additional_bytes': int(additional_bytes), 'additional_files': int(additional_files),
        })
        total, file_count, budget = int(plan['surviving_bytes']), int(plan['surviving_files']), int(plan['budget_bytes'])
        for path in plan.get('expired_deletes') or ():
            if not self._delete_path(path):
                total += size_by_path.get(path, 0)
                file_count += 1
        for cand in plan.get('lru_candidates') or ():
            if total + additional_bytes <= budget and file_count + additional_files <= MAX_STAGING_ARTIFACTS:
                break
            if self._delete_path(cand['path']):
                total -= int(cand['size'])
                file_count -= 1

    def sweep_expired(self) -> int:
        with self._lock:
            res = self._call('ft_store_sweep_expired', now=float(self._clock()))
            self._delete_paths(res.get('unlink_paths'))
            count = int(res['count'])
            if count and self._transfers:
                alive = set(self._call('ft_store_protected_paths'))
                for tid, ref in list(self._transfers.items()):
                    if ref.part_path not in alive:
                        self._drop_local(tid)
            return count

    def stage_server_response(self, *, owner_user_id, source_url: str, body: bytes,
                              content_type: str = '', suggested_filename: str = '') -> dict:
        if not isinstance(body, (bytes, bytearray, memoryview)):
            raise BrowserFileTransferError('server_download_invalid_body', 'Server download body must be bytes')
        payload = bytes(body)
        size_bytes = len(payload)
        meta = _rust_bridge.call('ft_prepare_server_stage', {
            'owner_user_id': _str(owner_user_id), 'source_url': _str(source_url), 'size_bytes': size_bytes,
            'content_type': str(content_type or ''), 'suggested_filename': str(suggested_filename or ''),
            'guessed_ext_override': _guess_ext(content_type),
        })
        self.sweep_expired()
        with self._lock:
            if not _live_staging_headroom(size_bytes):
                raise BrowserFileTransferError('server_download_disk_headroom', 'Server staging cannot preserve its live free-space reserve', status=503)
            self._reclaim_staging(size_bytes, 1)
            filename = str(meta['filename'])
            final_path, partial_path = fetched_path(filename), fetched_path(str(meta['partial_name']))
            try:
                with open(partial_path, 'xb') as stream:
                    os.chmod(partial_path, 0o600)
                    stream.write(payload)
                    stream.flush()
                    os.fsync(stream.fileno())
                os.replace(partial_path, final_path)
            except OSError as exc:
                self._delete_path(partial_path)
                raise BrowserFileTransferError('server_download_storage_error', 'Could not commit server download staging file', status=500) from exc
        digest = hashlib.sha256(payload).hexdigest()
        audit_log('server_download_staged', owner_user_id=meta['owner'], source_domain=meta['source_domain'], size_bytes=size_bytes, sha256=digest)
        return _rust_bridge.call('ft_build_server_stage_receipt', {
            'final_path': final_path, 'filename': filename, 'content_type': meta['content_type'], 'size_bytes': size_bytes, 'digest': digest,
        })

    def create(self, *, owner_user_id, client_id: str, profile: str, source_url: str, max_bytes: int) -> dict:
        self.sweep_expired()
        with self._lock:
            self._reclaim_staging(0, 1)
            res = self._call(
                'ft_store_new_transfer', sanitize=True, owner_user_id=_str(owner_user_id),
                client_id=str(client_id or ''), profile=str(profile or ''), source_url=str(source_url or ''),
                max_bytes=max_bytes, now=float(self._clock()), part_path_template=fetched_path('{name}'),
            )
            tid = str(res['response']['transferId'])
            self._digests[tid] = hashlib.sha256()
            self._transfers[tid] = SimpleNamespace(part_path=fetched_path(f'{_STAGING_PART_PREFIX}{tid}.part'))
            return dict(res['response'])

    def start(self, transfer_id: str, *, owner_user_id, client_id: str, token: str, final_url: str,
              response_status, content_type: str = '', content_disposition: str = '',
              content_length=None, suggested_filename: str = '') -> dict:
        with self._lock:
            now, tid, owner, cid, tok = float(self._clock()), str(transfer_id or ''), _str(owner_user_id), str(client_id or ''), _str(token)
            info = self._unwrap('ft_store_authorize_info', transfer_id=tid, owner_user_id=owner, client_id=cid, token=tok, now=now)
            final = _http_url(final_url, field_name='final_url')
            self._require_read_policy(info['owner_user_id'], info['client_id'], info['profile'], info['source_url'], final)
            prep = self._unwrap(
                'ft_store_start_prepare', sanitize=True, transfer_id=tid, owner_user_id=owner, client_id=cid,
                token=tok, final_url=final, response_status=response_status, content_type=str(content_type or ''),
                content_disposition=str(content_disposition or ''), content_length=content_length,
                suggested_filename=str(suggested_filename or ''), now=now,
            )
            if prep.get('idempotent'):
                return dict(prep['response'])
            try:
                os.close(os.open(str(prep['part_path']), os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600))
            except FileExistsError as exc:
                raise BrowserFileTransferError('browser_file_transfer_state_conflict', 'Browser file transfer staging path already exists', status=409) from exc
            except OSError as exc:
                raise BrowserFileTransferError('browser_file_transfer_storage_error', 'Could not create browser file-transfer staging file', status=500) from exc
            self._call('ft_store_start_commit', transfer_id=tid, metadata=prep['metadata'])
            return dict(prep['response'])

    def append_chunk(self, transfer_id: str, sequence: int, payload: bytes, *, owner_user_id,
                     client_id: str, token: str, declared_sha256: str = '') -> dict:
        body = bytes(payload or b'')
        digest = hashlib.sha256(body).hexdigest()
        with self._lock:
            val = self._unwrap(
                'ft_store_append_validate', sanitize=True, transfer_id=str(transfer_id or ''),
                sequence=sequence, chunk_len=len(body), chunk_sha256=digest, declared_sha256=str(declared_sha256 or ''),
                owner_user_id=_str(owner_user_id), client_id=str(client_id or ''), token=_str(token), now=float(self._clock()),
            )
            if val.get('duplicate'):
                return dict(val['response'])
            if not _live_staging_headroom(len(body)):
                raise BrowserFileTransferError('browser_file_transfer_disk_headroom', 'Server staging cannot preserve its live free-space reserve', status=507)
            part_path = str(val['part_path'])
            try:
                if os.path.getsize(part_path) != int(val['expected_received_bytes']):
                    raise OSError('staging size does not match transfer state')
                with open(part_path, 'ab') as stream:
                    stream.write(body)
            except OSError as exc:
                raise BrowserFileTransferError('browser_file_transfer_storage_error', 'Could not append browser file-transfer bytes', status=500) from exc
            tid = str(transfer_id or '').strip()
            self._digests.setdefault(tid, hashlib.sha256()).update(body)
            return dict(self._call('ft_store_append_commit', transfer_id=tid, seq=int(val['seq']), chunk_len=len(body), chunk_sha256=digest))

    def complete(self, transfer_id: str, *, owner_user_id, client_id: str, token: str, total_bytes, chunk_count) -> dict:
        with self._lock:
            prep = self._unwrap(
                'ft_store_complete_prepare', sanitize=True, transfer_id=str(transfer_id or ''),
                owner_user_id=_str(owner_user_id), client_id=str(client_id or ''), token=_str(token),
                total_bytes=total_bytes, chunk_count=chunk_count, guessed_ext=None, now=float(self._clock()),
            )
            if prep.get('already_completed'):
                return dict(prep['response'])
            self._require_read_policy(prep['owner_user_id'], prep['client_id'], prep['profile'], prep['source_url'], prep['final_url'])
            part_path, filename = str(prep['part_path']), str(prep['filename'])
            final_path = fetched_path(filename)
            try:
                if os.path.getsize(part_path) != int(prep['received_bytes']):
                    raise OSError('staging size does not match transfer state')
                os.chmod(part_path, 0o600)
                with open(part_path, 'rb') as stream:
                    os.fsync(stream.fileno())
                os.replace(part_path, final_path)
            except OSError as exc:
                raise BrowserFileTransferError('browser_file_transfer_storage_error', 'Could not commit browser file-transfer staging file', status=500) from exc
            tid = str(transfer_id or '').strip()
            committed = self._call(
                'ft_store_complete_commit', transfer_id=tid, final_path=final_path, filename=filename,
                sha256_hex=(self._digests.get(tid) or hashlib.sha256()).hexdigest(), now=float(self._clock()),
            )
            audit_log('browser_file_transfer_completed', **committed['audit'])
            return dict(committed['response'])

    def consume_completed(self, transfer_id: str, *, owner_user_id, client_id: str) -> dict:
        with self._lock:
            info = self._call('ft_store_consume_lookup', transfer_id=str(transfer_id or ''),
                              owner_user_id=_str(owner_user_id), client_id=str(client_id or ''))
            tid = info['transfer_id']
            try:
                self._require_read_policy(info['owner_user_id'], info['client_id'], info['profile'], info['source_url'], info['final_url'])
            except BrowserFileTransferError:
                fin = self._call('ft_store_consume_finish', transfer_id=tid, denied=True)
                self._drop_local(tid)
                self._delete_paths(fin.get('unlink_paths'))
                raise
            receipt = dict(info['receipt'])
            try:
                handoff_at = self._clock()
                os.utime(str(receipt.get('path') or ''), (handoff_at, handoff_at), follow_symlinks=False)
            except OSError as exc:
                logger.debug('[BrowserFileTransfer] could not refresh handoff retention timestamp (errno=%s)', getattr(exc, 'errno', None))
            self._call('ft_store_consume_finish', transfer_id=tid, denied=False)
            self._drop_local(tid)
            return receipt

    def abort(self, transfer_id: str, *, owner_user_id, client_id: str, token: str | None = None, internal: bool = False) -> bool:
        with self._lock:
            tid = str(transfer_id or '')
            res = self._call('ft_store_abort', transfer_id=tid, owner_user_id=_str(owner_user_id),
                             client_id=str(client_id or ''), token=token, internal=bool(internal))
            self._drop_local(tid)
            self._delete_paths(res.get('unlink_paths'))
            return bool(res['aborted'])

    def clear_for_tests(self) -> None:
        with self._lock:
            res = self._call('ft_store_clear_all')
            self._digests.clear()
            self._transfers.clear()
            self._delete_paths(res.get('unlink_paths'))


file_transfer_store = BrowserFileTransferStore()


def fetch_file_via_browser(url: str, *, max_bytes: int, timeout: int, client_id: str, owner_user_id) -> dict:
    """Stream one authenticated browser response into server staging."""
    from lib.browser.access import require_access
    from lib.browser.protocol import BrowserCapability, require_capabilities
    from lib.browser.queue import is_extension_connected, send_browser_command

    prep = _rust_bridge.call('ft_prepare_fetch_file', {
        'owner_user_id': _str(owner_user_id), 'client_id': str(client_id or ''), 'url': _str(url), 'timeout': int(timeout or 0),
    })
    owner, device, source = str(prep['owner']), str(prep['device']), str(prep['source'])
    if not is_extension_connected(device, owner_user_id=owner):
        raise BrowserFileTransferError('browser_file_transfer_offline', 'The selected browser extension is not connected for this user', status=503)
    info = require_capabilities(device, [BrowserCapability.FILE_EXPORT])
    require_access(owner, source, access='read', client_id=device, profile=info.get('profile', ''))
    transfer = file_transfer_store.create(owner_user_id=owner, client_id=device, profile=info.get('profile', ''), source_url=source, max_bytes=max_bytes)
    transfer_id, consumed = transfer['transferId'], False
    try:
        params = _rust_bridge.call('ft_build_fetch_file_params', {'source': source, 'transfer': transfer, 'timeout_ms': int(prep['timeout_ms'])}, sanitize=True)
        result, error = send_browser_command('fetch_file_to_server', params, timeout=int(prep['command_timeout']), client_id=device, owner_user_id=owner)
        _rust_bridge.call('ft_classify_fetch_file_result', {'transfer_id': transfer_id, 'max_bytes': int(transfer['maxBytes']), 'result': result, 'error': error}, sanitize=True)
        receipt = file_transfer_store.consume_completed(transfer_id, owner_user_id=owner, client_id=device)
        consumed = True
        return receipt
    finally:
        if not consumed:
            file_transfer_store.abort(transfer_id, owner_user_id=owner, client_id=device, internal=True)


__all__ = [
    'BrowserFileTransferError', 'BrowserFileTransferStore',
    'TRANSFER_TTL_SECONDS', 'MAX_TRANSFER_BYTES', 'MAX_TRANSFER_COMMAND_TIMEOUT_SECONDS',
    'MAX_CHUNK_BYTES', 'MIN_TRANSFER_CHUNK_BYTES', 'MAX_STAGING_ARTIFACTS',
    'STAGING_HANDOFF_GRACE_SECONDS', 'STAGING_FILENAME_PREFIX', 'SERVER_DOWNLOAD_FILENAME_PREFIX',
    'file_transfer_store', 'fetch_file_via_browser',
]
