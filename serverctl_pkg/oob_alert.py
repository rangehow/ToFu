"""Out-of-band outage alert: a watcher outside the Tofu application."""
from __future__ import annotations

import argparse
from contextlib import contextmanager
import dataclasses
import errno
import fcntl
import http.client
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable
import urllib.error
import urllib.parse
import urllib.request

_REAL_WHICH, _REAL_RUN = shutil.which, subprocess.run
PROBE_INTERVAL_S, ALERT_AFTER_S = 60.0, 600.0
READINESS_PROBE_DEADLINE_SECONDS, READINESS_TIMEOUT_RUN = 10.0, 3
MANAGER_STATUS_TIMEOUT_S, ROBOT_REQUEST_TIMEOUT_S = 2.0, 30.0
MANAGER_STATE_FILE = Path('data') / 'server-manager-state.json'
RESTART_IN_PROGRESS = frozenset({'started', 'retrying', 'deferred'})
DEFAULT_STATE_DIR = Path('/tmp') / f'tofu-oob-alert-{os.getuid()}'
CONSOLE_LOG, MANAGER_LOG, STATE_VERSION = 'server-console.log', 'server-manager.log', 1
_TS = r'^(?P<ts>\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}),\d{3} '
LOG_SIGNALS: tuple[tuple[str, str, re.Pattern[str]], ...] = (
    ('breaker_trip', CONSOLE_LOG, re.compile(_TS + r'CRITICAL Storage restart circuit breaker tripped: (?P<detail>.*?)\. (?:Restarts are stopped|Storage stays fenced)')),
    ('breaker_latched', CONSOLE_LOG, re.compile(_TS + r'WARNING Storage runtime remains degraded \(fenced\): (?P<detail>.*)$')),
    ('liveness_kill', CONSOLE_LOG, re.compile(_TS + r'CRITICAL (?P<detail>(?:Storage sidecar pid=\d+|Embedded Tofu-DB) failed \d+ consecutive liveness probes)')),
    ('unclean_close', MANAGER_LOG, re.compile(_TS + r'WARNING \[server_manager\] (?P<detail>explicit restart replaced an execution host that exited after an unclean close: .+? have not quiesced: .+)$')),
    ('recovery_paused', MANAGER_LOG, re.compile(_TS + r'ERROR \[server_manager\] (?P<detail>worker recovery paused after \d+ failures in \d+s)')),
    ('storage_exited', CONSOLE_LOG, re.compile(_TS + r'CRITICAL (?P<detail>Storage sidecar exited unexpectedly .*)$')),
    ('storage_spawned', CONSOLE_LOG, re.compile(_TS + r'INFO Storage sidecar spawned pid=(?P<detail>\d+) ')),
)
LATCHING_SIGNALS = frozenset({'breaker_trip', 'breaker_latched', 'recovery_paused'})
_DELIVERED = frozenset({'sent', 'unknown'})
BREAKER_LINE = (
    '{ts},000 CRITICAL Storage restart circuit breaker tripped: 6 storage crashes/failed starts '
    'within 600s (limit 5); last restart error: RuntimeError: storage sidecar closed its readiness '
    'channel before startup (exit 1). Restarts are stopped and storage stays fenced (degraded); '
    'leaving this state requires a process restart\n'
)
SCENARIOS: dict[str, tuple[list[str], dict[str, Any], list[tuple[str, int]]]] = {
    'outage-alerts-after-ten-minutes': (['ready'] + ['storage_unavailable'] * 14 + ['ready', 'ready'], {}, [('alert', 11), ('recovery', 15)]),
    'transient-outage-is-silent': (['ready'] + ['api_unanswered'] * 9 + ['ready'], {}, []),
    'degraded-probe-alerts-at-once': (['ready', 'ready', 'breaker', 'breaker', 'breaker', 'ready'], {}, [('alert', 2), ('recovery', 5)]),
    'breaker-log-line-alerts-at-once': (['ready', 'storage_unavailable', 'breaker_log', 'storage_unavailable', 'ready'], {}, [('alert', 2), ('recovery', 4)]),
    'watcher-restart-keeps-dedupe': (['storage_unavailable'] * 16 + ['ready'], {'restart_after': 13}, [('alert', 10), ('recovery', 16)]),
    'full-disk-still-alerts-once': (['breaker'] * 4 + ['ready', 'ready'], {'fail_writes': True}, [('alert', 0), ('recovery', 4)]),
    'stale-heartbeat-alerts-once-and-recovers': (['ready'] * 7, {'beats': {0: (0, 150), 5: (290, 2000)}}, [('heartbeat_alert', 3), ('heartbeat_recovery', 5)]),
    'stale-heartbeat-waits-for-the-storage-alert': (['storage_unavailable'] * 13 + ['ready'] * 5, {'beats': {0: (0, 120)}}, [('alert', 10), ('recovery', 13), ('heartbeat_alert', 16)]),
    'planned-restart-overrun-says-so-once': (['ready'] + ['planned_down'] * 2 + ['planned_starting'] * 10 + ['ready', 'ready'], {'restart': {'startedAt': -60, 'exitAt': 30}}, [('overrun', 11), ('recovery', 13)]),
    'planned-restart-inside-ten-minutes-is-silent': (['ready'] + ['planned_down'] * 2 + ['planned_starting'] * 8 + ['ready'], {'restart': {'startedAt': -60, 'exitAt': 30}}, []),
    'failed-planned-restart-alerts-at-once': (['ready', 'planned_down', 'planned_down', 'planned_paused', 'planned_paused', 'ready'], {'restart': {'startedAt': -60, 'exitAt': 30}}, [('alert', 3), ('recovery', 5)]),
    'slow-api-is-not-an-outage': (['ready'] + ['slow'] * 13 + ['ready'], {}, []),
}
_ERRORS = {'ValueError': ValueError, 'PermissionError': PermissionError, 'KeyError': KeyError,
           'FileNotFoundError': FileNotFoundError, 'OSError': OSError, 'RuntimeError': RuntimeError}
