"""Tofu Git workspace guard — presence-aware interception of tree-destroying Git.

Pure classification, ack extraction, force-delete branch parsing, structured
diagnostics, and refusal formatting are cut over to the standalone pure-Rust
``tofu-project`` engine (``packages/tofu-project/src/git_guard.rs``). This
module retains only the enable knob, process-local legacy nonce state, and
read-only Git/presence I/O probes.
"""

from __future__ import annotations

import os
import secrets
import subprocess
import threading
import time

from lib.log import get_logger
from lib.project_mod import _rust_bridge
from lib.project_mod.command_analysis import _git_guard_classify

logger = get_logger(__name__)

# Kill switch: TOFU_GIT_GUARD=0 restores the pre-guard attended-gate behavior.
_ENABLED = os.environ.get('TOFU_GIT_GUARD', '1').strip().lower() not in (
    '0', 'false', 'no', 'off')

ACK_ENV_VAR = 'TOFU_GIT_ACK'
ACK_TTL_SEC = 90.0
_ACK_MAX_ENTRIES = 256
_DIAGNOSTIC_SEGMENTS = 16
_PROBE_TIMEOUT_SEC = 10.0

_lock = threading.Lock()
_acks: dict[tuple[str, str], tuple[float, str]] = {}


def enabled() -> bool:
    return _ENABLED


def classify(command: str) -> str | None:
    """Guard verdict for *command*; None when disabled or not classifiable."""
    if not _ENABLED:
        return None
    try:
        return _git_guard_classify(command)
    except Exception as exc:
        logger.debug('[GitGuard] classify failed, falling back to gate: %s', exc)
        return None


def automatic_receipt_eligible(command: str) -> bool:
    """Presence absence proves neither opaque code nor forced cleanup safe."""
    if not _ENABLED:
        return False
    try:
        return bool(_rust_bridge.call('git_guard_automatic_receipt_eligible', {
            'command': command or '',
            'enabled': bool(_ENABLED),
        }))
    except Exception as exc:
        logger.debug('[GitGuard] receipt parse failed, falling back to gate: %s', exc)
        return False


def extract_ack(command: str) -> str | None:
    """Return the first leading ``TOFU_GIT_ACK=<token>`` env assignment."""
    if not command or ACK_ENV_VAR not in command:
        return None
    return _rust_bridge.call('git_guard_extract_ack', {'command': command})


def _sweep_expired_locked(now: float) -> None:
    expired = [k for k, (exp, _) in _acks.items() if exp < now]
    for k in expired:
        _acks.pop(k, None)


def issue_ack(root: str, conv_id: str) -> str:
    """Mint a one-time nonce bound to (root, conv_id); 90 s TTL."""
    root = os.path.abspath(root) if root else ''
    now = time.monotonic()
    with _lock:
        _sweep_expired_locked(now)
        while len(_acks) >= _ACK_MAX_ENTRIES:
            _acks.pop(next(iter(_acks)), None)
        nonce = secrets.token_hex(3)
        while (root, nonce) in _acks:
            nonce = secrets.token_hex(3)
        _acks[(root, nonce)] = (now + ACK_TTL_SEC, conv_id or '')
    logger.info('[GitGuard] ack issued root=%s conv=%s', os.path.basename(root),
                (conv_id or '-'))
    return nonce


def consume_ack(root: str, conv_id: str, token: str) -> bool:
    """Retire legacy tokens without granting authority over active presence."""
    if not token:
        return False
    root = os.path.abspath(root) if root else ''
    with _lock:
        _acks.pop((root, token), None)
    return False


def _run_readonly_git(cwd, args):
    """Run a read-only git probe; return (exit_code, stdout) or (None, '')."""
    from lib.tools.process_environment import inherited_child_environment
    try:
        proc = subprocess.run(
            ['git', *args], cwd=cwd or None,
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, timeout=_PROBE_TIMEOUT_SEC,
            env={**inherited_child_environment(), 'GIT_OPTIONAL_LOCKS': '0'})
    except Exception as exc:
        logger.debug('[GitGuard] probe spawn failed: %s', exc)
        return None, ''
    return proc.returncode, proc.stdout.decode('utf-8', 'replace')


