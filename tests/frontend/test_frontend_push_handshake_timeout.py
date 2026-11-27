"""A push WebSocket that never opens must be retired and retried.

WHY
---
A client-side forwarder (an IDE port forward after a VPN drop/sleep, or any
proxy that accepts local TCP while its tunnel carries no bytes) leaves the
browser's WebSocket stuck in ``CONNECTING``: ``onopen``, ``onerror`` and
``onclose`` never fire. ``push.js`` starts its ping watchdog only from
``onopen``, so no timer existed at all before this fix — the channel stayed
down forever and the network badge showed "重连中" with no recovery path.

THE FIX
-------
``connect()`` now arms a handshake deadline with the module's existing liveness
ceiling (``PING_TIMEOUT_MAX_MS``, the same bound already used for inbound
silence). On expiry it retires the unopened socket, publishes the honest
``handshake`` down reason (the badge tooltip says the handshake may be denied
by a proxy), and schedules the normal reconnect. ``onopen`` clears the
deadline, so a healthy connection is never force-closed.

CHECKS (drive the REAL shipped push.js under node)
--------------------------------------------------
(A) A socket stuck in CONNECTING has a handshake deadline armed.
(B) Firing the deadline closes the socket and publishes reason=handshake.
(C) The close schedules a reconnect; the replacement opens normally.
(D) A successful open clears the deadline (no late force-close).

DOUBLE-NEUTER: remove the deadline arm on a COPY of the source → (A)+(B) fail.
Runs the REAL shipped JS under node; skips cleanly when node isn't installed.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import tempfile

import pytest

from tests._runtime_sections import runtime_sections_dir

pytestmark = pytest.mark.unit

HERE = os.path.dirname(os.path.abspath(__file__))
JS_DIR = runtime_sections_dir()


def _node_available() -> bool:
    return bool(shutil.which('node'))


# The harness reads push.js from argv[2] so a neutered COPY can be swapped in.
_HARNESS = r"""
const fs = require('fs');
global.window = global;
global.location = { protocol: 'http:', host: 'localhost' };
global.apiUrl = (p) => p;
global.console = { ...console, info() {}, warn() {}, debug() {} };
Math.random = () => 0.5;

// ── Controllable clock + captured timers (no real waiting). ──
let _clock = 1_000_000;
Date.now = () => _clock;
let _nextTimer = 1;
const _timers = new Map();
global.setTimeout = (fn, ms) => {
  const id = _nextTimer++;
  _timers.set(id, { fn, ms });
  return id;
};
global.clearTimeout = (id) => { _timers.delete(id); };
global.setInterval = () => { const id = _nextTimer++; return id; };
global.clearInterval = () => {};

// ── A blackholed socket: TCP accepted, nothing ever opens or closes. ──
const _sockets = [];
class FakeWS {
  static OPEN = 1; static CONNECTING = 0; static CLOSING = 2; static CLOSED = 3;
  constructor(url, protocols) {
    this.url = url;
    this.protocols = protocols;
    this.readyState = FakeWS.CONNECTING;
    this.closed = false;
    _sockets.push(this);
  }
  send() {}
  close() { this.closed = true; this.readyState = FakeWS.CLOSED; }
}
global.WebSocket = FakeWS;

global.document = {
  getElementById: (id) => (id === 'tofu-boot-config'
    ? { textContent: JSON.stringify({ entry: 'main', pushOriginProof: '0123abcd' }) }
    : null),
  addEventListener: () => {},
};

eval(fs.readFileSync(process.argv[2], 'utf8'));

const out = [];
function check(name, cond, detail) {
  out.push((cond ? 'PASS ' : 'FAIL ') + name + (cond ? '' : ' ' + JSON.stringify(detail)));
}
const readings = [];
pushOnLatency((r) => readings.push(r));
const last = () => readings[readings.length - 1];
const current = () => _sockets[_sockets.length - 1];
const take = (ms) => {
  for (const [id, timer] of _timers) {
    if (timer.ms === ms) { _timers.delete(id); return timer.fn; }
  }
  return null;
};
const nextRetry = () => {
  for (const timer of _timers.values()) {
    if (timer.ms > 0 && timer.ms <= 30_000) return timer;
  }
  return null;
};

pushConnect();
check('socket_is_stuck_connecting',
  !!current() && current().readyState === FakeWS.CONNECTING
  && last().connected === false, last());

// (A) The unopened socket must be bounded even though no event ever fires.
const fireDeadline = take(30_000);
check('handshake_deadline_armed', typeof fireDeadline === 'function');
if (fireDeadline) fireDeadline();

// (B) The stuck socket is retired with an honest reason.
check('stuck_socket_closed', !!current() && current().closed === true);
check('handshake_reason_published',
  last().connected === false && last().downReason === 'handshake', last());

// (C) Recovery is scheduled without relying on a close event.
const retry = nextRetry();
check('retry_scheduled', !!retry);
if (retry) retry.fn();
check('replacement_built', _sockets.length >= 2);

// (D) A real open clears the deadline, so it cannot close a healthy socket.
const deadlineId = [..._timers.entries()]
  .find(([, timer]) => timer.ms === 30_000)?.[0];
check('replacement_has_deadline', deadlineId != null);
if (current()) current().onopen();
check('replacement_connected', last().connected === true, last());
check('deadline_cleared_on_open', deadlineId != null && !_timers.has(deadlineId));

console.log(out.join('\n'));
"""


def _run_harness(push_js_path: str) -> subprocess.CompletedProcess:
    # A unique scratch dir keeps parallel workers (and repeated runs) from
    # removing each other's harness while node is still loading it.
    with tempfile.TemporaryDirectory(prefix='tofu-push-handshake-') as scratch:
        harness = os.path.join(scratch, 'harness.js')
        with open(harness, 'w') as f:
            f.write(_HARNESS)
        return subprocess.run(
            ['node', harness, push_js_path],
            capture_output=True, text=True, timeout=60,
        )


@pytest.mark.skipif(not _node_available(), reason='node not installed')
def test_unopened_socket_is_retired_and_retried():
    push_js = os.path.join(JS_DIR, 'push.js')
    proc = _run_harness(push_js)
    output = proc.stdout.strip()
    assert proc.returncode == 0, f'node failed: {proc.stderr}\n{output}'
    fails = [ln for ln in output.splitlines() if ln.startswith('FAIL')]
    assert not fails, 'push.js handshake recovery failures:\n' + output
    assert output.count('PASS') >= 8, f'expected >=8 PASS lines, got:\n{output}'


@pytest.mark.skipif(not _node_available(), reason='node not installed')
def test_handshake_deadline_double_neuter(tmp_path):
    """Removing the deadline arm must leave the stuck socket open and unretried."""
    push_js = os.path.join(JS_DIR, 'push.js')
    with open(push_js, encoding='utf-8') as f:
        src = f.read()

    needle = (
        '    _connectTimer = setTimeout('
        '() => _fireConnectTimeout(socket), PING_TIMEOUT_MAX_MS);\n')
    assert needle in src, 'handshake deadline drifted — update the neuter target'
    neutered = src.replace(needle, '    /* neutered: no handshake deadline */\n')
    assert neutered != src

    copy = tmp_path / 'push.js'
    copy.write_text(neutered, encoding='utf-8')
    proc = _run_harness(str(copy))
    output = proc.stdout.strip()
    assert proc.returncode == 0, f'node failed: {proc.stderr}\n{output}'
    assert 'FAIL handshake_deadline_armed' in output, output
    assert 'FAIL stuck_socket_closed' in output, output