_REPO_HINT: Path | None = None
_LOOPBACK = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def _rcall(op: str, payload: dict | None = None, *, repo_hint: Path | None = None):
    try:
        from serverctl_pkg._rust_bridge import call
        return call(op, payload, sanitize=True)
    except ImportError:
        cli = _REAL_WHICH('tofu-runtime-ops-cli') or next(
            (str(c) for b in (repo_hint, _REPO_HINT, Path(__file__).resolve().parents[1]) if b
             for p in ('release', 'debug') if (c := Path(b) / 'packages/tofu-runtime-ops/target' / p / 'tofu-runtime-ops-cli').is_file() and os.access(c, os.X_OK)), None)
        if not cli:
            raise RuntimeError('Rust tofu-runtime-ops-cli binary not found')
        proc = _REAL_RUN([cli, op], input=json.dumps(payload or {}), capture_output=True, text=True, check=False)
        if proc.returncode != 0:
            try:
                err = json.loads(proc.stderr.strip().splitlines()[-1])
                raise _ERRORS.get(err.get('error_type', ''), RuntimeError)(err.get('error', proc.stderr))
            except (IndexError, ValueError):
                raise RuntimeError(proc.stderr.strip() or f'{op} failed') from None
        return json.loads(proc.stdout)


@dataclasses.dataclass(frozen=True)
class Config:
    tofu_root: Path
    api_url: str = 'http://127.0.0.1:15000'
    manager_url: str = 'http://127.0.0.1:15001'
    dx_robot: dict[str, Any] = dataclasses.field(default_factory=dict)
    wechat: dict[str, Any] = dataclasses.field(default_factory=dict)
    repair_agent: dict[str, Any] = dataclasses.field(default_factory=dict)
    recover_command: str = ''
    @property
    def logs_dir(self) -> Path:
        return self.tofu_root / 'logs'
    @property
    def vault_dir(self) -> Path:
        return self.tofu_root / 'data' / 'config'
    @classmethod
    def load(cls, state_dir: Path) -> Config:
        global _REPO_HINT
        d = _rcall('serverctl_oob_load_config', {'state_dir': str(state_dir)})
        _REPO_HINT = root = Path(d['tofu_root'])
        return cls(root, d['api_url'], d['manager_url'], dict(d['dx_robot']), dict(d['wechat']), dict(d['repair_agent']), str(d['recover_command']))


@dataclasses.dataclass(frozen=True)
class Probe:
    at: float
    available: bool
    kind: str
    detail: str
    latched: str = ''
    restart: dict[str, Any] = dataclasses.field(default_factory=dict)
    latency: float | None = None
    timeouts: int = 0
    since: float = 0.0
    @classmethod
    def _from(cls, d: dict[str, Any]) -> Probe:
        return cls(float(d['at']), bool(d['available']), str(d['kind']), str(d['detail']), str(d.get('latched') or ''),
                   dict(d.get('restart') or {}), d.get('latency'), int(d.get('timeouts') or 0), float(d.get('since') or 0.0))


@dataclasses.dataclass(frozen=True)
class Signal:
    kind: str
    at: float
    detail: str


def http_get_json(url: str, timeout: float) -> tuple[int | None, Any, str]:
    try:
        with _LOOPBACK.open(url, timeout=timeout) as r:
            status, raw = r.status, r.read()
    except urllib.error.HTTPError as e:
        status = e.code
        try:
            raw = e.read()
        except (OSError, http.client.HTTPException):
            raw = b''
    except (OSError, ValueError, http.client.HTTPException) as e:
        reason = getattr(e, 'reason', e)
        return None, None, f'{type(reason).__name__}: {reason}'
    try:
        return status, json.loads(raw.decode('utf-8')), ''
    except ValueError:
        return status, None, 'unparsable body'


def _manager_state(tofu_root: Path) -> tuple[float, dict[str, Any]]:
    path = tofu_root / MANAGER_STATE_FILE

    def read_once() -> tuple[float, dict[str, Any]]:
        try:
            with path.open(encoding='utf-8') as s:
                w, st = os.fstat(s.fileno()).st_mtime, json.loads(s.read())
        except FileNotFoundError:
            raise
        except (OSError, ValueError):
            return 0.0, {}
        return (w, st) if isinstance(st, dict) else (0.0, {})

    try:
        return read_once()
    except FileNotFoundError:
        pass
    try:
        fd = os.open(f'{path}.lock', os.O_RDWR)
    except OSError:
        return 0.0, {}
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_SH)
        except OSError:
            pass
        return read_once()
    except FileNotFoundError:
        return 0.0, {}
    finally:
        os.close(fd)


def planned_restart(tofu_root: Path) -> dict[str, Any]:
    return _rcall('serverctl_oob_planned_restart', {'state': _manager_state(tofu_root)[1]}, repo_hint=tofu_root)