def branch_fully_merged(root: str, branch: str) -> bool:
    """True when ``git branch -d branch`` would succeed on mergedness grounds."""
    if not root or not branch:
        return False
    code, out = _run_readonly_git(root, ['rev-parse', '--verify', branch])
    if code != 0:
        return False
    tip = out.split('\n', 1)[0].strip()
    if not tip:
        return False
    code, _ = _run_readonly_git(
        root, ['merge-base', '--is-ancestor', tip, 'HEAD'])
    if code == 0:
        return True
    if code is None:
        return False
    code, out = _run_readonly_git(
        root, ['rev-parse', '--symbolic-full-name', '--abbrev-ref',
               f'{branch}@{{upstream}}'])
    if code != 0:
        return False
    upstream = out.split('\n', 1)[0].strip()
    if not upstream:
        return False
    code, _ = _run_readonly_git(
        root, ['merge-base', '--is-ancestor', tip, upstream])
    return code == 0


def force_delete_targets_merged(command: str, roots: list) -> bool:
    """True when every git segment is a force-delete of fully-merged branches."""
    if not roots or len(roots) != 1:
        return False
    root = roots[0]
    if not root:
        return False
    if any(os.environ.get(key) for key in (
            'GIT_DIR', 'GIT_WORK_TREE', 'GIT_COMMON_DIR', 'GIT_INDEX_FILE', 'GIT_NAMESPACE')):
        return False
    names = _rust_bridge.call('git_guard_extract_force_delete_branches', {
        'command': command or '',
    })
    if not names:
        return False
    return all(branch_fully_merged(root, name) for name in names)


def active_peers(root: str, user_id, exclude_conv: str = '') -> list[dict]:
    """Active presence peers on *root* excluding *exclude_conv*; fail-open."""
    if not root:
        return []
    try:
        owner = int(user_id)
    except (TypeError, ValueError):
        return []
    if owner < 1:
        return []
    try:
        from lib import presence
        peers = presence.snapshot(root, user_id=owner).get('peers') or []
    except Exception as exc:
        logger.debug('[GitGuard] presence probe failed (fail-open): %s', exc)
        return []
    return [p for p in peers if (p.get('convId') or '') != exclude_conv]


def command_diagnostics(command: str) -> dict:
    """Reuse the risk classifier's argv parser for numbered shell segments."""
    return _rust_bridge.call('git_guard_command_diagnostics', {
        'command': command or '',
        'enabled': bool(_ENABLED),
    })


def refusal_diagnostics(command: str) -> dict:
    """Evidence extension of the existing public rejection descriptor."""
    return _rust_bridge.call('git_guard_refusal_diagnostics', {
        'command': command or '',
        'enabled': bool(_ENABLED),
    })


def format_refusal(command: str, peers: list[dict], nonce: str,
                   roots: list[str] | None = None) -> str:
    """Build a conservative presence refusal for the EXECUTING agent."""
    return _rust_bridge.call('git_guard_format_refusal', {
        'command': command or '',
        'peers': list(peers),
        'roots': None if roots is None else [str(r or '') for r in roots],
        'enabled': bool(_ENABLED),
    })


def _reset_for_tests() -> None:
    with _lock:
        _acks.clear()


__all__ = [
    'ACK_ENV_VAR',
    'ACK_TTL_SEC',
    'active_peers',
    'automatic_receipt_eligible',
    'branch_fully_merged',
    'classify',
    'command_diagnostics',
    'refusal_diagnostics',
    'consume_ack',
    'enabled',
    'extract_ack',
    'force_delete_targets_merged',
    'format_refusal',
    'issue_ack',
]
