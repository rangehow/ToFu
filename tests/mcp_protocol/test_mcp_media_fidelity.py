"""Synthetic MCP media fidelity over the Rust result projector (packages/tofu-mcp)."""
from __future__ import annotations

import atexit
import base64
import hashlib
import io
import math
import os
import shutil
import subprocess
import tempfile
import threading
from pathlib import Path

import pytest
from PIL import Image

from lib.mcp.bridge_relay import _decode_result
from lib.mcp.result_content import MAX_MCP_IMAGE_BYTES, MCPToolResult
from lib.mcp.rust_host import RustMCPHost, host_binary
from lib.tasks_pkg.mcp_result_media import capture_mcp_result_images

pytestmark = pytest.mark.unit

_HOST_LOCK = threading.Lock()
_HOST: RustMCPHost | None = None
_BUILD_DIR: str | None = None


def _ensure_host() -> RustMCPHost:
    global _HOST, _BUILD_DIR
    with _HOST_LOCK:
        if _HOST is not None:
            return _HOST
        binary = host_binary()
        if not binary:
            cargo = shutil.which('cargo') or next(
                (str(Path(home) / 'bin' / 'cargo')
                 for home in (os.environ.get('CARGO_HOME'), str(Path.home() / '.cargo'))
                 if home and (Path(home) / 'bin' / 'cargo').is_file()),
                None,
            )
            if cargo is None:
                pytest.skip('tofu-mcp-host binary not found and cargo is unavailable')
            _BUILD_DIR = tempfile.mkdtemp(prefix='tofu-mcp-media-target-')
            crate = Path(__file__).resolve().parents[2] / 'packages' / 'tofu-mcp'
            subprocess.run(
                [cargo, 'build', '--locked', '--offline', '--bin', 'tofu-mcp-host'],
                cwd=crate,
                check=True,
                env={**os.environ, 'CARGO_TARGET_DIR': _BUILD_DIR},
            )
            binary = str(Path(_BUILD_DIR) / 'debug' / 'tofu-mcp-host')
        _HOST = RustMCPHost(binary, env=dict(os.environ))
        atexit.register(_shutdown_host)
        return _HOST


def _shutdown_host() -> None:
    global _HOST, _BUILD_DIR
    if _HOST is not None:
        try:
            _HOST.close()
        finally:
            _HOST = None
    if _BUILD_DIR is not None:
        shutil.rmtree(_BUILD_DIR, ignore_errors=True)
        _BUILD_DIR = None


def png():
    output = io.BytesIO()
    Image.new('RGB', (3, 2), 'blue').save(output, format='PNG')
    return output.getvalue()


def call(blocks, structured=None, error=False):
    raw = {'content': list(blocks), 'isError': bool(error)}
    if structured is not None:
        raw['structuredContent'] = structured
    projected = _ensure_host().call('project_result', {'result': raw}, timeout=60)
    return _decode_result(projected)


def test_mixed_document_original_bytes_order_and_caption(monkeypatch):
    raw = png()
    encoded = base64.b64encode(raw).decode()
    text = 'before ' + '中' * 210000
    result = call([{'type': 'text', 'text': text},
                   {'type': 'image', 'data': encoded, 'mimeType': 'image/png', 'caption': 'original caption'},
                   {'type': 'text', 'text': 'after'}], {'table': [1, 2]})
    seen = []

    def ingest(data, mime, **kwargs):
        seen.append(data)
        return {'attachmentId': 'synthetic', 'toolCallId': 'c', 'sourceTool': 'mcp__x__read'}

    monkeypatch.setattr('lib.media_attachments.ingest_mcp_image', ingest)
    task = {'_userId': 7}
    assert capture_mcp_result_images(task, result, source_tool='mcp__x__read', tool_call_id='c') == 1
    assert seen == [raw]
    assert result.document_text.startswith(text)
    assert result.document_text.endswith('{"table": [1, 2]}')
    assert result.structured_json == '{"table": [1, 2]}'
    assert '[Truncated:' in str(result) and encoded not in str(result)
    assert [b['type'] for b in result.content_blocks] == ['text', 'image', 'text']
    receipt = result.media_refs[0]
    assert receipt['sourceOrdinal'] == 1
    assert receipt['sha256'] == hashlib.sha256(raw).hexdigest()
    assert receipt['caption'] == 'original caption' and receipt['view'] == 'source'
    assert result._modelReplaySources == ['tofu-media:synthetic']
    assert task['_mcpImages'][0]['caption'] == 'original caption'
    assert capture_mcp_result_images(task, result, source_tool='mcp__x__read', tool_call_id='c') == 0


