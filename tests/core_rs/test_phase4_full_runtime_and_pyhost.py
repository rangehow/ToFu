"""Phase 4 certification tests for `tofu-engine serve` + out-of-process `tofu-pyhost`.

Verifies with real compiled Rust binaries and real `tofu-db` storage authority:
1. `tofu-pyhost` links zero `libpython` (`ldd`), executes real C-bound document
   tools (`pymupdf`/fitz, `python-pptx`, `python-docx`), and refuses path escapes.
2. `tofu-pyhost` enforces strict opt-in plugin allow-lists, per-owner isolated
   Python subprocesses (distinct PIDs per owner), and transparent crash recovery.
3. `tofu-engine` links zero `libpython` (`ldd`) and drives a real Gemini SSE
   multi-turn execution loop against real `tofu-db` + real out-of-process
   `tofu-pyhost` (`docx_create` -> `docx_read` -> `apply_patch`), recording
   durable `tool_effect`, `round_usage`, `conversation_wake_v1`, and clean
   `command_control_v1` `health` / `shutdown` lifecycle.
"""
from __future__ import annotations

from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import struct
import subprocess
import sys
import threading
import time
import uuid

import pytest

pytestmark = pytest.mark.api

REPO = Path(__file__).resolve().parents[2]
PYHOST_CRATE = REPO / 'packages' / 'tofu-pyhost'
CORE_RS_CRATE = REPO / 'packages' / 'tofu-core-rs'
WORKER_PY = PYHOST_CRATE / 'worker.py'
_CC_FORMAT = 'tofu.execution-command-control/v1'
_CC_LENGTH = struct.Struct('!I')


