"""Node link lifecycle: the desktop launcher and the headless CLI; no UI or server imports.

A node keeps one outbound bridge loop ("link") per server it joined, plus an
optional local link to the packaged app's own server. ``start``/``stop``/
``restart`` own one poll worker per link state; :class:`NodeLinks` owns the set
of links in Python, while :class:`RustNodeLinks` supervises the compiled Rust
``tofu-node`` binary over the same config and status contract
(contracts/desktop_node_v1.schema.json).
"""
import os
import re
import subprocess
import sys
import threading


def _lock(state):
    return state.setdefault('_connection_lock', threading.RLock())


def resume(url, secret, log, candidates=(), persist=None):
    if url:
        try:
            from lib.desktop_agent._pair import resume_attachment
            return resume_attachment(url, secret, log=log, candidates=candidates,
                                     persist=persist)
        except Exception as exc:
            log('Attachment resume probe skipped: %s' % exc)
    return url, secret


def ensure_relay(state, log):
    """Create at most one browser relay per link. Local links never call this.

    Each relay admits only its own link's origins, so a signed-in page finds
    exactly the relay of the server it belongs to.
    """
    with _lock(state):
        if state.get('browser_relay') is not None:
            return
        try:
            from lib.desktop_agent._browser_relay import BrowserRelay

            def urls():
                return [state.get('url') or ''] + list(state.get('candidates') or [])

            relay = BrowserRelay(urls, log=log)
            if relay.start():
                state['browser_relay'] = relay
        except Exception as exc:
            log('Browser relay unavailable: %s' % exc)


def start(state, perms, log, *, remote=True, on_revoked=None):
    with _lock(state):
        thread = state.get('thread')
        if thread and thread.is_alive():
            return False
        url, secret = state.get('url') or '', state.get('secret') or ''
        if not url:
            state['last_status'] = {'state': 'unconfigured'}
            state['enabled'] = False
            return False
        from lib.desktop_agent import run_agent
        stop_event = threading.Event()
        state['stop'] = stop_event
        state['error'] = None

        def on_status(status):
            state['last_status'] = status
            log('Link status (%s): %s' % (state.get('label') or url, status))
            # Tofu itself refused this node for good: its credential was
            # revoked (or the node removed), or the Home saw an identity
            # conflict. Retrying cannot succeed; stop the link and let the
            # owner join again.
            refused = {'auth': 'revoked', 'conflict': 'conflict'}.get(status.get('state'))
            if remote and refused:
                stop_event.set()
                state['revoked'] = refused
                # A second live process of this very node was refused: the
                # config it shares with the surviving process stays active.
                if on_revoked is not None and status.get('reason') != 'duplicate_boot':
                    try:
                        on_revoked(state)
                    except Exception as exc:
                        log('Could not record refused link: %s' % exc)

        def route_repair():
            current = state.get('url') or ''
            credential = state.get('secret') or ''
            new_url, new_secret = resume(
                current, credential, log, candidates=state.get('candidates') or (),
                persist=state.get('persist_route'))
            if stop_event.is_set():
                return None
            if new_url and (new_url, new_secret) != (current, credential):
                routes = [current, *(state.get('candidates') or [])]
                state['candidates'] = list(dict.fromkeys(
                    route for route in routes if route != new_url))
                state['url'], state['secret'] = new_url, new_secret
                state['server_url'] = new_url
                return new_url, new_secret
            return None

        def loop():
            try:
                run_agent(url, perms, poll_interval=1.0,
                          bridge_secret=secret, stop_event=stop_event,
                          on_status=on_status,
                          route_repair=route_repair if remote else None,
                          browser_relay=state.get('browser_relay') if remote else None,
                          stop_on_refusal=remote)
            except Exception as exc:
                state['error'] = str(exc)
                on_status({'state': 'error', 'detail': str(exc)})
                log('Agent loop crashed: %s' % exc)
            finally:
                state['enabled'] = False

        thread = threading.Thread(target=loop, daemon=True, name='tofu-desktop-agent')
        state['thread'] = thread
        state['enabled'] = True
        thread.start()
        return True


def stop(state, log, *, close_relay=True):
    """Bounded join; retain a live worker handle rather than spawn a duplicate."""
    with _lock(state):
        event = state.get('stop')
        if event is not None:
            event.set()
        state['enabled'] = False
        thread = state.get('thread')
        if thread and thread.is_alive() and thread is not threading.current_thread():
            thread.join(timeout=5)
        if close_relay:
            relay = state.pop('browser_relay', None)
            if relay is not None:
                relay.close()
        stopped = not thread or not thread.is_alive()
        if not stopped:
            log('Agent is still stopping; refusing a second polling worker')
        return stopped


def restart(state, perms, log):
    with _lock(state):
        if stop(state, log, close_relay=False):
            return start(state, perms, log)
        return False


