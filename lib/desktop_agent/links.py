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

_STATUS_RE = re.compile(r'Link status \((.+?)\): (.+)$')
_QUOTED_RE = re.compile(r'"((?:[^"\\]|\\.)*)"')


def _parse_rust_status_line(line: str) -> tuple[str, dict] | None:
    """Parse one ``tofu-node`` ``Link status (<label>): <Status>`` log line."""
    match = _STATUS_RE.search(line)
    if not match:
        return None
    label, raw = match.group(1).strip(), match.group(2).strip()
    if raw.startswith('Ok'):
        return label, {'state': 'ok', 'transport': 'browser' if 'via_browser: true' in raw else 'direct'}
    if raw.startswith('Pending('):
        m = _QUOTED_RE.search(raw)
        return label, {'state': 'pending', 'fingerprint': m.group(1) if m else ''}
    if raw in ('Auth', 'Proxy', 'Unreachable'):
        return label, {'state': raw.lower()}
    if raw.startswith('Conflict'):
        m = _QUOTED_RE.search(raw)
        return label, {'state': 'conflict', 'reason': m.group(1) if m else ''}
    if raw.startswith('Http(') and raw.endswith(')'):
        try:
            code = int(raw[5:-1].strip())
        except ValueError:
            code = 0
        return label, {'state': 'http', 'code': code}
    return label, {'state': 'error', 'detail': raw[:120]}


def parse_join_input(text: str, *, binary=None) -> dict:
    """Parse a pairing link or connect line via Rust ``tofu-node links parse``."""
    from lib.desktop_agent.host_identity import _run_node_json
    return _run_node_json('links', 'parse', text, '--json', binary=binary, error_cls=ValueError)


class RustNodeLinks:
    """All links of this node, backed by one compiled Rust ``tofu-node`` child."""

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
        self._local = None
        self._statuses: dict[str, dict] = {}
        self.running = False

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
                    with self._lock:
                        if self._proc is proc:
                            self._statuses[parsed[0]] = parsed[1]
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
        from lib.desktop_agent.config import attachments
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
        elif not any(r.get('state', 'active') == 'active' for r in attachments()):
            return False

        kwargs: dict = dict(
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            env=env, text=True, encoding='utf-8', errors='replace', bufsize=1,
        )
        if sys.platform.startswith('win'):
            kwargs['creationflags'] = getattr(subprocess, 'CREATE_NO_WINDOW', 0)

        proc = subprocess.Popen(node_command(*args, binary=self.binary), **kwargs)
        self._proc = proc
        self._statuses.clear()
        threading.Thread(
            target=self._drain_output, args=(proc,), daemon=True, name='tofu-node-log-drain',
        ).start()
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
        with self._lock:
            if not self.running:
                return False
            self._stop_locked()
            return self._spawn_locked()

    def join(self, text, *, node_id, name='', stop=None, kind='computer'):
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
        """Build status rows via Rust ``tofu-node links status-rows``."""
        from lib.desktop_agent.host_identity import _run_node_json
        with self._lock:
            alive = self._proc is not None and self._proc.poll() is None
            local_url = self._local[0] if self._local is not None else None
            live_statuses = dict(self._statuses)
            running = self.running
        return list(
            _run_node_json(
                'links', 'status-rows', '--stdin', '--json',
                stdin_obj={
                    'local_url': local_url,
                    'running': running,
                    'alive': alive,
                    'live_statuses': live_statuses,
                },
                binary=self.binary,
            ).get('rows') or []
        )