def probe(config: Config, *, now: Callable[[], float] = time.time,
          http: Callable[[str, float], tuple[int | None, Any, str]] = http_get_json,
          restart: Callable[[Path], dict[str, Any]] = planned_restart, previous: dict[str, Any] | None = None) -> Probe:
    at, began = now(), time.monotonic()
    status, body, error = http(config.api_url + '/api/ready', READINESS_PROBE_DEADLINE_SECONDS)
    req = {'at': at, 'latency': round(time.monotonic() - began, 3), 'status': status, 'body': body, 'error': error, 'previous': previous}
    res = _rcall('serverctl_oob_probe_classify', req, repo_hint=config.tofu_root)
    if res.get('need_manager'):
        q = urllib.parse.urlencode({'projectPath': str(config.tofu_root), 'probe': '0'})
        ms, mb, me = http(f'{config.manager_url}/status?{q}', MANAGER_STATUS_TIMEOUT_S)
        mv = _rcall('serverctl_oob_manager_view', {'status': ms, 'body': mb, 'error': me}, repo_hint=config.tofu_root)
        req.update(manager_detail=mv['detail'], manager_latched=mv['latched'], restart=restart(config.tofu_root))
        res = _rcall('serverctl_oob_probe_classify', req, repo_hint=config.tofu_root)
    elif not res['probe']['available']:
        req['restart'] = restart(config.tofu_root)
        res = _rcall('serverctl_oob_probe_classify', req, repo_hint=config.tofu_root)
    return Probe._from(res['probe'])


def tail_signals(logs_dir: Path, offsets: dict[str, dict[str, int]]) -> list[Signal]:
    res = _rcall('serverctl_oob_tail_signals', {'logs_dir': str(logs_dir), 'offsets': offsets})
    offsets.clear()
    offsets.update(res['offsets'])
    return [Signal(s['kind'], float(s['at']), s['detail']) for s in res['signals']]


_iso = lambda ts: str(_rcall('serverctl_oob_iso_and_day', {'ts': float(ts)})['iso'])
_clock = lambda ts: str(_rcall('serverctl_oob_format_text', {'kind': 'clock', 'ts': float(ts)}))
_duration = lambda s: str(_rcall('serverctl_oob_format_text', {'kind': 'duration', 'seconds': float(s)}))
action_line = lambda c: str(_rcall('serverctl_oob_format_text', {'kind': 'action_line', 'recover_command': c.recover_command}, repo_hint=c.tofu_root))
alert_text = lambda inc, obs, act: str(_rcall('serverctl_oob_format_text', {'kind': 'alert', 'incident': inc, 'observed_at': obs.at, 'observed_kind': obs.kind, 'action': act}))
recovery_text = lambda inc, at: str(_rcall('serverctl_oob_format_text', {'kind': 'recovery', 'incident': inc, 'at': at}))
overrun_text = lambda inc, obs: str(_rcall('serverctl_oob_format_text', {'kind': 'overrun', 'incident': inc, 'observed_at': obs.at}))
test_text = lambda c, now: str(_rcall('serverctl_oob_format_text', {'kind': 'test', 'recover_command': c.recover_command, 'now': now}, repo_hint=c.tofu_root))
trip_alert_text = lambda at, act: str(_rcall('serverctl_oob_format_text', {'kind': 'trip', 'at': at, 'action': act}))
heartbeat_alert_text = lambda b: str(_rcall('serverctl_oob_format_text', {'kind': 'heartbeat_alert', 'beat': b}))
heartbeat_recovery_text = lambda b: str(_rcall('serverctl_oob_format_text', {'kind': 'heartbeat_recovery', 'beat': b}))
incident_records = lambda state: _rcall('serverctl_oob_incident_records', {'state': state})
storage_engine_alive = lambda pid: bool(_rcall('serverctl_oob_storage_engine_alive', {'pid': int(pid)}))
read_heartbeats = lambda d: list(_rcall('serverctl_oob_read_heartbeats', {'logs_dir': str(d)}))
load_state = lambda d: _rcall('serverctl_oob_load_state', {'state_dir': str(d)})
save_state = lambda d, st: _rcall('serverctl_oob_save_state', {'state_dir': str(d), 'state': st})
_private_dir = lambda p: _rcall('serverctl_oob_private_dir', {'path': str(p), 'uid': os.getuid()})
_append = lambda p, rec: _rcall('serverctl_oob_append_jsonl', {'path': str(p), 'record': rec})
_write_json = lambda p, rec: _rcall('serverctl_oob_write_json', {'path': str(p), 'record': rec})
_source_digest = lambda: str(_rcall('serverctl_oob_source_digest', {'path': str(Path(__file__).resolve())}))


def step(state: dict[str, Any], observed: Probe, signals: list[Signal], *, action: str = '') -> list[dict[str, Any]]:
    res = _rcall('serverctl_oob_step', {'state': state, 'observed': dataclasses.asdict(observed),
                                        'signals': [dataclasses.asdict(s) for s in signals], 'action': action})
    state.clear()
    state.update(res['state'])
    return list(res['due'])


def heartbeat_step(state: dict[str, Any], beats: list[dict[str, Any]], now: float, *, outage_open: bool) -> list[dict[str, Any]]:
    res = _rcall('serverctl_oob_heartbeat_step', {'state': state, 'beats': beats, 'now': float(now), 'outage_open': bool(outage_open)})
    state.clear()
    state.update(res['state'])
    return list(res['due'])


def record_delivery(state: dict[str, Any], delivery: dict[str, Any], outcome: str, detail: str, at: float) -> bool:
    res = _rcall('serverctl_oob_record_delivery', {'state': state, 'delivery': delivery, 'outcome': outcome, 'detail': detail, 'at': float(at)})
    state.clear()
    state.update(res['state'])
    return bool(res['changed'])


