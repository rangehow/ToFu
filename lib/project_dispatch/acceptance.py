"""Acceptance checks of delegated work: numbered requirements and per-check verdicts.

A request's ``acceptance`` is immutable with its brief (the same authority). The
Worker reads it as a numbered list (``worker_section``); a Coordinator review
judges each check by its 1-based number (``judged``): an accept judges every
check and none may be unmet, while rework and reject may judge some or none.
Views derive ``counts``, in which a check without a recorded verdict is unknown,
never met. Decision: docs/PROJECT_COORDINATION.md, "Acceptance checks".
Entry points: ``own_checks`` (delegation), ``worker_section`` (Worker input),
``judged`` (review), ``counts`` (views and receipts). Depends only on the
dispatch error type; it reads and writes no storage.
"""
from __future__ import annotations

from . import _rust_bridge
from .repository import ProjectDispatchError


class AcceptanceRefused(ProjectDispatchError):
    """Checks or verdicts that cannot be recorded as given; nothing was written."""
    execution_started = False

    def __init__(self, code, message, details, recovery):
        super().__init__(message)
        self.code, self.details, self.recovery = code, details, recovery


def own_checks(arguments):
    """A delegation's own checks, trimmed; checks equal after trimming are refused."""
    return _rust_bridge.call('pd_acc_own_checks', {'arguments': dict(arguments)})


def worker_section(checks):
    """The Worker input's numbered checks; empty for work without checks."""
    return _rust_bridge.call('pd_acc_worker_section', {'checks': list(checks or ())})


def judged(checks, decision, results):
    """The review's verdicts in check order, or a typed refusal before anything is recorded."""
    return _rust_bridge.call(
        'pd_acc_judged',
        {
            'checks': list(checks or ()),
            'decision': decision,
            'results': [dict(item) for item in results or ()],
        },
    )


def counts(checks, results):
    """Verdicts over every check; a check without a recorded verdict is unknown, never met."""
    return _rust_bridge.call(
        'pd_acc_counts',
        {'checks_len': len(checks or ()), 'results': [dict(item) for item in results or ()]},
    )
