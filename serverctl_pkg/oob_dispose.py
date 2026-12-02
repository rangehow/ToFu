"""Out-of-band repair dispose executor (SELF-REPAIR O5)."""
from __future__ import annotations

from pathlib import Path
from typing import Any

from serverctl_pkg._rust_bridge import call as _rust_call

FORBIDDEN_PREFIXES = (
    'serverctl_pkg/oob_alert.py', 'serverctl_pkg/oob_repair.py', 'serverctl_pkg/oob_relay.py',
    'serverctl_pkg/oob_runtime.py', 'serverctl_pkg/oob_dispose.py',
    'lib/router/', 'docs/ROUTER.md', 'lib/session_control/', 'lib/turn_initiation',
)


def _write_outcome(session_dir: Path | None, outcome: dict[str, Any]) -> dict[str, Any]:
    return _rust_call(
        'serverctl_oob_dispose_write_outcome',
        {'session_dir': str(session_dir) if session_dir is not None else '', 'outcome': outcome},
        sanitize=True,
    )


def execute(proposal: dict[str, Any], *, ports, session_dir: Path | None = None) -> dict[str, Any]:
    """Execute one proposal through the deterministic gate sequence."""
    verdict = _rust_call(
        'serverctl_oob_dispose_validate_proposal', {'proposal': proposal}, sanitize=True
    )
    if verdict['action'] == 'storage_recover':
        status, detail = ports.recover()
        return _write_outcome(session_dir, {'status': 'executed' if status == 0 else 'failed', 'detail': detail})
    if verdict['action'] == 'reject':
        return _write_outcome(session_dir, {'status': 'rejected', 'reason': verdict['reason']})

    workspace = Path(proposal.get('workspace') or '.')
    status, detail = ports.run_spec(workspace, base=True)
    if status == 0:
        return _write_outcome(session_dir, {'status': 'rejected', 'reason': 'the new spec does not fail on the base'})
    status, detail = ports.run_spec(workspace, base=False)
    if status != 0:
        return _write_outcome(session_dir, {'status': 'rejected', 'reason': f'the new spec still fails on the fix: {detail}'})
    status, detail = ports.run_tests(workspace)
    if status != 0:
        return _write_outcome(session_dir, {'status': 'rejected', 'reason': f'focused tests failed: {detail}'})
    review_verdict = ports.review(workspace)
    if str(review_verdict).lower() not in ('approve', 'approved'):
        return _write_outcome(session_dir, {'status': 'rejected', 'reason': f'independent review: {review_verdict}'})
    status, detail = ports.land(workspace)
    if status != 0:
        return _write_outcome(session_dir, {'status': 'rejected', 'reason': f'publication failed: {detail}'})
    status, detail = ports.restart()
    if status != 0:
        _, revert_detail = ports.revert(workspace)
        return _write_outcome(
            session_dir,
            {'status': 'rolled_back', 'reason': f'restart failed: {detail}', 'revert': revert_detail},
        )
    if not ports.symptom_clear():
        _, revert_detail = ports.revert(workspace)
        _, restart_detail = ports.restart()
        return _write_outcome(
            session_dir,
            {'status': 'rolled_back', 'reason': 'the incident signal did not clear',
             'revert': revert_detail, 'restart': restart_detail},
        )
    return _write_outcome(session_dir, {'status': 'published', 'detail': 'fix landed, restarted, incident cleared'})


__all__ = ['FORBIDDEN_PREFIXES', 'execute']