def read_vault_entry(vault_dir: Path, name: str) -> str | None:
    from cryptography.fernet import Fernet
    key = (vault_dir / '.credentials_vault.key').read_bytes().strip()
    row = (json.loads((vault_dir / 'credentials_vault.json').read_text(encoding='utf-8')).get('entries') or {}).get(name) or {}
    return Fernet(key).decrypt(row['ct'].encode('ascii')).decode('utf-8') if row.get('ct') else None


def urllib_transport(method: str, url: str, headers: dict[str, str], body: bytes) -> tuple[int, bytes]:
    try:
        with urllib.request.urlopen(urllib.request.Request(url, data=body, headers=headers, method=method), timeout=ROBOT_REQUEST_TIMEOUT_S) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()


class NoSender:
    name = 'none'
    send = lambda self, text: ('disabled', 'no delivery path is enabled in config.json')
    preflight = lambda self: (False, 'no delivery path is enabled in config.json')


class DryRunSender:
    name = 'dry-run'
    def __init__(self) -> None:
        self.sent: list[str] = []
    def send(self, text: str) -> tuple[str, str]:
        self.sent.append(text)
        return 'sent', 'dry run: recorded, not sent'


class DxRobotSender:
    name = 'dx-robot'

    def __init__(self, config: Config, *, transport=urllib_transport, secret: Callable[[], str] | None = None):
        s = config.dx_robot
        self.client_id, self.gid, self._credential = str(s['clientId']), str(s['gid']), str(s['credentialName'])
        self._vault_dir, self._tofu_root, self._transport = config.vault_dir, config.tofu_root, transport
        self._secret = secret or self._vault_secret
        self._robot, self._send_url, self.last_send_response = None, '', None

    def _vault_secret(self) -> str:
        if not (val := read_vault_entry(self._vault_dir, self._credential)):
            raise LookupError(f'vault entry {self._credential} is empty')
        return val

    def _module(self):
        if str(self._tofu_root) not in sys.path:
            sys.path.insert(0, str(self._tofu_root))
        from lib.channels.adapters import require_channel_adapter
        return require_channel_adapter('dx').robot

    def send(self, text: str) -> tuple[str, str]:
        try:
            robot = self._module()
        except Exception as e:
            return 'not_sent', f'{type(e).__name__}: {e}'
        if self._robot is None:
            self._robot = robot.DxRobot(self.client_id, self._secret, transport=self._observed_transport)
            self._send_url = robot.API_BASE + robot.SEND_GROUP_PATH
        self.last_send_response, posted = None, []
        try:
            for msg in robot.text_messages(text):
                posted.append(self._robot.post_group(self.gid, msg))
        except robot.RobotOutcomeUnknown as e:
            return 'unknown', f'{e.code}: {e}; {self.last_send_response}'
        except robot.ChannelError as e:
            return ('unknown', f'{len(posted)} part(s) sent, then {e.code}: {e}') if posted else ('not_sent', f'{e.code}: {e}; {self.last_send_response}')
        except Exception as e:
            return ('unknown', f'{len(posted)} part(s) sent, then {type(e).__name__}') if posted else ('not_sent', f'{type(e).__name__}: {e}')
        return 'sent', f'gid {self.gid} message {",".join(posted)}; {self.last_send_response}'

    def preflight(self) -> tuple[bool, str]:
        try:
            robot, tail = self._module(), self._secret()[-4:]
            robot.DxRobot(self.client_id, self._secret, transport=self._transport).check_credentials()
        except Exception as e:
            return False, f'{getattr(e, "code", type(e).__name__)}: {e}'
        return True, f'robot {self.client_id}: token minted with secret …{tail}; group {self.gid}'

    def _observed_transport(self, method: str, url: str, headers: dict[str, str], body: bytes) -> tuple[int, bytes]:
        status, raw = self._transport(method, url, headers, body)
        if url == self._send_url:
            self.last_send_response = f'HTTP {status} {raw.decode("utf-8", "replace")}'
        return status, raw


