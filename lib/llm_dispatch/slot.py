"""lib/llm_dispatch/slot.py — Slot dataclass: one (api_key, model) routing target (Rust-backed)."""

from __future__ import annotations

import collections
from dataclasses import dataclass, field
import math
import random
import threading
import time

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger

logger = get_logger(__name__)

THINKING_FORMATS = frozenset({
    '', 'enable_thinking', 'thinking_type', 'reasoning_effort',
    'chat_template_kwargs', 'reasoning_split', 'none',
})

_TRUNCATION_WINDOW_S = 600.0
_TRUNCATION_WINDOW_MIN = 3

__all__ = ['Slot', 'THINKING_FORMATS']


def key_stats_namespace(routing_owner_user_id: int, provider_id: str) -> str:
    return str(_bridge.call('slot_key_stats_namespace', {
        'routing_owner_user_id': int(routing_owner_user_id or 0),
        'provider_id': str(provider_id or ''),
    }))


def _plugin_thinking_formats(value: str) -> list[str]:
    try:
        from lib.llm_dispatch.provider_registry import is_valid_thinking_format
        return [value] if is_valid_thinking_format(value) else []
    except Exception as e:
        logger.debug('[Slot] provider_registry unavailable: %s', e)
        return []


@dataclass
class Slot:
    """A single (api_key, model) routing target with live statistics."""
    key_name: str
    api_key: str
    model: str
    capabilities: set

    def __post_init__(self):
        self.capabilities = set(self.capabilities)
        self.adapter = dict(self.adapter or {})
        norm = _bridge.call('slot_normalize_init', {
            'protocol': str(self.protocol or ''),
            'model': str(self.model or ''),
            'logical_model': str(self.logical_model or ''),
            'context_window': self.context_window,
            'thinking_format': str(self.thinking_format or ''),
            'plugin_thinking_formats': _plugin_thinking_formats(str(self.thinking_format or '')),
            'rpm_limit': float(self.rpm_limit),
            'rpm_limit_max': float(self.rpm_limit_max),
        })
        self.protocol = str(norm['protocol'])
        self.logical_model = str(norm['logical_model'])
        self.context_window = int(norm['context_window'])
        self.rpm_limit_max = float(norm['rpm_limit_max'])
        from lib.model_routing.inference import validate_inference_profile
        self.inference_profile = validate_inference_profile(self.inference_profile)

    logical_model: str = ''
    base_url: str = ''
    provider_id: str = 'default'
    request_scoped: bool = False
    routing_provider_id: str = ''
    routing_owner_user_id: int = 0
    routing_tenant_id: str = ''
    route_offering_id: str = ''
    route_deployment_id: str = ''
    route_connection_id: str = ''
    route_credential_id: str = ''
    local_inference: bool | None = None
    max_output_tokens: int = 0
    context_window: int = 0
    inference_profile: dict = field(default_factory=dict)
    route_snapshot: dict = field(default_factory=dict)
    route_actual_pricing: dict | None = None
    route_rank: int = -1
    extra_headers: dict = field(default_factory=dict)
    thinking_format: str = ''
    protocol: str = ''
    responses_profile: str = ''
    codex_account_fingerprints: tuple[str, ...] = ()
    subscription_account: object = field(default=None, repr=False, compare=False)
    oauth: str = ''
    adapter: dict = field(default_factory=dict)
    stream_only: bool = False

    rpm_limit: float = 60
    rpm_limit_max: float = 0.0
    rpm_window: list = field(default_factory=list)
    _5h_window: list = field(default_factory=list, repr=False)

    latency_ema: float = 2000.0
    ttft_ema: float = 1000.0
    throughput_ema: float = 0.0
    ema_alpha: float = 0.3
    last_success_time: float = 0.0

    consecutive_errors: int = 0
    total_requests: int = 0
    total_errors: int = 0
    contention_errors: int = 0
    gateway_errors: int = 0
    last_error_time: float = 0.0
    last_error_msg: str = ''
    _truncation_events: collections.deque = field(
        default_factory=collections.deque, repr=False, compare=False)

    inflight: int = 0
    is_available: bool = True
    cooldown_until: float = 0.0
    cooldown_reason: str = ''
    provider_retry_at: float = 0.0
    cost_per_1k_tokens: float = 0.01
    _lock: threading.Lock = field(default_factory=threading.Lock, repr=False, compare=False)

    def _metrics(self) -> dict:
        with self._lock:
            snap = _bridge.call('slot_metrics_snapshot', {
                'now': float(time.time()),
                'rpm_window': [float(t) for t in self.rpm_window],
                'window_5h': [float(t) for t in self._5h_window],
                'rpm_limit': float(self.rpm_limit),
                'total_requests': int(self.total_requests),
                'total_errors': int(self.total_errors),
            })
            self.rpm_window = [float(t) for t in snap['rpm_window']]
            self._5h_window = [float(t) for t in snap['window_5h']]
            return snap

    @property
    def current_rpm_usage(self) -> float:
        return float(self._metrics()['current_rpm_usage'])

    @property
    def rpm_headroom(self) -> float:
        return float(self._metrics()['rpm_headroom'])

    @property
    def success_rate(self) -> float:
        return float(self._metrics()['success_rate'])

    @property
    def requests_5h(self) -> int:
        return int(self._metrics()['requests_5h'])

    def subscription_attribution(self) -> dict:
        if not self.oauth:
            return {}
        scoped = self.subscription_account
        binding = scoped[0] if isinstance(scoped, tuple) and scoped else scoped
        account_id = getattr(binding, 'account_id', '')
        attribution = {'subscription_provider': self.oauth}
        if isinstance(account_id, str) and account_id:
            attribution['account_id'] = account_id
        return attribution

    def key_stats_provider_id(self) -> str:
        return key_stats_namespace(self.routing_owner_user_id,
                                   self.routing_provider_id or self.provider_id)

    def key_stats_key_name(self) -> str:
        return self.route_credential_id or self.key_name

    def quota_lane(self) -> tuple[str, str, str]:
        return (self.routing_provider_id or self.provider_id,
                self.key_stats_key_name(), self.model)

    def affinity_key(self) -> str:
        if self.route_credential_id and self.route_deployment_id:
            return f'{self.route_credential_id}:{self.route_deployment_id}'
        return self.key_name

    @property
    def cache_profile(self) -> str:
        return self.oauth or ''

    def record_request(self):
        now = time.time()
        with self._lock:
            self.rpm_window.append(now)
            self._5h_window.append(now)
            self.inflight += 1
            self.total_requests += 1

    def set_rpm_ceiling(self, rpm: float):
        with self._lock:
            self.rpm_limit = max(5, rpm)
            self.rpm_limit_max = self.rpm_limit

    def release(self):
        with self._lock:
            self.inflight = max(0, self.inflight - 1)

    def mark_route_missing(self, error: str = '') -> bool:
        with self._lock:
            changed = self.is_available
            self.is_available = False
            self.last_error_time = time.time()
            self.last_error_msg = ('[route_missing] ' + str(error))[:200]
            return changed

    def record_success(self, latency_ms, ttft_ms=None, output_tokens: int = 0):
        with self._lock:
            res = _bridge.call('slot_record_success', {
                'inflight': int(self.inflight),
                'rpm_limit': float(self.rpm_limit),
                'rpm_limit_max': float(self.rpm_limit_max),
                'latency_ema': float(self.latency_ema),
                'ttft_ema': float(self.ttft_ema),
                'throughput_ema': float(self.throughput_ema),
                'ema_alpha': float(self.ema_alpha),
                'latency_ms': float(latency_ms or 0.0),
                'ttft_ms': float(ttft_ms) if ttft_ms is not None else None,
                'output_tokens': int(output_tokens or 0),
                'now': float(time.time()),
            })
            self.inflight = int(res['inflight'])
            self.consecutive_errors = int(res['consecutive_errors'])
            self.last_success_time = float(res['last_success_time'])
            self.rpm_limit = float(res['rpm_limit'])
            self.latency_ema = float(res['latency_ema'])
            self.ttft_ema = float(res['ttft_ema'])
            self.throughput_ema = float(res['throughput_ema'])
        try:
            from lib.key_stats import record_outcome
            record_outcome(self.key_stats_provider_id(), self.key_stats_key_name(), success=True)
        except Exception as e:
            logger.debug('[Slot] key_stats record_outcome(success) failed: %s', e)

    def record_truncation(self, error: str = '', *, release_reservation: bool = False):
        with self._lock:
            res = _bridge.call('slot_record_truncation', {
                'inflight': int(self.inflight),
                'consecutive_errors': int(self.consecutive_errors),
                'total_errors': int(self.total_errors),
                'truncation_events': [float(t) for t in self._truncation_events],
                'cooldown_until': float(self.cooldown_until),
                'cooldown_reason': str(self.cooldown_reason or ''),
                'error': str(error or ''),
                'release_reservation': bool(release_reservation),
                'now': float(time.time()),
            })
            self.inflight = int(res['inflight'])
            self.consecutive_errors = int(res['consecutive_errors'])
            self.total_errors = int(res['total_errors'])
            self.last_error_time = float(res['last_error_time'])
            self._truncation_events.clear()
            self._truncation_events.extend(float(t) for t in (res.get('truncation_events') or ()))
            if res.get('last_error_msg') is not None:
                self.last_error_msg = str(res['last_error_msg'])
            self.cooldown_until = float(res['cooldown_until'])
            self.cooldown_reason = str(res['cooldown_reason'])
            if res.get('cooled_s') is not None:
                logger.warning('  ⚠️ Slot %s:%s cooled down %ds after %d truncations/empty outputs '
                               '(consecutive=%d, %dmin-window=%d)',
                               self.key_name, self.model, int(res['cooled_s']), int(res['strikes']),
                               self.consecutive_errors, int(_TRUNCATION_WINDOW_S // 60),
                               int(res['window_hits']))

    def record_error(self, is_rate_limit=False, error: str | Exception = '',
                     is_quota_exhausted: bool = False, is_gateway: bool = False,
                     is_shared_contention: bool = False,
                     is_account_quota: bool = False,
                     cooldown_s: float | None = None,
                     quota_recovery=None):
        error_message = str(error) if error else ''
        safe_cd = (float(cooldown_s)
                   if (cooldown_s is not None and math.isfinite(float(cooldown_s)) and float(cooldown_s) > 0)
                   else None)
        with self._lock:
            res = _bridge.call('slot_record_error', {
                'inflight': int(self.inflight),
                'consecutive_errors': int(self.consecutive_errors),
                'total_requests': int(self.total_requests),
                'total_errors': int(self.total_errors),
                'contention_errors': int(self.contention_errors),
                'gateway_errors': int(self.gateway_errors),
                'rpm_limit': float(self.rpm_limit),
                'cooldown_until': float(self.cooldown_until),
                'cooldown_reason': str(self.cooldown_reason or ''),
                'provider_retry_at': float(self.provider_retry_at),
                'is_rate_limit': bool(is_rate_limit),
                'is_quota_exhausted': bool(is_quota_exhausted),
                'is_gateway': bool(is_gateway),
                'is_shared_contention': bool(is_shared_contention),
                'is_account_quota': bool(is_account_quota),
                'cooldown_s': safe_cd,
                'has_quota_recovery': quota_recovery is not None,
                'error_message': error_message,
                'now': float(time.time()),
            })
            for attr in ('inflight', 'consecutive_errors', 'total_requests', 'total_errors',
                         'contention_errors', 'gateway_errors'):
                setattr(self, attr, int(res[attr]))
            for attr in ('last_error_time', 'rpm_limit', 'cooldown_until', 'provider_retry_at'):
                setattr(self, attr, float(res[attr]))
            if res.get('last_error_msg') is not None:
                self.last_error_msg = str(res['last_error_msg'])
            self.cooldown_reason = str(res['cooldown_reason'])
            log_kind = res.get('log_kind') or ''
            if log_kind == 'subscription_quota_reset':
                logger.warning('  ⏳ Slot %s:%s cooled down %.0fs (subscription quota reset)',
                               self.key_name, self.model, float(res['log_cooldown_s']))
            elif log_kind == 'consecutive_errors':
                logger.warning('  ⚠️ Slot %s:%s cooled down %ds after %d consecutive errors',
                               self.key_name, self.model, int(res['log_cooldown_s']),
                               self.consecutive_errors)
        self._report_key_stats_error(res.get('key_stats_action') or 'none', error, error_message,
                                     is_account_quota, quota_recovery)

    def _report_key_stats_error(self, action, error, error_message, is_account_quota, quota_recovery):
        if action == 'none':
            return
        try:
            from lib import key_stats
            pid, kn = self.key_stats_provider_id(), self.key_stats_key_name()
            if action == 'mark_key_exhausted':
                key_stats.mark_key_exhausted(
                    pid, kn, reason=error_message or 'quota exhausted (HTTP 402/429)',
                    model='' if is_account_quota else self.model,
                    **({'recovery': quota_recovery} if quota_recovery else {}))
            elif action == 'record_gateway_error':
                key_stats.record_gateway_error(pid, kn, reason=error_message or 'gateway 5xx')
            elif action == 'record_rate_limit':
                key_stats.record_rate_limit(pid, kn, reason=error_message or 'HTTP 429')
            elif action == 'record_outcome_failure':
                from lib.llm.llm_errors import PermissionError_
                key_stats.record_outcome(
                    pid, kn, success=False, error=error_message,
                    credential_failure=(isinstance(error, PermissionError_) and error.is_credential_error))
        except Exception as e:
            logger.debug('[Slot] key_stats %s failed: %s', action, e)

    def score(self) -> float:
        now = time.time()
        with self._lock:
            cutoff = now - 60
            self.rpm_window = [t for t in self.rpm_window if t > cutoff]
            payload = {
                'now': float(now),
                'cooldown_until': float(self.cooldown_until),
                'latency_ema': float(self.latency_ema),
                'inflight': int(self.inflight),
                'consecutive_errors': int(self.consecutive_errors),
                'rpm_limit': float(self.rpm_limit),
                'rpm_usage': float(len(self.rpm_window)),
                'cost_per_1k_tokens': float(self.cost_per_1k_tokens),
                'total_requests': int(self.total_requests),
                'total_errors': int(self.total_errors),
                'jitter': float(random.uniform(0.95, 1.05)),
            }
        res = _bridge.call('slot_score', payload)
        return float('inf') if res is None else float(res)

    def __repr__(self):
        return (f'Slot({self.key_name}:{self.model} '
                f'rpm={self.current_rpm_usage:.0f}/{self.rpm_limit:.0f} '
                f'lat={self.latency_ema:.0f}ms inflight={self.inflight} '
                f'err={self.consecutive_errors} score={self.score():.0f})')