LOCAL_LINK = 'local'


class NodeLinks:
    """All links of this node: the local server and every joined server.

    ``perms`` is the one live permission dict every link shares; tray toggles
    mutate it in place and each poll re-declares it to its server.
    """

    def __init__(self, perms, log):
        self.perms = perms
        self.log = log
        self._lock = threading.RLock()
        self._links = {}
        self.running = False

    def _start_attachment(self, record):
        from lib.desktop_agent.config import update_attachment
        att_id = record['id']
        state = {'url': record['url'], 'secret': record['secret'],
                 'server_url': record['url'],
                 'label': record.get('label') or record['url'],
                 'candidates': list(record.get('candidates') or []),
                 'attachment_id': att_id,
                 'persist_route': lambda url: update_attachment(
                     att_id, expected_secret=record['secret'], url=url)}
        self._links[att_id] = state
        ensure_relay(state, self.log)
        start(state, self.perms, self.log, remote=True,
              on_revoked=lambda s: update_attachment(
                  att_id, expected_secret=record['secret'], state=s['revoked']))

    def start(self, local=None):
        """Start the local link (``(url, secret)``) and every active attachment."""
        from lib.desktop_agent.config import attachments
        with self._lock:
            self.running = True
            for link_id, state in list(self._links.items()):
                event = state.get('stop')
                thread = state.get('thread')
                if event is not None and event.is_set() and not (thread and thread.is_alive()):
                    stop(state, self.log)
                    del self._links[link_id]
            if local is not None and LOCAL_LINK not in self._links:
                url, secret = local
                state = {'url': url, 'secret': secret, 'server_url': url,
                         'label': url}
                self._links[LOCAL_LINK] = state
                start(state, self.perms, self.log, remote=False)
            for record in attachments():
                if (record.get('state', 'active') == 'active'
                        and record['id'] not in self._links):
                    self._start_attachment(record)

    def stop(self):
        with self._lock:
            self.running = False
            stopped = True
            for link_id, state in list(self._links.items()):
                if stop(state, self.log):
                    del self._links[link_id]
                else:
                    stopped = False
            return stopped

    def join(self, text, *, node_id, name='', stop=None, kind='computer'):
        """Redeem one pairing input and, if the node is running, link at once."""
        from lib.desktop_agent.attachments import join
        from lib.desktop_agent.links import stop as stop_link
        from lib.desktop_agent.config import save_attachment

        def publish(record):
            with self._lock:
                record = save_attachment(record, renew_route=True)
                old = self._links.get(record['id'])
                if old is not None:
                    if not stop_link(old, self.log):
                        return record
                    del self._links[record['id']]
                if self.running:
                    self._start_attachment(record)
                return record

        return join(text, node_id=node_id, name=name, log=self.log, stop=stop,
                    kind=kind, publish=publish)

    def leave(self, attachment_id):
        from lib.desktop_agent.config import remove_attachment
        with self._lock:
            state = self._links.get(attachment_id)
            if state is not None and stop(state, self.log):
                del self._links[attachment_id]
            return remove_attachment(attachment_id)

    def statuses(self):
        """One row per joined server (and the local link while running)."""
        from lib.desktop_agent.config import attachments
        with self._lock:
            links = dict(self._links)
        rows = []
        local = links.get(LOCAL_LINK)
        if local is not None:
            rows.append({'id': LOCAL_LINK, 'label': local['label'], 'local': True,
                         'state': 'active', 'enabled': bool(local.get('enabled')),
                         'last_status': local.get('last_status') or {}})
        for record in attachments():
            state = links.get(record['id']) or {}
            refused = state.get('revoked') or (
                record.get('state') if record.get('state') in ('revoked', 'conflict') else None)
            rows.append({'id': record['id'],
                         'label': record.get('label') or record['url'],
                         'url': state.get('url') or record['url'], 'local': False,
                         'state': refused or 'active',
                         'fingerprint': record.get('fingerprint') or '',
                         'enabled': bool(state.get('enabled')),
                         'last_status': state.get('last_status') or {}})
        return rows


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

    Presents the same lifecycle surface as :class:`NodeLinks` so the desktop
    launcher can run the Rust node by default while keeping its tray, role
    window, join dialog, and diagnostics unchanged. The local server capability
    is passed exclusively via the child process's ``TOFU_DESKTOP_AGENT_TOKEN``
    environment (never into ``os.environ``), and ``tofu-node`` removes it from
    its own environment before spawning any worker or command.
    """

    def __init__(self, binary, perms, log):
        from lib.desktop_wire.node_protocol import node_binary
        resolved = node_binary(binary)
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

        if self._proc is not None:
            if self._proc.poll() is None:
                return True
            self._proc = None

        args = permission_flags(self.perms)
        env = os.environ.copy()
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
                    kind=kind, publish=publish)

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