class WeChatSender:
    name = 'wechat'

    def __init__(self, config: Config, *, transport=urllib_transport):
        s = config.wechat
        self._token_entry, self._reply_entry = str(s['credentialName']), str(s['replyEntry'])
        self._api_base = str(s.get('apiBase') or '').rstrip('/')
        self._vault_dir, self._tofu_root, self._transport = config.vault_dir, config.tofu_root, transport

    def _protocol(self):
        if str(self._tofu_root) not in sys.path:
            sys.path.insert(0, str(self._tofu_root))
        from lib.channels.model import WECHAT
        from lib.channels.wechat import protocol
        return protocol, WECHAT

    def send(self, text: str) -> tuple[str, str]:
        try:
            protocol, facts = self._protocol()
            token = read_vault_entry(self._vault_dir, self._token_entry)
            reply = json.loads(read_vault_entry(self._vault_dir, self._reply_entry) or '{}')
        except Exception as e:
            return 'not_sent', f'{type(e).__name__}: {e}'
        prep = _rcall('serverctl_oob_wechat_prepare_request', {
            'token': token or '', 'reply': reply, 'text': text,
            'api_base': self._api_base or facts['apiBase'], 'base_info': protocol.base_info()}, repo_hint=self._tofu_root)
        if not prep['ok']:
            return 'not_sent', prep['error']
        try:
            status, raw = self._transport('POST', prep['url'], {'Content-Type': 'application/json', **protocol.bot_headers(token)}, prep['body_json'].encode('utf-8'))
        except urllib.error.URLError as e:
            return 'not_sent', f'iLink unreachable: {type(e.reason).__name__}'
        except Exception as e:
            return 'unknown', f'iLink sendmessage got no answer: {type(e).__name__}'
        parsed = _rcall('serverctl_oob_wechat_parse_response', {'status': status, 'raw': raw.decode('utf-8', 'replace') if raw else ''}, repo_hint=self._tofu_root)
        if not parsed['status_ok']:
            return 'not_sent', parsed['http_error']
        if (refusal := protocol.send_refusal(parsed['code'], parsed['detail'])) is not None:
            rcpt, raw_err = refusal
            hint = ('; the chat context expired: the owner must message ClawBot to renew it (no QR re-login)' if rcpt == 'context_expired'
                    else '; the bot session expired: the owner must scan a new login code' if rcpt == 'auth_failed' else '')
            return 'not_sent', raw_err + hint
        return 'sent', f'微信 message {parsed["message_id"]}'

    def preflight(self) -> tuple[bool, str]:
        try:
            token = read_vault_entry(self._vault_dir, self._token_entry)
            reply = json.loads(read_vault_entry(self._vault_dir, self._reply_entry) or '{}')
        except Exception as e:
            return False, f'{type(e).__name__}: {e}'
        if not token or not reply.get('contextToken'):
            return False, 'no 微信 bot token or command-chat reply context in the vault'
        return True, f'token …{token[-4:]} and reply context present (expiry unknowable without a send)'


class ChainSender:
    def __init__(self, senders: list):
        self.senders, self.name = senders, '+'.join(s.name for s in senders)
    def send(self, text: str) -> tuple[str, str]:
        details = []
        for s in self.senders:
            out, det = s.send(text)
            details.append(f'{s.name}: {det}')
            if out in _DELIVERED:
                return out, '; '.join(details)
        return 'not_sent', '; '.join(details)
    def preflight(self) -> tuple[bool, str]:
        res = [(s.name, *s.preflight()) for s in self.senders]
        return any(ok for _, ok, _ in res), '; '.join(f'{n}: {d}' for n, _, d in res)


def configured_sender(config: Config):
    senders = ([DxRobotSender(config)] if config.dx_robot.get('enabled') is True else []) + ([WeChatSender(config)] if config.wechat.get('enabled') is True else [])
    return NoSender() if not senders else (senders[0] if len(senders) == 1 else ChainSender(senders))


@contextmanager
def _alert_lock(state_dir: Path):
    h = None
    try:
        h = (state_dir / 'alert.lock').open('a')
        fcntl.flock(h.fileno(), fcntl.LOCK_EX)
    except OSError:
        h = None
    try:
        yield
    finally:
        if h is not None:
            h.close()