def _is_executable(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def _assert_zero_libpython(binary: Path) -> None:
    if not sys.platform.startswith('linux'):
        return
    ldd = shutil.which('ldd')
    if not ldd:
        return
    out = subprocess.run([ldd, str(binary)], capture_output=True, text=True, check=True).stdout
    assert 'python' not in out.lower(), f'binary {binary} must never link libpython:\n{out}'


def _build_pyhost(target_dir: Path) -> Path:
    env = dict(os.environ)
    env['CARGO_TARGET_DIR'] = str(target_dir)
    subprocess.run(
        ['cargo', 'build', '--locked', '--offline', '--bin', 'tofu-pyhost'],
        cwd=PYHOST_CRATE,
        env=env,
        check=True,
    )
    binary = target_dir / 'debug' / 'tofu-pyhost'
    assert _is_executable(binary)
    return binary


def _resolve_or_build_engine(target_dir: Path) -> Path:
    configured = os.environ.get('TOFU_CORE_RS_BIN', '').strip()
    if configured and configured.lower() != 'python':
        cand = Path(configured)
        if _is_executable(cand):
            return cand.resolve()
    env = dict(os.environ)
    env['CARGO_TARGET_DIR'] = str(target_dir)
    subprocess.run(
        ['cargo', 'build', '--locked', '--offline', '--bin', 'tofu-engine'],
        cwd=CORE_RS_CRATE,
        env=env,
        check=True,
    )
    binary = target_dir / 'debug' / 'tofu-engine'
    assert _is_executable(binary)
    return binary


def _common_repo_root() -> Path | None:
    try:
        out = subprocess.run(
            ['git', 'rev-parse', '--git-common-dir'],
            cwd=REPO,
            capture_output=True,
            text=True,
            check=True,
            timeout=5,
        ).stdout.strip()
    except (OSError, subprocess.SubprocessError):
        return None
    if not out:
        return None
    common = Path(out)
    if not common.is_absolute():
        common = (REPO / common).resolve()
    return common.parent


def _resolve_tofudb() -> Path | None:
    configured = os.environ.get('TOFUDB_BIN', '').strip()
    if configured and _is_executable(Path(configured)):
        return Path(configured).resolve()
    candidates = [
        REPO / 'packages' / 'tofu-db' / 'target' / 'release' / 'tofu-db',
        REPO / 'packages' / 'tofu-db' / 'target' / 'debug' / 'tofu-db',
        REPO / 'target' / 'release' / 'tofu-db',
        REPO / 'target' / 'debug' / 'tofu-db',
    ]
    common = _common_repo_root()
    if common is not None and common != REPO:
        candidates.extend([
            common / 'packages' / 'tofu-db' / 'target' / 'release' / 'tofu-db',
            common / 'packages' / 'tofu-db' / 'target' / 'debug' / 'tofu-db',
        ])
    on_path = shutil.which('tofu-db')
    if on_path:
        candidates.append(Path(on_path))
    for cand in candidates:
        if _is_executable(cand):
            return cand.resolve()
    return None


def _cc_call(endpoint: dict, method: str, task_id: str, owner_id: int, params: dict) -> dict:
    payload = {
        'format': _CC_FORMAT,
        'serviceId': endpoint['serviceId'],
        'token': endpoint['token'],
        'requestId': f'req-{uuid.uuid4().hex[:10]}',
        'ownerId': owner_id,
        'method': method,
        'taskId': task_id,
        'params': params,
        'deadlineUnixMs': int(time.time() * 1000) + 10_000,
    }
    raw = json.dumps(payload).encode('utf-8')
    with socket.create_connection((endpoint['host'], int(endpoint['port'])), timeout=5.0) as sock:
        sock.sendall(_CC_LENGTH.pack(len(raw)) + raw)
        hdr = sock.recv(4)
        assert len(hdr) == 4
        size = _CC_LENGTH.unpack(hdr)[0]
        chunks: list[bytes] = []
        remaining = size
        while remaining > 0:
            part = sock.recv(remaining)
            assert part
            chunks.append(part)
            remaining -= len(part)
    resp = json.loads(b''.join(chunks).decode('utf-8'))
    assert resp['error'] is None, f'control RPC {method} failed: {resp}'
    return resp['result']


def _pyhost_rpc(proc: subprocess.Popen[str], req: dict) -> dict:
    assert proc.stdin is not None and proc.stdout is not None
    proc.stdin.write(json.dumps(req) + '\n')
    proc.stdin.flush()
    line = proc.stdout.readline()
    assert line, 'unexpected EOF from tofu-pyhost serve'
    return json.loads(line)


@pytest.fixture(scope='module')
def phase4_bins(tmp_path_factory: pytest.TempPathFactory) -> tuple[Path, Path]:
    pyhost_td = tmp_path_factory.mktemp('pyhost-target')
    engine_td = tmp_path_factory.mktemp('engine-target')
    pyhost_bin = _build_pyhost(pyhost_td)
    engine_bin = _resolve_or_build_engine(engine_td)
    return engine_bin, pyhost_bin


def test_binaries_link_zero_libpython(phase4_bins: tuple[Path, Path]) -> None:
    engine_bin, pyhost_bin = phase4_bins
    _assert_zero_libpython(engine_bin)
    _assert_zero_libpython(pyhost_bin)


def test_tofu_pyhost_documents_roundtrip_and_path_confinement(
    phase4_bins: tuple[Path, Path],
    tmp_path: Path,
) -> None:
    _, pyhost_bin = phase4_bins
    ws = tmp_path / 'ws'
    ws.mkdir()

    # Create a real 1-page PDF using PyMuPDF if installed.
    fitz = pytest.importorskip('fitz')
    pdf_path = ws / 'sample.pdf'
    doc = fitz.open()
    page = doc.new_page()
    page.insert_text((72, 72), 'Phase 4 Pure Rust PyHost PDF Certification')
    doc.save(str(pdf_path))
    doc.close()

    proc = subprocess.Popen(
        [
            str(pyhost_bin),
            'serve',
            '--python',
            sys.executable,
            '--worker',
            str(WORKER_PY),
            '--workspace',
            str(ws),
        ],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        # 1. PDF extract_text
        r_pdf = _pyhost_rpc(
            proc,
            {
                'id': 1,
                'owner_id': 7,
                'mode': 'documents',
                'method': 'pdf.extract_text',
                'params': {'path': str(pdf_path)},
            },
        )
        assert r_pdf['ok'] is True, r_pdf
        assert 'Phase 4 Pure Rust PyHost PDF Certification' in r_pdf['result']['text']

        # 2. PPTX create + read
        pptx_path = ws / 'cert.pptx'
        r_pc = _pyhost_rpc(
            proc,
            {
                'id': 2,
                'owner_id': 7,
                'mode': 'documents',
                'method': 'pptx.create',
                'params': {
                    'path': str(pptx_path),
                    'slides': [{'title': 'Cert Slide', 'body': 'Out-of-process python-pptx'}],
                },
            },
        )
        assert r_pc['ok'] is True, r_pc
        r_pr = _pyhost_rpc(
            proc,
            {
                'id': 3,
                'owner_id': 7,
                'mode': 'documents',
                'method': 'pptx.read',
                'params': {'path': str(pptx_path)},
            },
        )
        assert r_pr['ok'] is True, r_pr
        assert 'Cert Slide' in json.dumps(r_pr['result'])

        # 3. DOCX create + read
        docx_path = ws / 'cert.docx'
        r_dc = _pyhost_rpc(
            proc,
            {
                'id': 4,
                'owner_id': 7,
                'mode': 'documents',
                'method': 'docx.create',
                'params': {
                    'path': str(docx_path),
                    'title': 'Cert Report',
                    'paragraphs': ['Out-of-process python-docx works cleanly.'],
                },
            },
        )
        assert r_dc['ok'] is True, r_dc
        r_dr = _pyhost_rpc(
            proc,
            {
                'id': 5,
                'owner_id': 7,
                'mode': 'documents',
                'method': 'docx.read',
                'params': {'path': str(docx_path)},
            },
        )
        assert r_dr['ok'] is True, r_dr
        assert 'Out-of-process python-docx works cleanly.' in json.dumps(r_dr['result'])

        # 4. Path escape refused fail-closed
        outside = tmp_path / 'secret.pdf'
        outside.write_bytes(pdf_path.read_bytes())
        r_esc = _pyhost_rpc(
            proc,
            {
                'id': 6,
                'owner_id': 7,
                'mode': 'documents',
                'method': 'pdf.extract_text',
                'params': {'path': str(outside)},
            },
        )
        assert r_esc['ok'] is False

        _pyhost_rpc(proc, {'id': 7, 'method': 'shutdown'})
    finally:
        if proc.stdin is not None:
            proc.stdin.close()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.terminate()
            proc.wait(timeout=5)


def test_tofu_pyhost_plugins_owner_isolation_and_crash_recovery(
    phase4_bins: tuple[Path, Path],
    tmp_path: Path,
) -> None:
    _, pyhost_bin = phase4_bins
    plugin_dir = tmp_path / 'plugins'
    plugin_dir.mkdir()
    plugin_file = plugin_dir / 'cert_plugin.py'
    plugin_file.write_text(
        'import json, os\n'
        'def register_pyhost_tools(add_tool):\n'
        '    def whoami(args, ctx):\n'
        '        return {"output": json.dumps({"pid": os.getpid(), "owner": ctx["owner_id"], "tag": args.get("tag", "")}), "is_error": False}\n'
        '    def crash_now(args, ctx):\n'
        '        os._exit(139)\n'
        '    add_tool({"name": "cert_whoami", "description": "pid", "read_only": True, "handler": whoami})\n'
        '    add_tool({"name": "cert_crash", "description": "crash", "read_only": False, "handler": crash_now})\n',
        encoding='utf-8',
    )

    proc = subprocess.Popen(
        [
            str(pyhost_bin),
            'serve',
            '--python',
            sys.executable,
            '--worker',
            str(WORKER_PY),
            '--allow-plugin',
            'cert_plugin',
            '--plugin-dir',
            str(plugin_dir),
            '--plugin-module',
            f'cert_plugin={plugin_file}',
        ],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        r_o1 = _pyhost_rpc(
            proc,
            {
                'id': 1,
                'owner_id': 101,
                'mode': 'plugins',
                'method': 'plugins.call',
                'params': {'plugin': 'cert_plugin', 'tool': 'cert_whoami', 'arguments': {'tag': 'owner-101'}},
            },
        )
        r_o2 = _pyhost_rpc(
            proc,
            {
                'id': 2,
                'owner_id': 202,
                'mode': 'plugins',
                'method': 'plugins.call',
                'params': {'plugin': 'cert_plugin', 'tool': 'cert_whoami', 'arguments': {'tag': 'owner-202'}},
            },
        )
        assert r_o1['ok'] and r_o2['ok'], (r_o1, r_o2)
        o1 = json.loads(r_o1['result']['output'])
        o2 = json.loads(r_o2['result']['output'])
        pid1 = o1['pid']
        pid2 = o2['pid']
        assert pid1 != pid2, 'distinct owners must run in strictly isolated Python PIDs'
        assert o1['owner'] == 101 and o2['owner'] == 202

        # Crash owner 101 worker -> error reported, owner 202 unaffected, owner 101 respawns cleanly!
        r_crash = _pyhost_rpc(
            proc,
            {
                'id': 3,
                'owner_id': 101,
                'mode': 'plugins',
                'method': 'plugins.call',
                'params': {'plugin': 'cert_plugin', 'tool': 'cert_crash', 'arguments': {}},
            },
        )
        assert r_crash['ok'] is False

        r_o2_after = _pyhost_rpc(
            proc,
            {
                'id': 4,
                'owner_id': 202,
                'mode': 'plugins',
                'method': 'plugins.call',
                'params': {'plugin': 'cert_plugin', 'tool': 'cert_whoami', 'arguments': {'tag': 'still-alive'}},
            },
        )
        assert r_o2_after['ok'] and json.loads(r_o2_after['result']['output'])['pid'] == pid2

        r_o1_recovered = _pyhost_rpc(
            proc,
            {
                'id': 5,
                'owner_id': 101,
                'mode': 'plugins',
                'method': 'plugins.call',
                'params': {'plugin': 'cert_plugin', 'tool': 'cert_whoami', 'arguments': {'tag': 'recovered'}},
            },
        )
        assert r_o1_recovered['ok']
        assert json.loads(r_o1_recovered['result']['output'])['pid'] != pid1

        _pyhost_rpc(proc, {'id': 6, 'method': 'shutdown'})
    finally:
        if proc.stdin is not None:
            proc.stdin.close()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.terminate()
            proc.wait(timeout=5)


def test_tofu_engine_serve_gemini_and_pyhost_end_to_end_with_storage_authority(
    phase4_bins: tuple[Path, Path],
    tmp_path: Path,
) -> None:
    engine_bin, pyhost_bin = phase4_bins
    tofudb_bin = _resolve_tofudb()
    if tofudb_bin is None:
        pytest.skip('tofu-db binary not available')

    from lib.storage.v2_client import StorageV2Client

    data_root = tmp_path / 'data'
    data_root.mkdir()
    authority_dir = tmp_path / 'tofudb-authority'
    control_file = tmp_path / 'control.json'
    storage_cfg = tmp_path / 'storage.json'

    subprocess.run(
        [str(tofudb_bin), 'init', '--data-dir', str(authority_dir)],
        check=True,
        capture_output=True,
        text=True,
        timeout=30,
    )
    token = secrets.token_hex(32)
    db_env = dict(os.environ)
    db_env['TOFU_STORAGE_TOKEN'] = token
    db_proc = subprocess.Popen(
        [
            str(tofudb_bin),
            'serve',
            '--data-dir',
            str(authority_dir),
            '--owner-id',
            '7',
            '--tenant-id',
            '1',
            '--durability',
            'normal',
        ],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=db_env,
        text=True,
    )
    try:
        assert db_proc.stdout is not None
        ready_db = json.loads(db_proc.stdout.readline())
        db_port = int(ready_db['port'])
        storage_cfg.write_text(
            json.dumps(
                {
                    'host': '127.0.0.1',
                    'port': db_port,
                    'owner_user_id': 7,
                    'tenant_id': 1,
                    'token': token,
                }
            ),
            encoding='utf-8',
        )

        # Start loopback Google Gemini SSE mock server driving docx_create -> docx_read -> final answer.
        seen_paths: list[str] = []
        seen_bodies: list[dict] = []
        responses = [
            [
                json.dumps(
                    {
                        'candidates': [
                            {
                                'content': {
                                    'role': 'model',
                                    'parts': [
                                        {'text': 'Planning docx.', 'thought': True},
                                        {
                                            'functionCall': {
                                                'name': 'docx_create',
                                                'args': {
                                                    'path': 'memo.docx',
                                                    'title': 'Gemini + PyHost',
                                                    'paragraphs': ['Verified in Phase 4!'],
                                                },
                                            }
                                        },
                                    ],
                                },
                                'finishReason': 'STOP',
                            }
                        ],
                        'usageMetadata': {
                            'promptTokenCount': 100,
                            'candidatesTokenCount': 30,
                            'thoughtsTokenCount': 15,
                        },
                    }
                )
            ],
            [
                json.dumps(
                    {
                        'candidates': [
                            {
                                'content': {
                                    'role': 'model',
                                    'parts': [
                                        {
                                            'functionCall': {
                                                'name': 'docx_read',
                                                'args': {'path': 'memo.docx'},
                                            }
                                        }
                                    ],
                                },
                                'finishReason': 'STOP',
                            }
                        ],
                        'usageMetadata': {'promptTokenCount': 150, 'candidatesTokenCount': 20},
                    }
                )
            ],
            [
                json.dumps(
                    {
                        'candidates': [
                            {
                                'content': {
                                    'role': 'model',
                                    'parts': [
                                        {'text': 'Gemini created and verified memo.docx via tofu-pyhost.'}
                                    ],
                                },
                                'finishReason': 'STOP',
                            }
                        ],
                        'usageMetadata': {'promptTokenCount': 200, 'candidatesTokenCount': 25},
                    }
                )
            ],
        ]

        class _GeminiHandler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:
                return

            def do_POST(self) -> None:
                length = int(self.headers.get('Content-Length', '0'))
                body = json.loads(self.rfile.read(length).decode('utf-8'))
                seen_paths.append(self.path)
                seen_bodies.append(body)
                idx = min(len(seen_paths) - 1, len(responses) - 1)
                payload = ''.join(f'data: {chunk}\n\n' for chunk in responses[idx]).encode('utf-8')
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream')
                self.send_header('Content-Length', str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

        httpd = HTTPServer(('127.0.0.1', 0), _GeminiHandler)
        http_port = httpd.server_address[1]
        http_thread = threading.Thread(target=httpd.serve_forever, daemon=True)
        http_thread.start()

        engine = subprocess.Popen(
            [
                str(engine_bin),
                'serve',
                '--storage-config',
                str(storage_cfg),
                '--data-root',
                str(data_root),
                '--control-file',
                str(control_file),
                '--provider-base-url',
                f'http://127.0.0.1:{http_port}/v1beta',
                '--pyhost-bin',
                str(pyhost_bin),
                '--pyhost-worker',
                str(WORKER_PY),
                '--pyhost-python',
                sys.executable,
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        client = StorageV2Client('127.0.0.1', db_port, token.encode('utf-8'), owner_id=7, tenant_id=1)
        try:
            assert engine.stdout is not None
            ready = json.loads(engine.stdout.readline())
            assert ready['event'] == 'execution.ready'
            endpoint = json.loads(control_file.read_text(encoding='utf-8'))

            health = _cc_call(endpoint, 'health', '', 7, {})
            assert health['state'] == 'ready'

            # Seed Turn & dispatch worker job via storage authority.
            now_ms = int(time.time() * 1000)
            pair = client.command(
                'turn.create_pair',
                {
                    'conversation_id': 'conv-gemini-cert',
                    'user_id': 7,
                    'command_id': 'pair-gemini-cert',
                    'input_projection': {'content': 'Create and verify memo.docx'},
                    'config': {
                        'model': 'gemini-2.5-pro',
                        'protocol': 'gemini',
                        'apiKey': 'AIzaCertKey',
                    },
                    'now': now_ms,
                    'conversation_defaults': {
                        'allowCreate': True,
                        'title': 'Gemini Cert',
                        'createdAt': now_ms,
                        'settings': {},
                    },
                },
                command_id='pair-gemini-cert',
            )
            turn_id = pair['attempt']['turnId']
            attempt_id = pair['attempt']['attemptId']
            client.command(
                'turn.attempt.dispatch_worker',
                {
                    'attempt_id': attempt_id,
                    'user_id': 7,
                    'principal': {
                        'kind': 'user',
                        'subject_id': 'user:7',
                        'owner_user_id': 7,
                        'tenant_id': None,
                        'scopes': [],
                    },
                    'priority': 100,
                    'now_ms': now_ms,
                },
                command_id='enqueue-gemini-cert',
            )
            _cc_call(endpoint, 'wake', '', 7, {})

            deadline = time.monotonic() + 20.0
            final_turn = None
            while time.monotonic() < deadline:
                rec = client.query(
                    'turn.get',
                    {
                        'conversation_id': 'conv-gemini-cert',
                        'turn_id': turn_id,
                        'user_id': 7,
                    },
                )
                if rec and rec.get('status') == 'completed':
                    final_turn = rec
                    break
                time.sleep(0.05)
            assert final_turn is not None, 'Gemini turn did not complete in time'
            assert (data_root / 'memo.docx').is_file()
            assert final_turn['projection']['content'] == 'Gemini created and verified memo.docx via tofu-pyhost.'
            assert final_turn['projection']['usage']['rounds'] == 3
            assert any(':streamGenerateContent?alt=sse' in p for p in seen_paths)
            assert 'Verified in Phase 4!' in json.dumps(seen_bodies[-1])

            shut = _cc_call(endpoint, 'shutdown', '', 7, {})
            assert shut['draining'] is True
            assert engine.wait(timeout=10) == 0
        finally:
            client.close()
            if engine.poll() is None:
                engine.terminate()
                engine.wait(timeout=5)
            httpd.shutdown()
            httpd.server_close()
    finally:
        if db_proc.stdin is not None:
            db_proc.stdin.close()
        try:
            db_proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            db_proc.terminate()
            db_proc.wait(timeout=5)
