"""Node link lifecycle supervisor for the compiled Rust ``tofu-node`` binary.

No UI or server imports. :class:`RustNodeLinks` supervises one compiled Rust
``tofu-node`` child process over the shared config and status contract
(``contracts/desktop_node_v1.schema.json``) for ``desktop/launcher.py``.
"""
from __future__ import annotations

import re
import subprocess
import sys
import threading

LOCAL_LINK = 'local'

_RUST_STATUS_RE = re.compile(r'Link status \((.+?)\): (.+)$')
_RUST_QUOTED_RE = re.compile(r'"((?:[^"\\]|\\.)*)"')


def _parse_rust_status_line(line: str) -> tuple[str, dict] | None:
    """Parse one ``tofu-node`` ``Link status (<label>): <Status>`` log line."""
    match = _RUST_STATUS_RE.search(line)
    if not match:
        return None
    label = match.group(1).strip()
    raw = match.group(2).strip()
    if raw.startswith('Ok'):
        via_browser = 'via_browser: true' in raw
        return label, {'state': 'ok', 'transport': 'browser' if via_browser else 'direct'}
    if raw.startswith('Pending('):
        quoted = _RUST_QUOTED_RE.search(raw)
        return label, {'state': 'pending', 'fingerprint': quoted.group(1) if quoted else ''}
    if raw == 'Auth':
        return label, {'state': 'auth'}
    if raw == 'Proxy':
        return label, {'state': 'proxy'}
    if raw.startswith('Conflict'):
        quoted = _RUST_QUOTED_RE.search(raw)
        return label, {'state': 'conflict', 'reason': quoted.group(1) if quoted else ''}
    if raw.startswith('Http(') and raw.endswith(')'):
        try:
            code = int(raw[5:-1].strip())
        except ValueError:
            code = 0
        return label, {'state': 'http', 'code': code}
    if raw == 'Unreachable':
        return label, {'state': 'unreachable'}
    return label, {'state': 'error', 'detail': raw[:120]}


