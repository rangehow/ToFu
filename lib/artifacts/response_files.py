"""Explicit existing-file publication over the immutable artifact codec."""

from __future__ import annotations

import base64
from functools import lru_cache
import hashlib
import os as os  # Existing publication fault-injection seam; shared with file_snapshot.
from pathlib import Path
import zipfile  # noqa: F401 - preserved monkeypatch seam for ZIP pre-allocation tests.

from lib.artifacts.core import ArtifactNotFoundError
from lib.error_envelope._rust_bridge import call as _call
from lib.response_assets import ID, owned_conversation  # noqa: F401

WARNING = 'Original HTML/SVG may execute scripts when opened locally. Download only if you trust it.'


@lru_cache(maxsize=1)
def contract():
    return _call('art_response_file_contract', {})


def safe_filename(name):
    return _call('art_safe_filename', {'name': name})


def _check_cancelled(cancelled):
    if cancelled is not None and cancelled():
        raise InterruptedError('File publication cancelled')


def read_project_file(path, roots, *, cancelled=None):
    from .file_snapshot import read_project_snapshot
    return read_project_snapshot(
        path, roots, include_bytes=True, fingerprint=False, check=lambda: _check_cancelled(cancelled)).content


def file_info(data, filename):
    res = _call('art_response_file_info', {'data_b64': base64.b64encode(data).decode('ascii'), 'filename': filename})
    return res['format'], res['info']


def public_file_info(info):
    return _call('art_public_file_info', {'info': info})


def envelope(data):
    return _call('art_response_file_envelope', {'data_b64': base64.b64encode(data).decode('ascii')})


def publish_file(path, title='', *, conv_id, user_id, roots, task_id='', cancelled=None, expected_output_digest=None):
    _check_cancelled(cancelled)
    from lib.artifacts import core
    owned_conversation(conv_id, user_id)
    _call('art_validate_publish_title', {'title': title}, sanitize=True)
    data = read_project_file(path, roots, cancelled=cancelled)
    if expected_output_digest is not None and hashlib.blake2b(data, digest_size=32).hexdigest() != expected_output_digest:
        raise ValueError('File differs from the task write receipt')
    fmt, info = file_info(data, Path(path).name)
    content = envelope(data) if fmt == 'file' else data.decode('utf-8', errors='strict')
    _check_cancelled(cancelled)
    row = core.create_artifact(
        conv_id=conv_id, content=content, format=fmt, source='response_file',
        title=title or info['filename'], task_id=task_id, meta={'responseFile': {**info, 'ownerUserId': user_id}})
    return _call('art_build_publish_receipt', {'row': row, 'format': fmt, 'info': info, 'user_id': user_id})


publish_response_file = publish_file


def _decode_file_row(row, *, expected_conv_id=None, expected_user_id=None):
    try:
        res = _call('art_decode_file_row', {
            'source': row.get('source'), 'format': row.get('format'), 'conv_id': row.get('conv_id'),
            'meta': row.get('meta'), 'content': row.get('content'),
            'expected_conv_id': expected_conv_id, 'expected_user_id': expected_user_id,
        })
        data = base64.b64decode(res['raw_b64']) if res['raw_b64'] is not None else row['content'].encode('utf-8', errors='strict')
        return data, res['info']
    except (ArtifactNotFoundError, PermissionError, ValueError, KeyError, TypeError) as exc:
        raise ArtifactNotFoundError('Response file unavailable') from exc


def load_artifact_for_delivery(artifact_id, *, user_id, conv_id=None):
    _call('art_check_delivery_args', {'artifact_id': artifact_id, 'user_id': user_id}, sanitize=True)
    from lib.artifacts.core import get_artifact
    row = get_artifact(artifact_id, file_access=True, user_id=user_id)
    if conv_id is not None and row['conv_id'] != conv_id:
        raise ArtifactNotFoundError('Unavailable')
    if row['source'] == 'response_file':
        data, info = _decode_file_row(row, expected_conv_id=conv_id, expected_user_id=user_id)
        return ({**row, 'content': ''} if row['format'] == 'file' else row), data, info
    return row, row['content'].encode('utf-8'), None


def load_file(artifact_id, *, user_id, conv_id=None):
    row, data, info = load_artifact_for_delivery(artifact_id, user_id=user_id, conv_id=conv_id)
    if row['source'] != 'response_file':
        raise ArtifactNotFoundError('Response file unavailable')
    return data, info


def download_payload(artifact_id, *, user_id, interactive=False, conv_id=None):
    row, data, info = load_artifact_for_delivery(artifact_id, user_id=user_id, conv_id=conv_id)
    return data, _call('art_download_metadata', {
        'source': row['source'], 'format': row['format'], 'title': row.get('title') or '',
        'artifact_id': artifact_id, 'interactive': bool(interactive), 'info': info,
    })
