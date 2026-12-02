"""Conserved physical occurrence receipts shared by dispatch and its source.

ExecutionBudget alone creates the events. This reducer records each occurrence
exactly once and never refuses work for spend: Coordinator requests have no
token, model-request or tool-call ceiling. A missing provider receipt is kept
as a lower bound (usage_complete=False) and never blocks the next request.
"""
from . import _rust_bridge

# Terminal tool phases (contracts/project_dispatch_v1.schema.json
# terminalToolPhases) that record an unknown effect rather than an executor
# outcome: a continuation settled an earlier attempt's open intent, or the
# Worker acknowledged it through inspect_tool_effect. A later real outcome of
# the same occurrence still replaces either one.
INTERRUPTED_TOOL_PHASE = 'interrupted_effect_unknown'
ACKNOWLEDGED_TOOL_PHASE = 'effect_unknown_acknowledged'
UNKNOWN_TOOL_PHASES = frozenset({INTERRUPTED_TOOL_PHASE, ACKNOWLEDGED_TOOL_PHASE})


def record_model_event(attempts, event, *, live_intents=(), prior_accounts=False):
    updated = _rust_bridge.call(
        'pd_acct_record_model_event',
        {'attempts': attempts, 'event': event, 'prior_accounts': bool(prior_accounts)},
    )
    attempts[:] = updated


def model_consumption(attempts):
    """Observed tokens and whether every receipt is confirmed; never a refusal."""
    return tuple(_rust_bridge.call('pd_acct_model_consumption', {'attempts': attempts}))


def _retained():
    from .repository import CONTRACT
    return CONTRACT['delegationDefaults']['retainedSettledReceipts']


def fold_settled_models(holder):
    """Fold old terminal model receipts into a counter; ordinals stay monotonic."""
    res = _rust_bridge.call(
        'pd_acct_fold_settled_models',
        {'holder': holder, 'retained': _retained()},
    )
    if res['changed']:
        holder['modelAttempts'][:] = res['modelAttempts']
        holder['settledModelUsage'] = res['settledModelUsage']


def folded_model_event(holder, event):
    """True when an occurrence was already folded; replays are acknowledged as no-ops."""
    return _rust_bridge.call('pd_acct_folded_model_event', {'holder': holder, 'event': event})


def fold_settled_tools(holder, terminal_phases):
    res = _rust_bridge.call(
        'pd_acct_fold_settled_tools',
        {
            'holder': holder,
            'terminal_phases': list(terminal_phases),
            'retained': _retained(),
        },
    )
    if res['changed']:
        holder['toolAttempts'][:] = res['toolAttempts']
        holder['settledToolUsage'] = res['settledToolUsage']


def folded_tool_event(holder, event):
    return _rust_bridge.call('pd_acct_folded_tool_event', {'holder': holder, 'event': event})


def tool_operation_id(row):
    """The inspect_tool_effect operation ID of one immutable ledger occurrence."""
    return _rust_bridge.call('pd_acct_tool_operation_id', {'row': row})


def unsettled_tool_effect(row, terminal_phases):
    """An open occurrence of a tool whose repeat is not safe by declaration."""
    if row['phase'] in terminal_phases:
        return False
    if row['phase'] != 'intent':
        return True
    from lib.tools.registry import declared_effect_recovery
    return declared_effect_recovery(row['tool_name']) == 'reconcile'


def holder_consumption(holder):
    """Tokens, model requests and receipt completeness including folded receipts."""
    return tuple(_rust_bridge.call('pd_acct_holder_consumption', {'holder': holder}))
