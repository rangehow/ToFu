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
from urllib.parse import urlsplit

from lib.browser import _rust_bridge
from lib.config_dir import fetched_path
from lib.log import audit_log, get_logger

logger = get_logger(__name__)

TRANSFER_TTL_SECONDS = 180
MAX_TRANSFER_COMMAND_TIMEOUT_SECONDS = 120
MAX_TRANSFER_BYTES = 500 * 1024 * 1024
MAX_CHUNK_BYTES = 256 * 1024
MIN_TRANSFER_CHUNK_BYTES = 16 * 1024
MAX_STAGING_ARTIFACTS = 2048
STAGING_HANDOFF_GRACE_SECONDS = 10 * 60
STAGING_FILENAME_PREFIX = 'browser-transfer-'
_STAGING_PART_PREFIX = f'.{STAGING_FILENAME_PREFIX}'
SERVER_DOWNLOAD_FILENAME_PREFIX = 'server-download-'
_SERVER_DOWNLOAD_PART_PREFIX = f'.{SERVER_DOWNLOAD_FILENAME_PREFIX}'
_BROWSER_STAGING_TTL_HOURS = 7 * 24
_MAX_TRANSFER_URL_CHARS = 8192


class BrowserFileTransferError(RuntimeError):
    """Typed failure raised by the transfer owner and projected by routes."""

    def __init__(self, code: str, message: str, *, status: int = 400):
        self.code = str(code)
        self.status = int(status)
        super().__init__(message)


def _positive_owner(value) -> str:
    return str(_rust_bridge.call('ft_positive_owner', {'raw': '' if value is None else str(value)}))


def _token_matches(expected: str, candidate: object) -> bool:
    return bool(_rust_bridge.call('ft_token_matches', {
        'expected': '' if expected is None else str(expected),
        'candidate': '' if candidate is None else str(candidate),
    }))


def _http_url(value, *, field_name: str) -> str:
    return str(_rust_bridge.call('ft_validate_http_url', {
        'value': '' if value is None else str(value), 'field_name': field_name,
    }))


def _bounded_text(value, limit: int) -> str:
    return str(_rust_bridge.call('ft_bounded_text', {
        'value': '' if value is None else str(value), 'limit': int(limit),
    }))


def _content_disposition_filename(value: str) -> str:
    return str(_rust_bridge.call('ft_content_disposition_filename', {
        'value': '' if value is None else str(value),
    }))


def _guess_ext(content_type: str) -> str | None:
    ct = str(content_type or '').split(';', 1)[0].strip().lower()
    if not ct:
        return None
    guessed = mimetypes.guess_extension(ct) or ''
    if not guessed:
        return None
    return '.jpg' if guessed == '.jpe' else guessed


def _safe_server_download_filename(
    source_url: str,
    suggested_filename: str,
    content_type: str,
) -> str:
    return str(_rust_bridge.call('ft_safe_filename_core', {
        'prefix': SERVER_DOWNLOAD_FILENAME_PREFIX,
        'id': uuid.uuid4().hex,
        'hint_primary': str(suggested_filename or ''),
        'fallback_url': str(source_url or ''),
        'content_type': str(content_type or ''),
        'default_stem': 'server-file',
        'guessed_ext_override': _guess_ext(content_type),
    }))


def _browser_staging_budget_bytes() -> int:
    """Return the boot-probed budget with a non-bypassable hard ceiling."""
    from runtime_guards import resolve_resource_budget

    return resolve_resource_budget(
        'TOFU_BROWSER_STAGING_MAX_MIB', minimum=16, maximum=4096,
    ) * 1024 * 1024


def _browser_staging_ttl_seconds() -> int:
    try:
        hours = int(os.environ.get(
            'TOFU_BROWSER_STAGING_TTL_HOURS',
            _BROWSER_STAGING_TTL_HOURS,
        ))
    except (TypeError, ValueError, OverflowError):
        hours = _BROWSER_STAGING_TTL_HOURS
    return max(1, min(30 * 24, hours)) * 3600