class RustNodeLinks:
    """All links of this node, backed by one compiled Rust ``tofu-node`` child.

    Drives the desktop launcher's tray, role window, join dialog, and
    diagnostics over the compiled Rust node binary. The local server capability
    is passed exclusively via the child process's ``TOFU_DESKTOP_AGENT_TOKEN``
    environment (never into ``os.environ``), and ``tofu-node`` removes it from
    its own environment before spawning any worker or command.
    """

    def __init__(self, binary, perms, log):
        from lib.desktop_wire.node_protocol import RustNodeBinaryError, node_binary
        resolved = node_binary(binary)
        if resolved is None:
            raise RustNodeBinaryError(
                'Rust tofu-node binary not found; build packages/tofu-node '
                'or place tofu-node on PATH.'
            )
        self.binary = resolved
        self.perms = perms
        self.log = log
        self._lock = threading.RLock()
        self._proc = None
        self._reader = None
        self._local = None
        self._statuses = {}
        self.running = False

    def _active_attachments(self):
        from lib.desktop_agent.config import attachments
        return [
            record for record in attachments()
            if record.get('state', 'active') == 'active'
        ]

    def _drain_output(self, proc) -> None:
        stream = getattr(proc, 'stdout', None)
        if stream is None:
            return
        try:
            for raw in stream:
                line = raw.rstrip('\r\n')
                if not line:
                    continue
                parsed = _parse_rust_status_line(line)
                if parsed is not None:
                    label, status = parsed
                    with self._lock:
                        if self._proc is proc:
                            self._statuses[label] = status
                try:
                    self.log(line)
                except Exception:
                    pass
        except OSError:
            pass
        finally:
            try:
                stream.close()
            except OSError:
                pass

    def _spawn_locked(self) -> bool:
        from lib.desktop_wire.node_protocol import node_command, permission_flags
        from lib.tools.process_environment import inherited_child_environment

        if self._proc is not None:
            if self._proc.poll() is None:
                return True
            self._proc = None

        args = permission_flags(self.perms)
        env = inherited_child_environment()
        if self._local is not None:
            local_url, local_secret = self._local
            args.extend(['--local-server', local_url])
            env['TOFU_DESKTOP_AGENT_TOKEN'] = local_secret
        elif not self._active_attachments():
            return False

        cmd = node_command(*args, binary=self.binary)
        kwargs = dict(
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            env=env,
            text=True,
            encoding='utf-8',
            errors='replace',
            bufsize=1,
        )
        if sys.platform.startswith('win'):
            kwargs['creationflags'] = getattr(subprocess, 'CREATE_NO_WINDOW', 0)

        proc = subprocess.Popen(cmd, **kwargs)
        self._proc = proc
        self._statuses.clear()
        reader = threading.Thread(
            target=self._drain_output,
            args=(proc,),
            daemon=True,
            name='tofu-node-log-drain',
        )
        self._reader = reader
        reader.start()
        return True

    def _stop_locked(self, timeout: float = 5.0) -> bool:
        proc = self._proc
        self._proc = None
        self._statuses.clear()
        if proc is None:
            return True
        if proc.poll() is None:
            try:
                proc.terminate()
                proc.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                try:
                    proc.kill()
                    proc.wait(timeout=2.0)
                except Exception:
                    pass
            except OSError:
                pass
        return proc.poll() is not None

    def start(self, local=None):
        """Start the Rust node process for ``local`` and every active attachment."""
        with self._lock:
            self.running = True
            if local is not None:
                self._local = local
            return self._spawn_locked()

    def stop(self):
        with self._lock:
            self.running = False
            return self._stop_locked()

    def sync_permissions(self) -> bool:
        """Restart the running Rust node child so updated permission flags take effect."""
        with self._lock:
            if not self.running:
                return False
            self._stop_locked()
            return self._spawn_locked()

    def join(self, text, *, node_id, name='', stop=None, kind='computer'):
        """Redeem one pairing input, persist it, and reload the Rust node if running."""
        from lib.desktop_agent.attachments import join
        from lib.desktop_agent.config import save_attachment

        def publish(record):
            with self._lock:
                record = save_attachment(record, renew_route=True)
                if self.running:
                    self._stop_locked()
                    self._spawn_locked()
                return record

        return join(text, node_id=node_id, name=name, log=self.log, stop=stop,
                    kind=kind, publish=publish, binary=self.binary)

    def leave(self, attachment_id):
        from lib.desktop_agent.config import remove_attachment
        with self._lock:
            removed = remove_attachment(attachment_id)
            if self.running:
                self._stop_locked()
                self._spawn_locked()
            return removed

    def statuses(self):
        """One row per joined server (and the local link while running)."""
        from lib.desktop_agent.config import attachments
        with self._lock:
            alive = self._proc is not None and self._proc.poll() is None
            local = self._local
            live_statuses = dict(self._statuses)
        rows = []
        if local is not None and (self.running or alive):
            local_url = local[0]
            rows.append({
                'id': LOCAL_LINK,
                'label': local_url,
                'local': True,
                'state': 'active',
                'enabled': alive,
                'last_status': dict(live_statuses.get(local_url) or {}),
            })
        for record in attachments():
            label = record.get('label') or record['url']
            status = dict(live_statuses.get(label) or live_statuses.get(record['url']) or {})
            saved_refused = (
                record.get('state')
                if record.get('state') in ('revoked', 'conflict') else None
            )
            live_refused = (
                'revoked' if status.get('state') == 'auth'
                else 'conflict' if status.get('state') == 'conflict'
                else None
            )
            refused = live_refused or saved_refused
            rows.append({
                'id': record['id'],
                'label': label,
                'url': record['url'],
                'local': False,
                'state': refused or 'active',
                'fingerprint': record.get('fingerprint') or '',
                'enabled': alive and not refused,
                'last_status': status,
            })
        return rows