@pytest.mark.parametrize('data,mime,reason', [('not base64!', 'image/png', 'invalid_base64'),
    (base64.b64encode(b'not an image').decode(), 'image/png', 'invalid_image'),
    (base64.b64encode(png()).decode(), 'image/jpeg', 'mime_mismatch'),
    ('eA==', 'image/svg+xml', 'unsupported_mime')])
def test_invalid_media_is_typed_unavailable(monkeypatch, data, mime, reason):
    result = call([{'type': 'image', 'data': data, 'mimeType': mime}])
    monkeypatch.setattr('lib.media_attachments.ingest_mcp_image', lambda *a, **k: pytest.fail('invalid input persisted'))
    assert capture_mcp_result_images({'_userId': 1}, result, source_tool='mcp__x__r', tool_call_id='c') == 0
    assert result.media_refs[0]['status'] == 'unavailable'
    assert result.media_refs[0]['reason'] == reason
    assert not result._modelReplaySources


def test_retention_failure_does_not_claim_saved(monkeypatch, caplog):
    result = call([{'type': 'image', 'data': base64.b64encode(png()).decode(), 'mimeType': 'image/png'}])

    def fail(*args, **kwargs):
        raise OSError('SECRET-media-store-detail')

    monkeypatch.setattr('lib.media_attachments.ingest_mcp_image', fail)
    task = {'_userId': 1}
    assert capture_mcp_result_images(task, result, source_tool='mcp__x__r', tool_call_id='c') == 0
    assert result.media_refs[0]['reason'] == 'retention_failed'
    assert task['_mcpImages'] == [] and not result._modelReplaySources
    assert 'retention failed for image 0' in caplog.text
    assert 'SECRET-media-store-detail' not in caplog.text
    assert 'SECRET-media-store-detail' not in str(result.media_refs)


def test_large_errors_and_body_are_canonical_not_preview():
    full = 'error detail ' * 50000
    result = call([{'type': 'text', 'text': full}], {'error': 'details'}, error=True)
    assert result.is_error
    assert full in result.document_text
    assert len(str(result)) < len(result.document_text)
    assert result.structured_json == '{"error": "details"}'


def test_oversized_native_data_not_retained_as_truncated_base64():
    data = 'a' * (4 * math.ceil(MAX_MCP_IMAGE_BYTES / 3) + 4)
    result = call([{'type': 'image', 'data': data, 'mimeType': 'image/png'}])
    assert 'data' not in result.image_contents[0]
    capture_mcp_result_images({'_userId': 1}, result, source_tool='mcp__x__r', tool_call_id='c')
    assert result.media_refs[0]['reason'] == 'image_byte_limit'


def test_embedded_resource_text_is_not_sdk_repr_or_blob():
    result = call([{'type': 'resource', 'resource': {'uri': 'synthetic:body', 'text': 'complete body'}},
                   {'type': 'resource', 'resource': {'uri': 'synthetic:binary', 'blob': 'SECRETBASE64'}}])
    assert 'complete body' in result.document_text
    assert result.content_blocks[0]['text'] == 'complete body'
    assert result.content_blocks[1]['reason'] == 'unsupported_resource_blob'
    assert 'SECRETBASE64' not in str(result)


def test_owner_unavailable_is_explicit_and_no_store(monkeypatch):
    result = call([{'type': 'image', 'data': base64.b64encode(png()).decode(), 'mimeType': 'image/png'}])
    monkeypatch.setattr('lib.media_attachments.ingest_mcp_image', lambda *a, **k: pytest.fail('no owner'))
    capture_mcp_result_images({}, result, source_tool='mcp__x__r', tool_call_id='c')
    assert result.media_refs[0]['reason'] == 'owner_unavailable'


def test_exact_decoded_byte_limit_accepts_base64_padding(monkeypatch):
    raw = png()
    monkeypatch.setattr('lib.tasks_pkg.mcp_result_media.MAX_MCP_IMAGE_BYTES', len(raw))
    monkeypatch.setattr('lib.media_attachments.ingest_mcp_image', lambda *a, **k: {'attachmentId': 'exact'})
    result = MCPToolResult('x', image_contents=({'data': base64.b64encode(raw).decode(), 'mimeType': 'image/png'},))
    assert capture_mcp_result_images({'_userId': 1}, result, source_tool='mcp__x__r', tool_call_id='c') == 1
    assert result.media_refs[0]['byteSize'] == len(raw)
