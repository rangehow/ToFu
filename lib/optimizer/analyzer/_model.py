"""EvidenceBundle model and gather_evidence orchestrator."""

from __future__ import annotations

from dataclasses import asdict, dataclass, field
from datetime import datetime, timedelta, timezone

from lib.identity import PrincipalContext
from lib.log import get_logger
from lib.optimizer import analyzer as _facade

from ._audit import _collect_audit_log_evidence
from ._cache import _collect_cache_read_share_divergence
from ._domains import _collect_daily_report_snippets
from ._issues import _collect_error_log_evidence, _collect_recurring_issues
from ._logs import _collect_app_log_signals, _rcall, _safe_tail_lines
from ._metrics import _compute_post_apply_metrics
from ._signals import (
    _collect_conversation_tool_distribution, _collect_cost_outliers, _collect_scheduler_signals,
)

logger = get_logger(__name__)


@dataclass
class EvidenceBundle:
    window_hours: int = 24
    generated_at: str = ''
    tool_call_counts: dict[str, int] = field(default_factory=dict)
    tool_error_counts: dict[str, int] = field(default_factory=dict)
    top_search_domains: list[dict] = field(default_factory=list)
    irrelevant_dropped_domains: list[dict] = field(default_factory=list)
    audit_event_counts: dict[str, int] = field(default_factory=dict)
    error_log_excerpts: list[str] = field(default_factory=list)
    warn_log_excerpts: list[str] = field(default_factory=list)
    daily_report_snippets: list[dict] = field(default_factory=list)
    prior_actions: list[dict] = field(default_factory=list)
    fetch_timeout_count: int = 0
    fetch_failure_count: int = 0
    rate_limit_429_count: int = 0
    prompt_too_long_count: int = 0
    context_near_full_count: int = 0
    compaction_trigger_count: int = 0
    model_switch_events: list[dict] = field(default_factory=list)
    top_cost_conversations: list[dict] = field(default_factory=list)
    cache_read_share_divergence: list[dict] = field(default_factory=list)
    failing_scheduled_tasks: list[dict] = field(default_factory=list)
    idle_proactive_tasks: list[dict] = field(default_factory=list)
    recurring_issues: list[dict] = field(default_factory=list)
    unavailable_signals: list[str] = field(default_factory=list)

    def as_dict(self) -> dict:
        return asdict(self)


def gather_evidence(*, principal: PrincipalContext, window_hours: int = 24) -> EvidenceBundle:
    if not isinstance(principal, PrincipalContext):
        raise TypeError('optimizer evidence requires PrincipalContext')
    principal.require_scope('optimizer:maintain')
    owner_id = principal.require_owner(context='optimizer evidence')
    from runtime_guards import resolve_deployment_mode

    allow_unowned = resolve_deployment_mode() == 'personal'
    now_local = datetime.now()
    cutoff_local = now_local - timedelta(hours=window_hours)
    cutoff_utc = datetime.now(timezone.utc) - timedelta(hours=window_hours)

    app_signals = None
    if allow_unowned:
        app_lines = tuple(_safe_tail_lines(_facade.APP_LOG))
        app_signals = _collect_app_log_signals(cutoff_local, log_lines=app_lines)
        prior_actions = _compute_post_apply_metrics(
            cutoff_local, owner_user_id=owner_id, allow_unowned_observability=True, app_log_lines=app_lines,
        )
        del app_lines
    else:
        prior_actions = _compute_post_apply_metrics(
            cutoff_local, owner_user_id=owner_id, allow_unowned_observability=False, app_log_lines=(),
        )

    audit_lines = tuple(_safe_tail_lines(_facade.AUDIT_LOG_FILE))
    audit_ev = _collect_audit_log_evidence(
        cutoff_utc, owner_user_id=owner_id, allow_unowned=allow_unowned, log_lines=audit_lines,
    )
    del audit_lines

    error_excerpts, error_clusters = [], {}
    if allow_unowned:
        err_lines = tuple(_safe_tail_lines(_facade.ERROR_LOG, max_bytes=2 * 1024 * 1024))
        error_excerpts, error_clusters = _collect_error_log_evidence(cutoff_local, log_lines=err_lines)
        del err_lines
    recurring = _collect_recurring_issues(
        cutoff_local, cutoff_utc, owner_user_id=owner_id, allow_unowned=allow_unowned,
        audit_issue_clusters=audit_ev['tool_error_clusters'], error_issue_clusters=error_clusters,
    )

    unavailable, conv_signals, cache_splits = [], None, []
    try:
        conv_signals = _collect_conversation_tool_distribution(cutoff_local, owner_user_id=owner_id)
    except Exception as e:
        logger.error('[Optimizer.analyzer] conversation tool distribution unavailable: %s', e, exc_info=True)
        unavailable.append('conversation_tool_distribution')
    if allow_unowned:
        try:
            cache_splits = _collect_cache_read_share_divergence(cutoff_local)
        except Exception as e:
            logger.error('[Optimizer.analyzer] prompt-cache read-share evidence unavailable: %s', e, exc_info=True)
            unavailable.append('cache_read_share_divergence')

    bundle = EvidenceBundle(**_rcall('optimizer_finalize_evidence_bundle', {
        'window_hours': window_hours, 'generated_at': now_local.isoformat(),
        'app_signals': app_signals,
        'audit_evidence': {k: audit_ev[k] for k in ('model_switch_events', 'audit_event_counts', 'optimizer_events')},
        'error_log_excerpts': error_excerpts, 'recurring_issues': recurring,
        'sched': _collect_scheduler_signals(owner_user_id=owner_id),
        'cost': _collect_cost_outliers(owner_user_id=owner_id),
        'conv_signals': conv_signals, 'cache_read_share_divergence': cache_splits,
        'daily_report_snippets': _collect_daily_report_snippets(days=7, owner_user_id=owner_id),
        'prior_actions': prior_actions, 'unavailable_signals': unavailable,
    }))
    logger.info(
        '[Optimizer.analyzer] evidence: tools=%d errors=%d top_domains=%d '
        'prior_actions=%d audit_events=%d recurring_issues=%d',
        len(bundle.tool_call_counts), len(bundle.tool_error_counts), len(bundle.top_search_domains),
        len(bundle.prior_actions), len(bundle.audit_event_counts), len(bundle.recurring_issues),
    )
    return bundle