class Watcher:
    def __init__(self, config: Config, state_dir: Path, *, sender=None, clock: Callable[[], float] = time.time,
                 probe_fn: Callable[[], Probe] | None = None, fail_writes: bool = False,
                 engine_alive: Callable[[int], bool] = storage_engine_alive):
        self.config, self.state_dir = config, state_dir
        _private_dir(state_dir)
        self.sender = configured_sender(config) if sender is None else sender
        self.clock, self.fail_writes, self.engine_alive = clock, fail_writes, engine_alive
        self.probe_fn = probe_fn or (lambda: probe(config, now=clock, previous=self.state.get('lastProbe')))
        self.repairs, self.relay, self.repair_unavailable = None, None, ''
        if config.repair_agent.get('enabled'):
            if str(config.tofu_root) not in sys.path:
                sys.path.insert(0, str(config.tofu_root))
            try:
                from serverctl_pkg.oob_relay import MemoryKeySource, Relay, RevealKeySource, VaultKeySource
                from serverctl_pkg.oob_repair import RepairConfig, Repairs
                def _cred():
                    if s := RevealKeySource(config.api_url).get():
                        return s
                    try:
                        return VaultKeySource(config.vault_dir, read_entry=read_vault_entry).get()
                    except FileNotFoundError:
                        return None
                self.relay = None if config.repair_agent.get('runner') == 'direct' else Relay(MemoryKeySource(_cred), socket_path=state_dir / 'relay.sock')
                self.repairs = Repairs(RepairConfig.from_mapping(config.repair_agent, relay_socket=self.relay.socket_path if self.relay else None), state_dir, config.tofu_root)
            except Exception as err:  # noqa: BLE001
                self.repair_unavailable = f'{type(err).__name__}: {err}'
        self.relay_started, self.dry_run, self.state = False, False, load_state(state_dir)

    def start_relay(self) -> str:
        if self.relay is None:
            return ''
        try:
            self.relay.start()
            hint = self.relay.key_hint()
        except Exception as err:  # noqa: BLE001
            self.close()
            self.relay = self.repairs = None
            self.event('repair_unavailable', reason=f'relay not ready: {type(err).__name__}: {err}')
            return ''
        self.relay_started = True
        if hint:
            self.event('repair_relay_ready', keyHint=hint, socket=str(self.relay.socket_path))
        else:
            self.event('repair_unavailable', reason='no model credential: the audited reveal failed and the vault entry repair.model is empty; incidents are alert-only')
        return hint

    def close(self) -> None:
        if self.relay is not None:
            self.relay.close()

    def event(self, name: str, **fields: Any) -> None:
        try:
            if self.fail_writes:
                raise OSError(errno.ENOSPC, os.strerror(errno.ENOSPC), 'events.jsonl')
            _append(self.state_dir / 'events.jsonl', {'at': _iso(self.clock()), 'event': name, **fields})
        except OSError as err:
            f = self.state.setdefault('writeFailures', {'count': 0})
            f.update(count=f['count'] + 1, last=f'events.jsonl: {type(err).__name__}: {err}', at=self.clock())

    def tick(self) -> list[dict[str, Any]]:
        signals = tail_signals(self.config.logs_dir, self.state.setdefault('offsets', {}))
        observed = self.probe_fn()
        plan = _rcall('serverctl_oob_watcher_tick_plan', {
            'logs_dir': str(self.config.logs_dir), 'state': self.state, 'observed': dataclasses.asdict(observed),
            'signals': [dataclasses.asdict(s) for s in signals], 'action': action_line(self.config),
        }, repo_hint=self.config.tofu_root)
        self.state, due = plan['state'], list(plan['due'])
        for ev in plan['events']:
            name = ev.pop('event')
            self.event(name, **ev)
        if plan['refresh_relay'] and self.relay_started:
            try:
                self.relay.reset()
                self.relay.key_source.get()
            except Exception as err:  # noqa: BLE001
                self.event('repair_unavailable', reason=f'credential refresh failed: {type(err).__name__}: {err}')
        open_keys = {plan['incident_id']}
        if self.repairs is not None and (self.relay is None or (self.relay_started and bool(self.relay.key_source.get()))):
            for uc in plan['unclean']:
                open_keys.add(uc['key'])
                if self.repairs.start(uc['key'], {'trigger': 'unclean_close', 'signal': uc['signal']}) is not None:
                    self.event('repair_started', key=uc['key'], reason='unclean close', detail=uc['signal']['detail'])
            if plan['want_outage_repair']:
                inc = self.state['incident']
                attempt = inc.get('attempt')
                if attempt and self.engine_alive(attempt['pid']):
                    if inc.get('repairHeld') != attempt['pid']:
                        inc['repairHeld'] = attempt['pid']
                        self.event('repair_held_recovering', incident=inc['id'], pid=attempt['pid'], since=_iso(attempt['at']))
                elif self.repairs.start(inc['id'], {'trigger': 'outage', 'incident': inc, 'probe': dataclasses.asdict(observed)}) is not None:
                    for item in due:
                        if item['role'] == 'alert':
                            item['text'] = str(_rcall('serverctl_oob_format_text', {'kind': 'with_repair_clause', 'text': item['text']}))
            for esc in self.repairs.escalations():
                open_keys.add(esc['fingerprint'])
                self.repairs.start(esc['fingerprint'], {'trigger': 'escalation', 'escalation': esc})
            for out in self.repairs.poll(open_keys):
                self.event('repair_session_ended', key=out['key'], status=out['status'], reason=out['reason'], directory=out.get('directory'))
        outcomes = []
        with _alert_lock(self.state_dir):
            for delivery in due:
                covered = _rcall('serverctl_oob_covered_by_trip', {'state_dir': str(self.state_dir), 'opened_at': float(self.state['incident']['openedAt'])}) if delivery['role'] == 'alert' else {}
                outcome, detail = ((covered['outcome'], f'the breaker-trip notification of {_iso(covered["at"])}') if covered else self.sender.send(delivery['text']))
                if record_delivery(self.state, delivery, outcome, detail, observed.at):
                    self.event(f'{delivery["role"]}_{outcome}', incident=delivery['incident'], path='trip-notify' if covered else self.sender.name, detail=detail, text=delivery['text'])
                outcomes.append({**delivery, 'outcome': outcome, 'detail': detail})
            self.state = _rcall('serverctl_oob_watcher_finalize', {
                'state_dir': str(self.state_dir), 'logs_dir': str(self.config.logs_dir), 'dry_run': self.dry_run,
                'fail_writes': self.fail_writes, 'clock_now': float(self.clock()), 'observed': dataclasses.asdict(observed), 'state': self.state,
            }, repo_hint=self.config.tofu_root)
        return outcomes

    def run(self, stop: threading.Event) -> None:
        next_at = time.monotonic()
        while not stop.is_set():
            try:
                self.tick()
            except Exception as err:
                self.event('tick_failed', error=f'{type(err).__name__}: {err}')
            next_at = max(next_at + PROBE_INTERVAL_S, time.monotonic())
            stop.wait(max(0.0, next_at - time.monotonic()))


def injected_probe(kind: str, at: float, restart: dict[str, Any] | None = None) -> Probe:
    return Probe._from(_rcall('serverctl_oob_injected_probe', {'kind': kind, 'at': float(at), 'restart': restart}))


class FakeClock:
    def __init__(self, start: float):
        self.now = start
    def __call__(self) -> float:
        return self.now