@lru_cache(maxsize=1)
def _storage_min_free_bytes() -> int:
    """Resolve the shared live-volume reserve without an unbounded override."""
    from runtime_guards import resolve_resource_budget

    return resolve_resource_budget(
        'TOFU_STORAGE_MIN_FREE_BYTES',
        minimum=64 * 1024 * 1024,
        maximum=1024 * 1024 * 1024 * 1024,
    )


def _live_staging_headroom(growth_bytes: int) -> bool:
    """Fail lean when the actual staging volume cannot preserve its reserve."""
    root = os.path.dirname(fetched_path('path-probe'))
    try:
        free_bytes = int(shutil.disk_usage(root).free)
    except (OSError, ValueError) as exc:
        logger.warning('[BrowserFileTransfer] disk headroom probe failed: %s', exc)
        return False
    return int(growth_bytes) <= max(0, free_bytes - _storage_min_free_bytes())


class BrowserFileTransferStore:
    """Lifecycle-owned transfer registry (Rust state machine) plus atomic blob writer."""

    def __init__(
        self,
        *,
        ttl_seconds: int = TRANSFER_TTL_SECONDS,
        max_active: int | None = None,
        max_per_owner: int | None = None,
        clock=time.time,
    ):
        self.ttl_seconds = max(1, int(ttl_seconds))
        self._clock = clock
        self._lock = threading.RLock()
        self._handle: int = int(
            _rust_bridge.call('ft_store_create', {'ttl_seconds': self.ttl_seconds})['handle']
        )
        self._digests: dict[str, hashlib._Hash] = {}
        self._transfers: dict[str, SimpleNamespace] = {}

    def __del__(self) -> None:
        h = getattr(self, '_handle', 0)
        bridge = _rust_bridge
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
            logger.warning('[BrowserFileTransfer] staging cleanup failed (errno=%s)',
                           getattr(exc, 'errno', None))
            return False

    def _delete_paths(self, paths) -> None:
        for path in paths or ():
            self._delete_path(str(path))

    def _unwrap_ft_res(self, res: dict, op: str) -> dict:
        if res.get('ok'):
            return res['data']
        self._delete_paths(res.get('unlink_paths'))
        _rust_bridge.raise_rpc_error(res['error'], op)
        raise RuntimeError(f'unreachable {op}')

    @staticmethod
    def _require_read_policy(owner_user_id: str, client_id: str, profile: str, url: str) -> None:
        from lib.browser.access import require_access

        try:
            require_access(
                owner_user_id, url, access='read',
                client_id=client_id, profile=profile,
            )
        except Exception as exc:
            raise BrowserFileTransferError(
                'browser_file_transfer_redirect_denied',
                'Browser file transfer redirect is not allowed by read policy',
                status=403,
            ) from exc

    def _reclaim_staging(self, additional_bytes: int, additional_files: int) -> None:
        root = os.path.dirname(fetched_path('path-probe'))
        protected = [
            os.path.realpath(p)
            for p in _rust_bridge.call('ft_store_protected_paths', {'handle': self._handle})
            if p
        ]
        entries = []
        size_by_path: dict[str, int] = {}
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
                    entries.append({
                        'name': entry.name,
                        'path': real,
                        'mtime': float(st.st_mtime),
                        'size': int(st.st_size),
                    })
        except OSError as exc:
            logger.warning('[BrowserFileTransfer] staging scan failed: %s', exc)
            return

        plan = _rust_bridge.call('ft_plan_reclaim_staging', {
            'entries': entries,
            'protected': protected,
            'now': float(self._clock()),
            'partial_ttl': float(self.ttl_seconds),
            'committed_ttl': float(_browser_staging_ttl_seconds()),
            'budget_bytes': int(_browser_staging_budget_bytes()),
            'additional_bytes': int(additional_bytes),
            'additional_files': int(additional_files),
        })
        total = int(plan['surviving_bytes'])
        file_count = int(plan['surviving_files'])
        budget = int(plan['budget_bytes'])
        max_artifacts = int(MAX_STAGING_ARTIFACTS)
        for path in plan.get('expired_deletes') or ():
            if not self._delete_path(path):
                total += size_by_path.get(path, 0)
                file_count += 1
        for cand in plan.get('lru_candidates') or ():
            if total + additional_bytes <= budget and file_count + additional_files <= max_artifacts:
                break
            if self._delete_path(cand['path']):
                total -= int(cand['size'])
                file_count -= 1

    def sweep_expired(self) -> int:
        with self._lock:
            res = _rust_bridge.call('ft_store_sweep_expired', {
                'handle': self._handle, 'now': float(self._clock()),
            })
            self._delete_paths(res.get('unlink_paths'))
            count = int(res['count'])
            if count and self._transfers:
                alive = set(_rust_bridge.call('ft_store_protected_paths', {'handle': self._handle}))
                for tid, ref in list(self._transfers.items()):
                    if ref.part_path not in alive:
                        self._transfers.pop(tid, None)
                        self._digests.pop(tid, None)
            return count

    def stage_server_response(
        self,
        *,
        owner_user_id,
        source_url: str,
        body: bytes,
        content_type: str = '',
        suggested_filename: str = '',
    ) -> dict:
        owner = _positive_owner(owner_user_id)
        source = _http_url(source_url, field_name='source_url')
        if not isinstance(body, (bytes, bytearray, memoryview)):
            raise BrowserFileTransferError(
                'server_download_invalid_body', 'Server download body must be bytes',
            )
        payload = bytes(body)
        size_bytes = len(payload)
        if size_bytes > MAX_TRANSFER_BYTES:
            raise BrowserFileTransferError(
                'server_download_too_large',
                f'Server download exceeds the {MAX_TRANSFER_BYTES}-byte hard limit',
                status=413,
            )

        self.sweep_expired()
        with self._lock:
            if not _live_staging_headroom(size_bytes):
                raise BrowserFileTransferError(
                    'server_download_disk_headroom',
                    'Server staging cannot preserve its live free-space reserve',
                    status=503,
                )
            self._reclaim_staging(size_bytes, 1)
            filename = _safe_server_download_filename(source, suggested_filename, content_type)
            final_path = fetched_path(filename)
            partial_path = fetched_path(f'.{filename}.{uuid.uuid4().hex}.part')
            try:
                with open(partial_path, 'xb') as stream:
                    os.chmod(partial_path, 0o600)
                    stream.write(payload)
                    stream.flush()
                    os.fsync(stream.fileno())
                os.replace(partial_path, final_path)
            except OSError as exc:
                self._delete_path(partial_path)
                raise BrowserFileTransferError(
                    'server_download_storage_error',
                    'Could not commit server download staging file',
                    status=500,
                ) from exc

        digest = hashlib.sha256(payload).hexdigest()
        audit_log(
            'server_download_staged',
            owner_user_id=owner,
            source_domain=(urlsplit(source).hostname or ''),
            size_bytes=size_bytes,
            sha256=digest,
        )
        return {
            'location': 'server_staging',
            'path': final_path,
            'filename': filename,
            'contentType': _bounded_text(content_type, 256),
            'sizeBytes': size_bytes,
            'sha256': digest,
        }

    def create(
        self,
        *,
        owner_user_id,
        client_id: str,
        profile: str,
        source_url: str,
        max_bytes: int,
    ) -> dict:
        self.sweep_expired()
        now = float(self._clock())
        with self._lock:
            self._reclaim_staging(0, 1)
            part_template = fetched_path('{name}')
            res = _rust_bridge.call('ft_store_new_transfer', {
                'handle': self._handle,
                'owner_user_id': '' if owner_user_id is None else str(owner_user_id),
                'client_id': str(client_id or ''),
                'profile': str(profile or ''),
                'source_url': str(source_url or ''),
                'max_bytes': max_bytes,
                'now': now,
                'part_path_template': part_template,
            }, sanitize=True)
            tid = str(res['response']['transferId'])
            self._digests[tid] = hashlib.sha256()
            self._transfers[tid] = SimpleNamespace(
                part_path=fetched_path(f'{_STAGING_PART_PREFIX}{tid}.part'),
            )
            return dict(res['response'])

    def start(
        self,
        transfer_id: str,
        *,
        owner_user_id,
        client_id: str,
        token: str,
        final_url: str,
        response_status,
        content_type: str = '',
        content_disposition: str = '',
        content_length=None,
        suggested_filename: str = '',
    ) -> dict:
        with self._lock:
            now = float(self._clock())
            auth_raw = _rust_bridge.call('ft_store_authorize_info', {
                'handle': self._handle,
                'transfer_id': str(transfer_id or ''),
                'owner_user_id': '' if owner_user_id is None else str(owner_user_id),
                'client_id': str(client_id or ''),
                'token': '' if token is None else str(token),
                'now': now,
            })
            info = self._unwrap_ft_res(auth_raw, 'ft_store_authorize_info')
            final = _http_url(final_url, field_name='final_url')
            self._require_read_policy(info['owner_user_id'], info['client_id'], info['profile'], info['source_url'])
            self._require_read_policy(info['owner_user_id'], info['client_id'], info['profile'], final)
            prep_raw = _rust_bridge.call('ft_store_start_prepare', {
                'handle': self._handle,
                'transfer_id': str(transfer_id or ''),
                'owner_user_id': '' if owner_user_id is None else str(owner_user_id),
                'client_id': str(client_id or ''),
                'token': '' if token is None else str(token),
                'final_url': final,
                'response_status': response_status,
                'content_type': str(content_type or ''),
                'content_disposition': str(content_disposition or ''),
                'content_length': content_length,
                'suggested_filename': str(suggested_filename or ''),
                'now': now,
            }, sanitize=True)
            prep = self._unwrap_ft_res(prep_raw, 'ft_store_start_prepare')
            if prep.get('idempotent'):
                return dict(prep['response'])
            part_path = str(prep['part_path'])
            try:
                fd = os.open(part_path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
                os.close(fd)
            except FileExistsError as exc:
                raise BrowserFileTransferError(
                    'browser_file_transfer_state_conflict',
                    'Browser file transfer staging path already exists',
                    status=409,
                ) from exc
            except OSError as exc:
                raise BrowserFileTransferError(
                    'browser_file_transfer_storage_error',
                    'Could not create browser file-transfer staging file',
                    status=500,
                ) from exc
            _rust_bridge.call('ft_store_start_commit', {
                'handle': self._handle,
                'transfer_id': str(transfer_id or ''),
                'metadata': prep['metadata'],
            })
            return dict(prep['response'])

    def append_chunk(
        self,
        transfer_id: str,
        sequence: int,
        payload: bytes,
        *,
        owner_user_id,
        client_id: str,
        token: str,
        declared_sha256: str = '',
    ) -> dict:
        body = bytes(payload or b'')
        digest = hashlib.sha256(body).hexdigest()
        with self._lock:
            now = float(self._clock())
            val_raw = _rust_bridge.call('ft_store_append_validate', {
                'handle': self._handle,
                'transfer_id': str(transfer_id or ''),
                'sequence': sequence,
                'chunk_len': len(body),
                'chunk_sha256': digest,
                'declared_sha256': str(declared_sha256 or ''),
                'owner_user_id': '' if owner_user_id is None else str(owner_user_id),
                'client_id': str(client_id or ''),
                'token': '' if token is None else str(token),
                'now': now,
            }, sanitize=True)
            val = self._unwrap_ft_res(val_raw, 'ft_store_append_validate')
            if val.get('duplicate'):
                return dict(val['response'])
            if not _live_staging_headroom(len(body)):
                raise BrowserFileTransferError(
                    'browser_file_transfer_disk_headroom',
                    'Server staging cannot preserve its live free-space reserve',
                    status=507,
                )
            part_path = str(val['part_path'])
            expected_size = int(val['expected_received_bytes'])
            try:
                if os.path.getsize(part_path) != expected_size:
                    raise OSError('staging size does not match transfer state')
                with open(part_path, 'ab') as stream:
                    stream.write(body)
            except OSError as exc:
                raise BrowserFileTransferError(
                    'browser_file_transfer_storage_error',
                    'Could not append browser file-transfer bytes',
                    status=500,
                ) from exc
            tid = str(transfer_id or '').strip()
            hasher = self._digests.setdefault(tid, hashlib.sha256())
            hasher.update(body)
            return dict(_rust_bridge.call('ft_store_append_commit', {
                'handle': self._handle,
                'transfer_id': tid,
                'seq': int(val['seq']),
                'chunk_len': len(body),
                'chunk_sha256': digest,
            }))

    def complete(
        self,
        transfer_id: str,
        *,
        owner_user_id,
        client_id: str,
        token: str,
        total_bytes,
        chunk_count,
    ) -> dict:
        with self._lock:
            now = float(self._clock())
            prep_raw = _rust_bridge.call('ft_store_complete_prepare', {
                'handle': self._handle,
                'transfer_id': str(transfer_id or ''),
                'owner_user_id': '' if owner_user_id is None else str(owner_user_id),
                'client_id': str(client_id or ''),
                'token': '' if token is None else str(token),
                'total_bytes': total_bytes,
                'chunk_count': chunk_count,
                'guessed_ext': None,
                'now': now,
            }, sanitize=True)
            prep = self._unwrap_ft_res(prep_raw, 'ft_store_complete_prepare')
            if prep.get('already_completed'):
                return dict(prep['response'])
            self._require_read_policy(prep['owner_user_id'], prep['client_id'], prep['profile'], prep['source_url'])
            self._require_read_policy(prep['owner_user_id'], prep['client_id'], prep['profile'], prep['final_url'])
            part_path = str(prep['part_path'])
            filename = str(prep['filename'])
            final_path = fetched_path(filename)
            try:
                if os.path.getsize(part_path) != int(prep['received_bytes']):
                    raise OSError('staging size does not match transfer state')
                os.chmod(part_path, 0o600)
                with open(part_path, 'rb') as stream:
                    os.fsync(stream.fileno())
                os.replace(part_path, final_path)
            except OSError as exc:
                raise BrowserFileTransferError(
                    'browser_file_transfer_storage_error',
                    'Could not commit browser file-transfer staging file',
                    status=500,
                ) from exc
            tid = str(transfer_id or '').strip()
            hasher = self._digests.get(tid) or hashlib.sha256()
            committed = _rust_bridge.call('ft_store_complete_commit', {
                'handle': self._handle,
                'transfer_id': tid,
                'final_path': final_path,
                'filename': filename,
                'sha256_hex': hasher.hexdigest(),
                'now': float(self._clock()),
            })
            audit = committed['audit']
            audit_log(
                'browser_file_transfer_completed',
                owner_user_id=audit['owner_user_id'],
                browser_client=audit['browser_client'],
                source_domain=audit['source_domain'],
                final_domain=audit['final_domain'],
                size_bytes=audit['size_bytes'],
                sha256=audit['sha256'],
            )
            return dict(committed['response'])

    def consume_completed(
        self,
        transfer_id: str,
        *,
        owner_user_id,
        client_id: str,
    ) -> dict:
        with self._lock:
            tid = str(transfer_id or '')
            info = _rust_bridge.call('ft_store_consume_lookup', {
                'handle': self._handle,
                'transfer_id': tid,
                'owner_user_id': '' if owner_user_id is None else str(owner_user_id),
                'client_id': str(client_id or ''),
            })
            try:
                self._require_read_policy(info['owner_user_id'], info['client_id'], info['profile'], info['source_url'])
                self._require_read_policy(info['owner_user_id'], info['client_id'], info['profile'], info['final_url'])
            except BrowserFileTransferError:
                fin = _rust_bridge.call('ft_store_consume_finish', {
                    'handle': self._handle, 'transfer_id': info['transfer_id'], 'denied': True,
                })
                self._digests.pop(info['transfer_id'], None)
                self._transfers.pop(info['transfer_id'], None)
                self._delete_paths(fin.get('unlink_paths'))
                raise
            receipt = dict(info['receipt'])
            try:
                handoff_at = self._clock()
                os.utime(str(receipt.get('path') or ''), (handoff_at, handoff_at), follow_symlinks=False)
            except OSError as exc:
                logger.debug('[BrowserFileTransfer] could not refresh handoff retention timestamp (errno=%s)',
                             getattr(exc, 'errno', None))
            _rust_bridge.call('ft_store_consume_finish', {
                'handle': self._handle, 'transfer_id': info['transfer_id'], 'denied': False,
            })
            self._digests.pop(info['transfer_id'], None)
            self._transfers.pop(info['transfer_id'], None)
            return receipt

    def abort(
        self,
        transfer_id: str,
        *,
        owner_user_id,
        client_id: str,
        token: str | None = None,
        internal: bool = False,
    ) -> bool:
        with self._lock:
            res = _rust_bridge.call('ft_store_abort', {
                'handle': self._handle,
                'transfer_id': str(transfer_id or ''),
                'owner_user_id': '' if owner_user_id is None else str(owner_user_id),
                'client_id': str(client_id or ''),
                'token': token,
                'internal': bool(internal),
            })
            self._digests.pop(str(transfer_id or ''), None)
            self._transfers.pop(str(transfer_id or ''), None)
            self._delete_paths(res.get('unlink_paths'))
            return bool(res['aborted'])

    def clear_for_tests(self) -> None:
        with self._lock:
            res = _rust_bridge.call('ft_store_clear_all', {'handle': self._handle})
            self._digests.clear()
            self._transfers.clear()
            self._delete_paths(res.get('unlink_paths'))


file_transfer_store = BrowserFileTransferStore()


def fetch_file_via_browser(
    url: str,
    *,
    max_bytes: int,
    timeout: int,
    client_id: str,
    owner_user_id,
) -> dict:
    """Stream one authenticated browser response into server staging."""
    from lib.browser.access import require_access
    from lib.browser.protocol import BrowserCapability, require_capabilities
    from lib.browser.queue import is_extension_connected, send_browser_command

    owner = _positive_owner(owner_user_id)
    device = str(client_id or '').strip()
    source = _http_url(url, field_name='url')
    if not is_extension_connected(device, owner_user_id=owner):
        raise BrowserFileTransferError(
            'browser_file_transfer_offline',
            'The selected browser extension is not connected for this user',
            status=503,
        )
    info = require_capabilities(device, [BrowserCapability.FILE_EXPORT])
    require_access(owner, source, access='read', client_id=device, profile=info.get('profile', ''))
    transfer = file_transfer_store.create(
        owner_user_id=owner, client_id=device, profile=info.get('profile', ''),
        source_url=source, max_bytes=max_bytes,
    )
    transfer_id = transfer['transferId']
    consumed = False
    try:
        command_timeout = max(35, min(MAX_TRANSFER_COMMAND_TIMEOUT_SECONDS, int(timeout or 35)))
        result, error = send_browser_command(
            'fetch_file_to_server',
            {
                'url': source,
                'transferId': transfer_id,
                'transferToken': transfer['transferToken'],
                'maxBytes': transfer['maxBytes'],
                'chunkBytes': transfer['chunkBytes'],
                'timeoutMs': (command_timeout - 10) * 1000,
            },
            timeout=command_timeout,
            client_id=device,
            owner_user_id=owner,
        )
        _rust_bridge.call('ft_classify_fetch_file_result', {
            'transfer_id': transfer_id,
            'max_bytes': int(transfer['maxBytes']),
            'result': result,
            'error': error,
        }, sanitize=True)
        receipt = file_transfer_store.consume_completed(
            transfer_id, owner_user_id=owner, client_id=device,
        )
        consumed = True
        return receipt
    finally:
        if not consumed:
            file_transfer_store.abort(
                transfer_id, owner_user_id=owner, client_id=device, internal=True,
            )


__all__ = [
    'BrowserFileTransferError', 'BrowserFileTransferStore',
    'TRANSFER_TTL_SECONDS', 'MAX_TRANSFER_BYTES',
    'MAX_TRANSFER_COMMAND_TIMEOUT_SECONDS',
    'MAX_CHUNK_BYTES', 'MIN_TRANSFER_CHUNK_BYTES',
    'MAX_STAGING_ARTIFACTS', 'STAGING_HANDOFF_GRACE_SECONDS',
    'STAGING_FILENAME_PREFIX',
    'SERVER_DOWNLOAD_FILENAME_PREFIX',
    'file_transfer_store',
    'fetch_file_via_browser',
]
