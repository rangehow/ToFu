"""Facade package for optimizer evidence gathering and post-apply metrics."""

from __future__ import annotations

from lib.log import APP_LOG, AUDIT_LOG_FILE, ERROR_LOG, get_logger  # noqa: F401

from .. import storage  # noqa: F401  (re-exported; monkeypatched by tests)

logger = get_logger(__name__)

from ._audit import (  # noqa: E402,F401
    _audit_ts_aware, _collect_audit_events, _collect_audit_secondary, _parse_audit_line,
)
from ._cache import _collect_cache_read_share_divergence  # noqa: E402,F401
from ._domains import (  # noqa: E402,F401
    _URL_DOMAIN_RE, _collect_daily_report_snippets,
    _count_irrelevant_dropped_for_domain, _domain_of,
)
from ._issues import (  # noqa: E402,F401
    _ERROR_SIGNATURES, _classify_error_signature,
    _collect_error_log_excerpts, _collect_recurring_issues,
)
from ._logs import (  # noqa: E402,F401
    _APP_LOG_TS_RE, _collect_app_log_signals, _parse_app_log_ts, _safe_tail_lines,
)
from ._metrics import _compute_post_apply_metrics  # noqa: E402,F401
from ._model import EvidenceBundle, gather_evidence  # noqa: E402,F401
from ._signals import (  # noqa: E402,F401
    _collect_conversation_tool_distribution, _collect_cost_outliers,
    _collect_scheduler_signals, _count_tool_errors,
)

__all__ = [
    'EvidenceBundle', 'gather_evidence', 'storage',
    'APP_LOG', 'ERROR_LOG', 'AUDIT_LOG_FILE',
    '_APP_LOG_TS_RE', '_URL_DOMAIN_RE', '_ERROR_SIGNATURES',
    '_safe_tail_lines', '_parse_app_log_ts', '_parse_audit_line', '_audit_ts_aware',
    '_collect_audit_events', '_collect_error_log_excerpts', '_collect_app_log_signals',
    '_collect_cache_read_share_divergence', '_collect_audit_secondary',
    '_classify_error_signature', '_collect_recurring_issues',
    '_collect_scheduler_signals', '_collect_cost_outliers',
    '_collect_conversation_tool_distribution', '_domain_of',
    '_collect_daily_report_snippets', '_count_irrelevant_dropped_for_domain',
    '_count_tool_errors', '_compute_post_apply_metrics',
]