def run_scenario(timeline: list[str], *, root: Path, start: float, restart_after: int | None = None,
                 beats: dict[int, tuple[float, float]] | None = None, fail_writes: bool = False,
                 restart: dict[str, float] | None = None) -> list[dict[str, Any]]:
    planned, logs = {k: start + off for k, off in (restart or {}).items()}, root / 'tofu' / 'logs'
    logs.mkdir(parents=True, exist_ok=True)
    console = logs / CONSOLE_LOG
    console.write_text('2026-11-12 05:59:00,000 INFO scratch console log\n', encoding='utf-8')
    clock, sender, config, cur = FakeClock(start), DryRunSender(), Config(tofu_root=root / 'tofu'), {'kind': timeline[0]}
    scripted = lambda: injected_probe(cur['kind'], clock(), planned)
    watcher = Watcher(config, root / 'state', sender=sender, clock=clock, probe_fn=scripted, fail_writes=fail_writes)
    delivered = []
    for minute, kind in enumerate(timeline):
        cur['kind'] = kind
        if restart_after is not None and minute == restart_after:
            watcher = Watcher(config, root / 'state', sender=sender, clock=clock, probe_fn=scripted)
        if minute in (beats or {}):
            ba, sa = beats[minute]
            _write_json(logs / 'watchdog-heartbeat-1.json', {'version': 1, 'owner': 1, 'at': start + ba, 'schedule': '7,37 * * * *', 'enabled': True, 'staleAfter': start + sa})
        if kind == 'breaker_log':
            with console.open('a', encoding='utf-8') as s:
                s.write(BREAKER_LINE.format(ts=_rcall('serverctl_oob_format_text', {'kind': 'ymdhms', 'ts': clock() - 5})))
        delivered.extend({**i, 'minute': minute} for i in watcher.tick() if i['outcome'] == 'sent')
        clock.now += PROBE_INTERVAL_S
    return delivered


def simulate(names: list[str]) -> int:
    if unknown := sorted(set(names) - set(SCENARIOS)):
        print(f'unknown scenario(s): {", ".join(unknown)}; known: {", ".join(SCENARIOS)}', file=sys.stderr)
        return 2
    failures, start = 0, time.mktime(time.strptime('2026-11-12 06:00:00', '%Y-%m-%d %H:%M:%S'))
    for name, (tl, opts, exp) in SCENARIOS.items():
        if names and name not in names:
            continue
        with tempfile.TemporaryDirectory(prefix='oob-alert-simulate-') as root:
            delivered = run_scenario(tl, root=Path(root), start=start, **opts)
        got = [(i['role'], i['minute']) for i in delivered]
        failures += got != exp
        print(f'{"PASS" if got == exp else "FAIL"} {name}: deliveries {got} (expected {exp})')
        for item in delivered:
            print('  ' + item['text'].replace('\n', '\n  '))
    return 1 if failures else 0


def _read_pid(state_dir: Path) -> int | None:
    try:
        return int((state_dir / 'watcher.pid').read_text().strip())
    except (OSError, ValueError):
        return None


def command_start(state_dir: Path) -> int:
    _private_dir(state_dir)
    rfd, wfd = os.pipe()
    with (state_dir / 'watcher.out').open('ab') as out:
        child = subprocess.Popen([sys.executable, '-I', str(Path(__file__).resolve()), '--state-dir', str(state_dir), 'run', '--ready-fd', str(wfd)],
                                 stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT, pass_fds=(wfd,), start_new_session=True, cwd='/')
    os.close(wfd)
    with os.fdopen(rfd, 'rb') as ready:
        digest = ready.read().decode('ascii', 'replace').strip()
    if not digest:
        reason = _rcall('serverctl_oob_start_extract_error', {'out_path': str(state_dir / 'watcher.out')})
        print(f'watcher did not start (exit {child.wait()}): {reason}', file=sys.stderr)
        return 1
    print(f'watcher started: pid {child.pid}, source sha256 {digest}')
    return 0


