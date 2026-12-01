"""Node-side joining delegated to Rust ``tofu-node attach --stdin --json``.

Responsibility: turn one join-dialog input (a pairing link, ``<url> <6-digit code>``,
or legacy ``<url> <token>`` connect line) into a persisted ``Attachment``
(``contracts/desktop_node_v1.schema.json``) by invoking the compiled Rust
``tofu-node`` binary. Pairing secrets travel strictly over stdin (never argv/env),
and live progress lines (including loopback browser-relay ports) stream from
stderr to ``log``.

Entry points: :func:`join`, :class:`JoinError`.
"""
from __future__ import annotations

import json
import socket
import subprocess
import sys
import threading
import time

from lib.desktop_wire.node_protocol import (
    RustNodeBinaryError,
    node_command,
    node_contract,
)
from lib.log import get_logger

logger = get_logger(__name__)


class JoinError(Exception):
    """Coded join failure; ``code`` maps to UI prose, ``str()`` holds no secret."""

    def __init__(self, code: str, detail: str = ''):
        self.code = code
        self.detail = detail
        super().__init__('join:%s%s' % (code, (':' + detail) if detail else ''))


def join(text: str, *, node_id: str, name: str = '', timeout: float = 8.0,
         log=lambda _msg: None, via_browser: bool = True, stop=None,
         kind: str = 'computer', publish=None, binary=None,
         relay_ports=None) -> dict:
    """Redeem one pairing input via Rust ``tofu-node attach`` and return the attachment.

    When ``publish`` is provided, Rust skips writing ``desktop_agent.json`` so
    the caller (e.g. :class:`lib.desktop_agent.links.RustNodeLinks`) can
    serialize saving the attachment and reloading its link process under one lock.
    """
    cmd = node_command('attach', '--stdin', '--json', binary=binary)
    if cmd is None:
        raise RustNodeBinaryError(
            'Rust tofu-node binary not found; build packages/tofu-node '
            'or place tofu-node on PATH.'
        )

    resolved_name = (name or socket.gethostname() or 'desktop').strip()
    spec: dict = {
        'input': text,
        'node_id': node_id,
        'name': resolved_name,
        'kind': kind,
        'via_browser': bool(via_browser),
        'timeout': float(timeout),
        'save': publish is None,
        'renew_route': True,
    }
    if relay_ports is not None:
        spec['port_start'], spec['port_end'] = int(relay_ports[0]), int(relay_ports[1])

    kwargs = dict(
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding='utf-8',
        errors='replace',
    )
    if sys.platform.startswith('win'):
        kwargs['creationflags'] = getattr(subprocess, 'CREATE_NO_WINDOW', 0)

    try:
        proc = subprocess.Popen(cmd, **kwargs)
    except OSError as exc:
        logger.debug('[Agent] failed to start Rust tofu-node attach: %s', exc)
        raise JoinError('unreachable') from None

    def _drain_stderr() -> None:
        if proc.stderr is None:
            return
        try:
            for raw in proc.stderr:
                line = raw.rstrip('\r\n')
                if line:
                    try:
                        log(line)
                    except Exception:
                        pass
        except OSError:
            pass
        finally:
            try:
                proc.stderr.close()
            except OSError:
                pass

    stderr_thread = threading.Thread(target=_drain_stderr, daemon=True)
    stderr_thread.start()
    try:
        assert proc.stdin is not None
        proc.stdin.write(json.dumps(spec))
        proc.stdin.close()
    except OSError:
        pass

    deadline = time.monotonic() + (
        node_contract()['x-pairing']['ttl_seconds'] + 15 if via_browser else max(timeout * 8, 30)
    )
    try:
        while proc.poll() is None:
            if time.monotonic() >= deadline or (stop is not None and stop.is_set()):
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=2)
                raise JoinError('browser_unavailable' if via_browser else 'unreachable')
            time.sleep(0.05)
        stdout = proc.stdout.read() if proc.stdout is not None else ''
    finally:
        if proc.stdout is not None:
            try:
                proc.stdout.close()
            except OSError:
                pass
        stderr_thread.join(timeout=2)

    try:
        payload = json.loads(stdout.strip()) if stdout.strip() else {}
    except ValueError:
        payload = {}
    if proc.returncode != 0 or not isinstance(payload, dict) or 'url' not in payload:
        code = str(payload.get('error') or 'unreachable') if isinstance(payload, dict) else 'unreachable'
        raise JoinError(code)

    record = payload
    if publish is not None:
        record = publish(record)
        if record.get('fingerprint'):
            from lib.desktop_agent.config import clear_predecessor, node_identity
            if node_identity()['node_id'] == node_id:
                clear_predecessor()
    return record


__all__ = ['JoinError', 'join']
