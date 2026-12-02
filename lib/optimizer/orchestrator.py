"""End-to-end Daily Optimizer pipeline orchestrator."""

from __future__ import annotations

from datetime import datetime

from lib.identity import PrincipalContext
from lib.log import audit_log, get_logger, log_context

from . import analyzer, applier, proposer

logger = get_logger(__name__)


def run_once(
    *, principal: PrincipalContext, dry_run: bool = False,
    llm_override=None, window_hours: int = 24,
) -> dict:
    """Run revert -> gather_evidence -> propose -> apply_proposal once."""
    if not isinstance(principal, PrincipalContext):
        raise TypeError('optimizer run requires PrincipalContext')
    principal.require_scope('optimizer:maintain')
    owner_user_id = principal.require_owner(context='optimizer run')

    started = datetime.now().isoformat()
    logger.info('[Optimizer] run_once starting dry_run=%s', dry_run)
    try:
        reverts = applier.revert_expired_actions(owner_user_id=owner_user_id)
    except Exception as e:
        logger.error('[Optimizer] revert_expired_actions crashed: %s', e, exc_info=True)
        reverts = []

    with log_context('Optimizer.gather_evidence', logger=logger):
        try:
            evidence = analyzer.gather_evidence(principal=principal, window_hours=window_hours)
        except Exception as e:
            logger.error('[Optimizer] gather_evidence crashed: %s', e, exc_info=True)
            evidence = analyzer.EvidenceBundle(window_hours=window_hours, generated_at=started)

    try:
        proposals = proposer.propose(evidence, llm_override=llm_override)
    except Exception as e:
        logger.error('[Optimizer] proposer.propose crashed: %s', e, exc_info=True)
        proposals = []

    outcomes: list[dict] = []
    for prop in proposals:
        try:
            outcomes.append(applier.apply_proposal(prop, owner_user_id=owner_user_id, dry_run=dry_run))
        except Exception as e:
            logger.error('[Optimizer] apply_proposal crashed: %s', e, exc_info=True)
            outcomes.append({'_crashed': True, 'title': prop.get('title', ''), 'error': str(e)[:200]})

    from lib.knowledge._rust_bridge import call as _rust_call
    finalized = _rust_call('optimizer_finalize_run_summary', {
        'started_at': started, 'finished_at': datetime.now().isoformat(), 'dry_run': bool(dry_run),
        'reverts': reverts, 'evidence': evidence.as_dict(), 'proposals': proposals, 'outcomes': outcomes,
    })
    audit_kwargs = finalized['audit_kwargs']
    audit_log('optimizer_run_complete', user_id=owner_user_id, **audit_kwargs)
    logger.info(
        '[Optimizer] run_once done: proposals=%d applied=%d pending=%d rejected=%d reverts=%d',
        audit_kwargs['proposals_produced'], audit_kwargs['applied'],
        audit_kwargs['pending_review'], audit_kwargs['rejected'], audit_kwargs['reverts'],
    )
    return finalized['summary']