def command_run(config: Config, state_dir: Path, *, ready_fd: int | None = None) -> int:
    _private_dir(state_dir)
    lock = (state_dir / 'watcher.lock').open('a')
    try:
        fcntl.flock(lock.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        print(f'another watcher holds {state_dir / "watcher.lock"} (pid {_read_pid(state_dir)})', file=sys.stderr)
        return 1
    stop = threading.Event()
    for num in (signal.SIGTERM, signal.SIGINT):
        signal.signal(num, lambda *_: stop.set())
    watcher = Watcher(config, state_dir)
    try:
        (state_dir / 'watcher.pid').write_text(f'{os.getpid()}\n')
    except OSError as err:
        print(f'watcher.pid not written ({err}); running as pid {os.getpid()}', file=sys.stderr)
    digest = _source_digest()
    watcher.event('watcher_started', pid=os.getpid(), sender=watcher.sender.name, source=str(Path(__file__).resolve()), sha256=digest)
    if watcher.repair_unavailable:
        watcher.event('repair_unavailable', reason=watcher.repair_unavailable)
    if ready_fd is not None:
        try:
            os.write(ready_fd, digest.encode('ascii'))
        except OSError:
            pass
        finally:
            os.close(ready_fd)
    try:
        watcher.start_relay()
        watcher.run(stop)
    finally:
        watcher.close()
        watcher.event('watcher_stopped', pid=os.getpid())
        if _read_pid(state_dir) == os.getpid():
            (state_dir / 'watcher.pid').unlink(missing_ok=True)
    return 0


def command_stop(state_dir: Path) -> int:
    pid = _read_pid(state_dir)
    is_w = lambda p: bool(_rcall('serverctl_oob_is_watcher', {'pid': int(p), 'state_dir': str(state_dir)}))
    if pid is None or not is_w(pid):
        print('watcher is not running')
        return 0
    os.kill(pid, signal.SIGTERM)
    deadline = time.monotonic() + 10.0
    while time.monotonic() < deadline and is_w(pid):
        time.sleep(0.2)
    alive = is_w(pid)
    print(f'watcher pid {pid} {"is still stopping" if alive else "stopped"}')
    return 1 if alive else 0


def command_status(state_dir: Path) -> int:
    try:
        sender = configured_sender(Config.load(state_dir)).name
    except (OSError, KeyError, ValueError) as err:
        sender = f'config unreadable ({type(err).__name__})'
    rep = _rcall('serverctl_oob_status_report', {'state_dir': str(state_dir), 'sender': sender, 'source_digest': _source_digest()})
    for line in rep['lines']:
        print(line)
    return int(rep['returncode'])


def command_test_message(config: Config, state_dir: Path) -> int:
    sender = configured_sender(config)
    if isinstance(sender, NoSender):
        print('refused: no delivery path is enabled in config.json', file=sys.stderr)
        return 1
    if not _rcall('serverctl_oob_test_message_record', {'state_dir': str(state_dir), 'phase': 'claim'}, repo_hint=config.tofu_root)['claimed']:
        print('refused: the test message was already attempted (test-message.json)', file=sys.stderr)
        return 1
    text = test_text(config, time.time())
    outcome, detail = sender.send(text)
    res = _rcall('serverctl_oob_test_message_record', {
        'state_dir': str(state_dir), 'phase': 'record', 'at': time.time(),
        'outcome': outcome, 'sender_name': sender.name, 'detail': detail, 'text': text,
    }, repo_hint=config.tofu_root)
    print(res['output'])
    return int(res['returncode'])


def notify_trip(reason: str, *, data_dir: Path, state_dir: Path = DEFAULT_STATE_DIR) -> bool:
    if not (state_dir / 'config.json').is_file():
        return False
    try:
        child = subprocess.Popen([sys.executable, '-I', str(Path(__file__).resolve()), '--state-dir', str(state_dir), 'notify',
                                  '--data-dir', str(data_dir), '--reason', reason],
                                 stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, close_fds=True, start_new_session=True)
    except OSError:
        return False
    threading.Thread(target=child.wait, name='oob-alert-notify-reaper', daemon=True).start()
    return True


def command_notify(config: Config, state_dir: Path, *, reason: str, data_dir: Path) -> int:
    at = time.time()
    with _alert_lock(state_dir):
        chk = _rcall('serverctl_oob_command_notify_record', {
            'phase': 'check', 'state_dir': str(state_dir), 'data_dir': str(data_dir), 'tofu_root': str(config.tofu_root),
            'at': at, 'reason': reason, 'recover_command': config.recover_command}, repo_hint=config.tofu_root)
        if chk['action'] != 'send':
            return 0
        sender = configured_sender(config)
        outcome, detail = sender.send(chk['text'])
        _rcall('serverctl_oob_command_notify_record', {
            'phase': 'record', 'state_dir': str(state_dir), 'at': at, 'reason': reason,
            'outcome': outcome, 'sender_name': sender.name, 'detail': detail, 'text': chk['text']}, repo_hint=config.tofu_root)
    return 0


def command_preflight(config: Config) -> int:
    passed, detail = configured_sender(config).preflight()
    print(f'preflight {"PASS" if passed else "FAIL"}: {detail}')
    return 0 if passed else 1


def command_once(config: Config, *, inject: str | None, fail_writes: bool = False) -> int:
    with tempfile.TemporaryDirectory(prefix='oob-alert-once-') as scratch:
        watcher = Watcher(config, Path(scratch), sender=DryRunSender(),
                          probe_fn=(lambda: injected_probe(inject, time.time())) if inject else None, fail_writes=fail_writes)
        has_repairs = watcher.repairs is not None
        watcher.repairs, watcher.dry_run = None, True
        outcomes = watcher.tick()
        for line in _rcall('serverctl_oob_command_once_format', {
            'repair_unavailable': watcher.repair_unavailable, 'has_repairs': has_repairs,
            'fail_writes': fail_writes, 'state': watcher.state, 'outcomes': outcomes}, repo_hint=config.tofu_root):
            print(line)
    return 0


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description='Out-of-band Tofu outage alert watcher')
    p.add_argument('--state-dir', type=Path, default=DEFAULT_STATE_DIR)
    sub = p.add_subparsers(dest='command', required=True)
    sub.add_parser('run').add_argument('--ready-fd', type=int, help=argparse.SUPPRESS)
    sub.add_parser('start')
    once = sub.add_parser('once')
    once.add_argument('--inject', choices=('storage_unavailable', 'breaker', 'api_unanswered', 'ready'))
    once.add_argument('--fail-writes', action='store_true')
    for cmd in ('preflight', 'status', 'stop', 'test-message'):
        sub.add_parser(cmd)
    sub.add_parser('simulate').add_argument('names', nargs='*')
    ntf = sub.add_parser('notify')
    ntf.add_argument('--reason', required=True)
    ntf.add_argument('--data-dir', type=Path, required=True)
    a = p.parse_args(argv)
    sd = a.state_dir.expanduser().resolve()
    if a.command == 'simulate':
        return simulate(a.names)
    if a.command in ('status', 'stop', 'start'):
        return {'status': command_status, 'stop': command_stop, 'start': command_start}[a.command](sd)
    cfg = Config.load(sd)
    return {'run': lambda: command_run(cfg, sd, ready_fd=a.ready_fd), 'test-message': lambda: command_test_message(cfg, sd),
            'notify': lambda: command_notify(cfg, sd, reason=a.reason, data_dir=a.data_dir),
            'preflight': lambda: command_preflight(cfg), 'once': lambda: command_once(cfg, inject=a.inject, fail_writes=a.fail_writes)}[a.command]()


if __name__ == '__main__':
    sys.exit(main())
