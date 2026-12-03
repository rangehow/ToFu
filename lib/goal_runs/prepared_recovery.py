"""Join reserved invocation identities to atomic native consumption witnesses (pure-Rust)."""

from lib.billing import _rust_bridge
from lib.orchestration.execution_journal import JournalRecovery, RecoveryRefused
from lib.orchestration.invocation_recovery import completion_binding


def join_consumed_preparations(events, journal):
    try:
        res = _rust_bridge.call(
            'goal_prepared_join_consumed',
            {
                'events': list(events),
                'pending_agents': journal.pending_agents,
                'prepared_agents': journal.prepared_agents,
            },
            strict=False,
        )
        witnesses = res['witnesses']
        for actor in witnesses.values():
            if completion_binding(actor['preparation']) is None:
                raise RecoveryRefused('Goal consumed preparation evidence is invalid')
        return (
            JournalRecovery(
                journal.records,
                res['pending_agents'],
                journal.parent_run_id,
                journal.prepared_agents,
            ),
            witnesses,
        )
    except RecoveryRefused:
        raise
    except Exception as exc:
        raise RecoveryRefused('Goal consumed preparation evidence is invalid') from exc
