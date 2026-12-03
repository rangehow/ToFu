"""Materialize model-routing v2 candidates and select authorized runtime targets (Rust-backed)."""

from __future__ import annotations

from collections.abc import MutableMapping
from contextlib import nullcontext
from dataclasses import dataclass, replace
import json
import math
import os
import threading
import time

from lib.agent_core.abort_signal import AbortSignal
from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger
from lib.model_info.capability_taxonomy import DISPATCHER_NON_CHAT_CAPS

from ._quota_recovery import QuotaRecovery
from .conv_affinity import (
    get_conv_affinity, get_preferred_key, record_conv_key, sticky_routing_enabled,
)
from .measured_speed import measured_speed_evidence
from .quota_watch import WINDOW_S
from .slot import Slot
from .slot_pool import SlotPool

logger = get_logger(__name__)

__all__ = ['LLMDispatcher']

_NO_BUILD_STAMP = object()


def _model_identity(slot) -> str:
    return slot.logical_model or slot.model


def _personal_authority_stamp():
    from lib.identity import PERSONAL_USER_ID
    from lib.model_routing.change_notifications import model_routing_secrets_stamp_identity
    return model_routing_secrets_stamp_identity(user_id=PERSONAL_USER_ID)


@dataclass(frozen=True)
class _SharedContentionProbeState:
    strikes: int
    last_strike_at: float
    next_probe_at: float
    opened: AbortSignal
    rejecting_since: float | None = None
    held_until: float | None = None


@dataclass(frozen=True)
class _SharedContentionAdmission:
    delay_s: float
    admitted: bool
    openings: tuple[AbortSignal, ...] = ()
    gates: tuple[tuple[str, str, str], ...] = ()
    wait_s: float = 0.0


class _ContentionStrikesProxy(MutableMapping):
    """MutableMapping view backed by a stateful Rust ContentionStore handle."""

    def __init__(self):
        self.handle: int = int(_bridge.call('contention_store_create', {})['handle'])
        self._gen: int = _bridge.daemon_generation()
        self._signals: dict[tuple[str, str, str], AbortSignal] = {}

    def __del__(self):
        h, g = getattr(self, 'handle', None), getattr(self, '_gen', None)
        if h is not None and g is not None:
            _bridge.queue_drop('contention_store_drop', h, g)

    @staticmethod
    def _norm_key(key) -> tuple[str, str, str]:
        return (str(key[0]), str(key[1]), str(key[2]))

    def _ensure_handle(self) -> int:
        """Return a store handle live in the current daemon generation.

        A daemon restart loses the Rust store; wake every waiter (its gate no
        longer exists) and start an empty store rather than failing dispatch
        with ``unknown contention_store handle``.
        """
        if self._gen != _bridge.live_generation():
            self.handle = int(_bridge.call('contention_store_create', {})['handle'])
            self._gen = _bridge.daemon_generation()
            for sig in self._signals.values():
                sig.set()
            self._signals.clear()
        return self.handle

    def signal_for(self, gate: tuple[str, str, str]) -> AbortSignal:
        sig = self._signals.get(gate)
        if sig is None:
            sig = AbortSignal()
            self._signals[gate] = sig
        return sig

    def open_gates(self, opened_gates) -> None:
        for raw_g in opened_gates or ():
            sig = self._signals.pop(self._norm_key(raw_g), None)
            if sig is not None:
                sig.set()

    def __getitem__(self, key) -> _SharedContentionProbeState:
        gate = self._norm_key(key)
        st = _bridge.call('contention_store_get', {'handle': self._ensure_handle(), 'gate': list(gate)})
        if st is None:
            raise KeyError(key)
        return _SharedContentionProbeState(
            strikes=int(st['strikes']),
            last_strike_at=float(st['last_strike_at']),
            next_probe_at=float(st['next_probe_at']),
            opened=self.signal_for(gate),
            rejecting_since=float(st['rejecting_since']) if st.get('rejecting_since') is not None else None,
            held_until=float(st['held_until']) if st.get('held_until') is not None else None,
        )

    def __setitem__(self, key, value: _SharedContentionProbeState) -> None:
        gate = self._norm_key(key)
        self._signals[gate] = value.opened
        _bridge.call('contention_store_set', {
            'handle': self._ensure_handle(),
            'gate': list(gate),
            'state': {
                'strikes': int(value.strikes),
                'last_strike_at': float(value.last_strike_at),
                'next_probe_at': float(value.next_probe_at),
                'rejecting_since': float(value.rejecting_since) if value.rejecting_since is not None else None,
                'held_until': float(value.held_until) if value.held_until is not None else None,
            },
        })

    def __delitem__(self, key) -> None:
        gate = self._norm_key(key)
        existed = bool(_bridge.call('contention_store_del', {'handle': self._ensure_handle(), 'gate': list(gate)}))
        sig = self._signals.pop(gate, None)
        if sig is not None:
            sig.set()
        if not existed:
            raise KeyError(key)

    def __iter__(self):
        return (self._norm_key(g) for g in _bridge.call('contention_store_keys', {'handle': self._ensure_handle()}))

    def __len__(self) -> int:
        return int(_bridge.call('contention_store_len', {'handle': self._ensure_handle()}))

    def clear(self) -> None:
        res = _bridge.call('contention_store_clear', {'handle': self._ensure_handle()})
        self.open_gates(res.get('opened_gates'))
        for sig in list(self._signals.values()):
            sig.set()
        self._signals.clear()


class _KeyAdmission:
    """Key-health verdicts for one selection."""

    def __init__(self, *, enforced: bool = True, credentials=None,
                 billing_stops_only: bool = False, probes=None):
        self._read = None
        self._batch = nullcontext()
        self._verdicts: dict[int, bool] = {}
        self._probes = probes
        self.probing: dict[int, tuple[str, str]] = {}
        if not enforced:
            return
        try:
            if billing_stops_only:
                from lib.key_stats import is_key_refused_for_optional_work
                self._read = lambda p, k, model: not is_key_refused_for_optional_work(
                    p, k, model=model, honor_override=True)
            else:
                from lib.key_stats import is_key_enabled
                self._read = is_key_enabled
            from lib.key_stats import key_admission_batch
        except ImportError as e:
            logger.debug('[Dispatch] key_stats.is_key_enabled unavailable: %s', e)
            return
        self._batch = key_admission_batch(credentials=credentials)

    def __enter__(self):
        self._batch.__enter__()
        return self

    def __exit__(self, *exc_info):
        return self._batch.__exit__(*exc_info)

    def admits(self, slot) -> bool:
        verdict = self._verdicts.get(id(slot))
        if verdict is None:
            verdict = self._verdicts[id(slot)] = self._probe(slot)
        return verdict

    def _probe(self, slot) -> bool:
        if self._read is None:
            return True
        try:
            admitted = bool(self._read(
                slot.key_stats_provider_id(), slot.key_stats_key_name(), model=slot.model))
        except Exception as e:
            logger.debug('[Dispatch] is_key_enabled probe failed for %s/%s: %s',
                         slot.provider_id, slot.key_name, e)
            return True
        if not admitted and self._probes is not None:
            admitted = self._billing_probe_admits(slot)
        return admitted

    def _billing_probe_admits(self, slot) -> bool:
        identity = (slot.key_stats_provider_id(), slot.key_stats_key_name())
        in_flight = self._probes.get(identity)
        if in_flight is not None and in_flight.inflight > 0:
            return False
        try:
            from lib.key_stats import billing_stop_probe_due
            due = billing_stop_probe_due(*identity)
        except Exception as e:
            logger.debug('[Dispatch] billing probe check failed for %s/%s: %s',
                         slot.provider_id, slot.key_name, e)
            return False
        if due:
            self.probing[id(slot)] = identity
        return due


def _observe_route_selection(seconds: float, pinned: bool, chosen) -> None:
    try:
        from lib.observability import record_route_selection
        record_route_selection(seconds, scope='pinned' if pinned else 'shared',
                               outcome='selected' if chosen is not None else 'none')
    except Exception as e:
        logger.debug('[Dispatch] route-selection metric skipped: %s', e)


class LLMDispatcher:
    """Manages a pool of (key, model) slots and picks the best one via Rust."""

    _NON_CHAT_CAPS = DISPATCHER_NON_CHAT_CAPS
    _CONTENTION_DECAY_GRACE_S = 30.0
    _CONTENTION_RESET_GRACE_S = 120.0
    _CONTENTION_BASE_RETRY_S = 0.3
    _CONTENTION_PROBE_SPACING_S = 1.0
    _CONTENTION_MAX_PROBE_SPACING_S = 15.0
    _CONTENTION_STRIKES_PER_SPACING_STEP = 2
    _CONTENTION_MAX_WAIT_SLICE_S = 3.0
    _CONTENTION_MAX_GATES = 256

    def __init__(self):
        self._pool = SlotPool()
        self._initialized = False
        self._lock = threading.Lock()
        self._billing_probes: dict[tuple[str, str], Slot] = {}
        self.quota_recovery = QuotaRecovery()
        self._build_lock = threading.Lock()
        self._configuration_generation = 0
        self._configured_authority_stamp = None
        self._authority_sync_lock = threading.Lock()
        self._logical_index: dict[str, str] = {}
        self._direct_models: set = set()
        self._contention_proxy: _ContentionStrikesProxy | None = _ContentionStrikesProxy()
        self.face_refusals: list[dict] = []

    def _get_contention_proxy(self) -> _ContentionStrikesProxy:
        proxy = getattr(self, '_contention_proxy', None)
        if proxy is None:
            proxy = _ContentionStrikesProxy()
            self._contention_proxy = proxy
        return proxy

    @property
    def _contention_strikes(self) -> _ContentionStrikesProxy:
        return self._get_contention_proxy()

    @_contention_strikes.setter
    def _contention_strikes(self, value) -> None:
        proxy = self._get_contention_proxy()
        if value is proxy:
            return
        proxy.clear()
        if value:
            for k, v in dict(value).items():
                proxy[k] = v

    @property
    def slots(self) -> SlotPool:
        return self._pool

    @slots.setter
    def slots(self, slots) -> None:
        if slots is not getattr(self, '_pool', None):
            self._pool = SlotPool(slots)

    def _credential_index(self, namespace: str) -> list:
        return self._pool.key_stats_key_names(namespace)

    def _selection_scope(self, pinned_provider: str | None) -> list[Slot]:
        return self._pool.scope(pinned_provider)

    def _index_payload(self) -> dict:
        return {
            'logical_index': dict(getattr(self, '_logical_index', {}) or {}),
            'direct_models': sorted(getattr(self, '_direct_models', ()) or ()),
        }

    def _slot_view(self, idx: int, s: Slot, *, key_admitted: bool = True,
                   score_val: float | None = None, pacing_delay: float = 0.0,
                   include_score: bool = False) -> dict:
        ql = s.quota_lane()
        sc = float(score_val) if (include_score and score_val is not None and math.isfinite(score_val)) else None
        return {
            'index': idx, 'key_name': str(s.key_name), 'model': str(s.model),
            'logical_model': str(getattr(s, 'logical_model', '') or ''),
            'provider_id': str(s.provider_id or ''),
            'routing_provider_id': str(getattr(s, 'routing_provider_id', '') or ''),
            'quota_lane': [str(ql[0]), str(ql[1]), str(ql[2])],
            'affinity_key': str(s.affinity_key()),
            'capabilities': sorted(s.capabilities),
            'is_available': bool(s.is_available),
            'quota_blocked': bool(self._quota_blocks(s)),
            'key_admitted': bool(key_admitted),
            'score': sc, 'route_rank': int(getattr(s, 'route_rank', -1)),
            'pacing_delay': float(pacing_delay),
            'cooldown_until': float(s.cooldown_until),
            'cooldown_reason': str(s.cooldown_reason or ''),
            'provider_retry_at': float(getattr(s, 'provider_retry_at', 0.0) or 0.0),
            'route_deployment_id': str(getattr(s, 'route_deployment_id', '') or ''),
            'protocol': str(s.protocol or ''),
        }

    def loaded_model_match(self, model: str, *, pin: str = '', legacy_provider: str = '') -> bool | None:
        with self._lock:
            scopes = (pin, legacy_provider) if not pin and legacy_provider else (pin,)
            scope_slots = [{'model': str(s.model), 'logical_model': str(s.logical_model)}
                           for sc in scopes for s in self._selection_scope(sc)]
            return _bridge.call('dispatcher_loaded_model_match', {
                'initialized': bool(self._initialized), 'model': str(model or ''),
                'scope_slots': scope_slots, **self._index_payload(),
            })

    def resource_snapshot(self) -> dict:
        with self._lock:
            proxy = self._get_contention_proxy()
            return dict(_bridge.call('dispatcher_resource_snapshot', {
                'slots': [{'inflight': int(s.inflight), 'total_requests': int(s.total_requests),
                           'total_errors': int(s.total_errors)} for s in self.slots],
                'now_monotonic': float(time.monotonic()),
                'contention_handle': proxy.handle,
            }))

    def resize_resource_capacity(self, capacity: int) -> None:
        if type(capacity) is not int or capacity < 1:
            raise ValueError('model request capacity must be positive')

    def invalidate_configuration(self):
        with self._lock:
            self._invalidate_locked()

    def _invalidate_locked(self) -> None:
        self._initialized = False
        self._configuration_generation += 1

    def _adopt_authority_change(self) -> None:
        with self._authority_sync_lock:
            stamp = _personal_authority_stamp()
            with self._lock:
                if stamp == self._configured_authority_stamp:
                    return
                self._configured_authority_stamp = stamp
                self._invalidate_locked()
        logger.info('[Dispatch] model-routing change stamp moved — rebuilding configured slots')

    def initialize(self):
        if self._initialized:
            published = getattr(self, '_configured_authority_stamp', _NO_BUILD_STAMP)
            if published is _NO_BUILD_STAMP or _personal_authority_stamp() == published:
                return
            self._adopt_authority_change()
        with self._build_lock:
            if self._initialized:
                return
            with self._lock:
                generation = self._configuration_generation
            stamp = _personal_authority_stamp()
            try:
                configured, logical_index = self._build_slots()
                self._load_benchmark_data(configured)
            except Exception:
                with self._lock:
                    self._pool.replace_configured([])
                    self._logical_index = {}
                    self._direct_models = set()
                raise
            with self._lock:
                self._pool.replace_configured(configured)
                self._logical_index = logical_index
                self._direct_models = set()
                self._configured_authority_stamp = stamp
                self._initialized = (generation == self._configuration_generation)
        logger.info('Initialized %d configured slots', len(configured))
        for s in configured:
            logger.debug('  %s:%s rpm=%.0f lat=%.0fms caps=[%s]',
                         s.key_name, s.model, s.rpm_limit, s.latency_ema,
                         ','.join(sorted(s.capabilities)))

    def _build_slots(self) -> tuple[list[Slot], dict[str, str]]:
        if os.environ.get('TOFU_DISABLE_CONFIGURED_SLOTS', '').strip().lower() in ('1', 'true', 'yes', 'on'):
            logger.warning('[Dispatch] TOFU_DISABLE_CONFIGURED_SLOTS set — building 0 operator slots')
            return [], {}
        return self._build_slots_from_model_routing()

    def _build_slots_from_model_routing(self) -> tuple[list[Slot], dict[str, str]]:
        from lib.identity import PERSONAL_USER_ID
        from lib.model_routing import (
            ModelRef, ModelRoutingError, ModelRoutingRepository, NativeModelSelection,
            OwnerBoundary, RouteCandidateCompiler, RoutePolicy, RouteSnapshotBuilder,
            decode_credential_secret,
        )
        from lib.model_routing.inference import candidate_inference_metadata
        from lib.model_routing.serving_locality import candidate_is_local_inference
        from runtime_guards import load_deployment_configuration

        cfg = load_deployment_configuration()
        if cfg.mode != 'personal':
            logger.info('[Dispatch] shared v2 slots disabled in %s mode', cfg.mode)
            return [], {}
        repository, boundary = ModelRoutingRepository(), OwnerBoundary.create(PERSONAL_USER_ID)
        try:
            authority = repository.get(boundary)
        except ModelRoutingError as exc:
            if exc.kind != 'model_routing_storage_unavailable':
                raise
            logger.warning('[Dispatch] model-routing authority unavailable; starting with 0 shared slots: %s', exc)
            return [], {}
        if not authority.revision:
            logger.error('[Dispatch] model-routing v2 authority is not active')
            return [], {}

        emitted: set[tuple[str, str]] = set()
        built: list[Slot] = []
        entry_groups: list[tuple[str, set[str]]] = []
        compiler = RouteCandidateCompiler(authority.document)
        resolved_secrets: dict[str, str] = {}
        for model in authority.document['models']:
            selection = NativeModelSelection(ModelRef(model['creator_id'], model['model_id']), None, '')
            candidates = compiler.compile(selection, policy=RoutePolicy(required_capabilities=frozenset()))
            entry_group = {model['model_id']}
            for cand in candidates:
                unique = (cand.deployment['deployment_id'], cand.credential['credential_id'])
                if unique in emitted:
                    continue
                emitted.add(unique)
                ref = str(cand.credential['secret_reference'] or '')
                if ref and ref not in resolved_secrets:
                    resolved_secrets[ref] = repository.resolve_secret(boundary, ref)
                api_key, oauth, secret_headers = decode_credential_secret(
                    resolved_secrets.get(ref, ''), kind=cand.credential['kind'])
                quota = cand.credential.get('quota_policy') or {}
                access_quota = cand.provider_access.get('quota_policy') or {}
                pricing = cand.offering.get('actual_pricing') or {}
                spec_res = _bridge.call('dispatcher_build_slot_spec', {
                    'credential_id': str(cand.credential['credential_id']),
                    'deployment_id': str(cand.deployment['deployment_id']),
                    'wire_model_id': str(cand.deployment['wire_model_id']),
                    'model_id': str(model['model_id']),
                    'provider_id': str(cand.provider_id),
                    'offering_id': str(cand.offering['offering_id']),
                    'connection_id': str(cand.connection['connection_id']),
                    'owner_user_id': int(boundary.owner_user_id),
                    'tenant_id': str(boundary.tenant_id),
                    'base_url': str(cand.connection['base_url']),
                    'protocol': str(cand.connection['protocol']),
                    'api_key': str(api_key or ''),
                    'oauth': str(oauth or ''),
                    'codex_account_fingerprints': list(cand.codex_account_fingerprints),
                    'quota_rpm': float(quota.get('rpm') or 0.0),
                    'access_quota_rpm': float(access_quota.get('rpm') or 0.0),
                    'latency_ms': float(cand.deployment.get('latency_ms') or 0.0),
                    'pricing_input': float(pricing.get('input') or 0.0),
                    'pricing_output': float(pricing.get('output') or 0.0),
                    'max_output_tokens': int(cand.deployment.get('max_output_tokens') or 0),
                    'connection_headers': dict(cand.connection.get('extra_headers') or {}),
                    'deployment_headers': dict(cand.deployment.get('extra_headers') or {}),
                    'secret_headers': dict(secret_headers or {}),
                })
                if spec_res.get('skip'):
                    continue
                snapshot = RouteSnapshotBuilder(selection)
                snapshot.record_transition(source=None, target=cand, reason='computed_v2_route', kind='initial')
                built.append(Slot(
                    **spec_res['spec'],
                    capabilities=cand.dispatch_capabilities,
                    local_inference=candidate_is_local_inference(cand),
                    route_snapshot=snapshot.finalize(cand),
                    **candidate_inference_metadata(cand),
                    codex_account_fingerprints=cand.codex_account_fingerprints,
                    adapter=dict(cand.connection.get('adapter') or {}),
                ))
                entry_group.add(cand.deployment['wire_model_id'])
            entry_groups.append((model['model_id'], entry_group))
        logger.info('[Dispatch] Built %d slots from model-routing v2 revision %d',
                    len(built), authority.revision)
        return built, self._build_logical_index(entry_groups)

    def _load_benchmark_data(self, slots: list[Slot]) -> None:
        benchmark_file = os.path.join(
            os.path.dirname(os.path.dirname(os.path.dirname(__file__))),
            'debug', 'benchmark_results.json')
        if not os.path.exists(benchmark_file):
            logger.info('No benchmark data found — using defaults')
            return
        try:
            with open(benchmark_file) as f:
                data = json.load(f)
        except Exception as e:
            logger.error('Failed to load benchmark data: %s', e, exc_info=True)
            return
        plan = _bridge.call('dispatcher_plan_benchmark', {
            'slots': [{'index': i, 'key_name': str(s.key_name),
                       'api_key': str(s.api_key or ''), 'model': str(s.model)}
                      for i, s in enumerate(slots)],
            'data': data,
        })
        for upd in plan.get('updates') or ():
            slot = slots[int(upd['index'])]
            if upd.get('rpm_ceiling') is not None:
                slot.set_rpm_ceiling(float(upd['rpm_ceiling']))
            if upd.get('ttft_ema') is not None:
                slot.ttft_ema = float(upd['ttft_ema'])
            if upd.get('latency_ema') is not None:
                slot.latency_ema = float(upd['latency_ema'])
            if upd.get('vision_ok') is True:
                slot.capabilities.add('vision')
            elif upd.get('vision_ok') is False:
                slot.capabilities.discard('vision')
        dead_slots = [slots[int(idx)] for idx in (plan.get('dead_indices') or ())]
        for s in dead_slots:
            slots.remove(s)
            logger.debug('  [Dispatch] Removed dead slot: %s:%s', s.key_name, s.model)
        logger.info('Loaded benchmark data: %d slots updated, %d dead removed',
                    int(plan.get('updated') or 0), len(dead_slots))

    def _build_logical_index(self, entry_groups: list) -> dict[str, str]:
        res = _bridge.call('dispatcher_build_logical_index', {
            'entry_groups': [[str(mid or ''), sorted(str(n) for n in (names or ()))]
                             for mid, names in entry_groups],
        })
        for row in res.get('conflicts') or ():
            logger.warning('[Dispatch] model id %r is claimed by multiple entries %s '
                           '— routing it by exact model_id only',
                           row['name'], row['claimants'])
        return dict(res.get('index') or {})

    def _route_logical(self, model: str) -> str | None:
        if not model:
            return None
        return _bridge.call('dispatcher_route_logical', {'model': str(model), **self._index_payload()})

    def _prefer_matcher(self, prefer_model):
        if not prefer_model:
            return None
        logical = self._route_logical(prefer_model)
        if logical is not None:
            return lambda s: s.logical_model == logical
        return lambda s: (s.model == prefer_model or s.logical_model == prefer_model)

    def _is_chat_compatible(self, slot) -> bool:
        return bool(_bridge.call('dispatcher_is_chat_compatible', {'capabilities': sorted(slot.capabilities)}))

    def pick_slot(self, capability='text', prefer_model=None, exclude_models=None,
                  exclude_keys=None, exclude_pairs=None, strict_model=False,
                  prefer_fast=False, rotate_models=None) -> Slot | None:
        return self._pick(capability, prefer_model, exclude_models, exclude_keys,
                          exclude_pairs=exclude_pairs, reserve=False, strict_model=strict_model,
                          prefer_fast=prefer_fast, rotate_models=rotate_models)

    def pick_and_reserve(self, capability='text', prefer_model=None, exclude_models=None,
                         exclude_keys=None, exclude_pairs=None, strict_model=False,
                         prefer_fast=False, rotate_models=None, quota=None) -> Slot | None:
        return self._pick(capability, prefer_model, exclude_models, exclude_keys,
                          exclude_pairs=exclude_pairs, reserve=True, strict_model=strict_model,
                          prefer_fast=prefer_fast, rotate_models=rotate_models, quota=quota)

    def _pick(self, capability, prefer_model, exclude_models, exclude_keys, *,
              exclude_pairs=None, reserve=False, strict_model=False,
              prefer_fast=False, rotate_models=None, quota=None) -> Slot | None:
        started = time.monotonic()
        from lib.llm_dispatch.provider_pin import get_pinned_provider
        pinned = get_pinned_provider()
        chosen = None
        try:
            chosen = self._pick_in_scope(
                capability, prefer_model, exclude_models, exclude_keys,
                exclude_pairs=exclude_pairs, reserve=reserve, strict_model=strict_model,
                pinned_provider=pinned, prefer_fast=prefer_fast,
                rotate_models=rotate_models, quota=quota)
            return chosen
        finally:
            _observe_route_selection(time.monotonic() - started, bool(pinned), chosen)

    def _pick_in_scope(self, capability, prefer_model, exclude_models, exclude_keys, *,
                       exclude_pairs, reserve, strict_model, pinned_provider,
                       prefer_fast=False, rotate_models=None, quota=None) -> Slot | None:
        self.initialize()
        ex_models, ex_keys, ex_pairs = set(exclude_models or ()), set(exclude_keys or ()), set(exclude_pairs or ())

        def selectable(slot, required) -> bool:
            return (required in slot.capabilities and slot.is_available
                    and slot.model not in ex_models and slot.key_name not in ex_keys
                    and (slot.key_name, slot.model) not in ex_pairs
                    and (required in self._NON_CHAT_CAPS or self._is_chat_compatible(slot)))

        speed_index = None
        if prefer_fast and not prefer_model and not pinned_provider:
            from lib.model_catalog.aa import routing_speed_index
            speed_index = routing_speed_index()

        probes = self._billing_probe_registry() if reserve else None
        from lib.llm_dispatch.quota_watch import throttled_appids
        avoided_appids = throttled_appids()
        with _KeyAdmission(credentials=self._credential_index, probes=probes) as key_health, self._lock:
            scope = self._selection_scope(pinned_provider)
            chosen = self._select_locked(
                scope, lambda s, req: selectable(s, req) and not self._quota_blocks(s),
                key_health, capability=capability, prefer_model=prefer_model,
                exclude_models=ex_models, exclude_keys=ex_keys, exclude_pairs=ex_pairs,
                reserve=reserve, strict_model=strict_model, pinned_provider=pinned_provider,
                speed_index=speed_index, rotate_models=rotate_models, avoided_appids=avoided_appids)
            if chosen is not None or quota is None:
                return chosen
            return self.quota_recovery.reserve(
                quota, self._quota_slots(scope, selectable, capability, prefer_model, strict_model))

    def _quota_blocks(self, slot):
        recovery = getattr(self, 'quota_recovery', None)
        return recovery is not None and recovery.blocks(slot)

    def _quota_slots(self, scope, selectable, capability, prefer_model, strict_model):
        matcher = self._prefer_matcher(prefer_model) if strict_model and prefer_model else None
        return (s for s in scope if selectable(s, capability) and (matcher is None or matcher(s)))

    def quota_wait(self, quota, capability, *, prefer_model, strict_model,
                   exclude_models, exclude_keys, exclude_pairs):
        from .provider_pin import get_pinned_provider
        self.initialize()

        def selectable(slot, required):
            return (required in slot.capabilities and slot.is_available
                    and slot.model not in (exclude_models or ())
                    and slot.key_name not in (exclude_keys or ())
                    and (slot.key_name, slot.model) not in (exclude_pairs or ())
                    and (required in self._NON_CHAT_CAPS or self._is_chat_compatible(slot)))

        with _KeyAdmission(credentials=self._credential_index) as key_health, self._lock:
            scope = self._selection_scope(get_pinned_provider())
            slots = tuple(self._quota_slots(scope, selectable, capability, prefer_model, strict_model))
            wait = self.quota_recovery.waiting(quota, slots)
            if wait is None:
                return None
            repick = _bridge.call('dispatcher_quota_wait_repick', {
                'slots': [{'cooldown_until': float(s.cooldown_until),
                           'quota_blocked': bool(self._quota_blocks(s)),
                           'key_admitted': bool(key_health.admits(s))} for s in slots],
                'wait_seconds': float(wait.seconds), 'now': float(time.time()),
            }).get('repick_in')
            return replace(wait, repick_in=float(repick)) if repick is not None else wait

    def _select_locked(self, scope, selectable, key_health, *, capability,
                       prefer_model, reserve, strict_model, pinned_provider,
                       exclude_models=None, exclude_keys=None, exclude_pairs=None,
                       speed_index=None, rotate_models=None, avoided_appids=None) -> Slot | None:
        if not scope:
            return None
        sticky = (sticky_routing_enabled() and get_conv_affinity()) or None
        sticky_route_key = str(prefer_model or f'cap:{capability}')
        sticky_affinity = get_preferred_key(sticky, route_key=sticky_route_key) if sticky else None
        speed_evidence: dict[str, dict] = {}
        if speed_index is not None:
            measured = measured_speed_evidence(s for s in scope if capability in s.capabilities)
            for s in scope:
                ident = _model_identity(s)
                if ident not in speed_evidence:
                    ev = speed_index.evidence(ident) or measured.get(ident)
                    if ev is not None:
                        speed_evidence[ident] = {
                            'fast': bool(ev.fast),
                            'intelligence': float(ev.intelligence) if ev.intelligence is not None else None,
                        }
        can_fb = capability != 'text' and not pinned_provider and not (strict_model and prefer_model)
        views = []
        for idx, s in enumerate(scope):
            may = selectable(s, capability) or (can_fb and selectable(s, 'text'))
            admitted = bool(key_health.admits(s)) if may else False
            sc = s.score() if admitted else None
            pacing = float(self._pacing_delay(s)) if admitted else 0.0
            views.append(self._slot_view(idx, s, key_admitted=admitted, score_val=sc,
                                         pacing_delay=pacing, include_score=True))
        proxy = self._get_contention_proxy()
        res = _bridge.call('dispatcher_select_slot', {
            'scope': views, 'capability': str(capability),
            'prefer_model': str(prefer_model) if prefer_model else None,
            'exclude_models': sorted(exclude_models or ()),
            'exclude_keys': sorted(exclude_keys or ()),
            'exclude_pairs': [[k, m] for k, m in (exclude_pairs or ())],
            'strict_model': bool(strict_model),
            'pinned_provider': str(pinned_provider) if pinned_provider else None,
            'sticky_affinity': str(sticky_affinity) if sticky_affinity else None,
            'rotate_models': {str(k): int(v) for k, v in (rotate_models or {}).items()},
            'avoided_appids': ([[str(p), str(c)] for p, c in avoided_appids]
                               if avoided_appids is not None else None),
            'speed_evidence': speed_evidence,
            'contention_handle': proxy.handle,
            'contention_config': self._contention_config(),
            'selection_now': float(time.monotonic()),
            **self._index_payload(),
        })
        proxy.open_gates(res.get('opened_gates'))
        chosen_idx = res.get('chosen_index')
        if chosen_idx is None:
            return None
        chosen = scope[int(chosen_idx)]
        if sticky:
            chosen_aff = chosen.affinity_key()
            fell_back = bool(sticky_affinity and chosen_aff != sticky_affinity)
            if fell_back:
                logger.info('[Dispatch] conv=%s sticky key %s unavailable — rebinding to %s '
                            '(model=%s); prompt cache will be re-written on the new key',
                            sticky[:8], sticky_affinity, chosen_aff, chosen.model)
            try:
                from lib.llm_dispatch.conv_affinity import record_pick_decision
                record_pick_decision(preferred_key=sticky_affinity, chosen_key=chosen_aff, fell_back=fell_back)
            except Exception as pd_err:
                logger.debug('[Dispatch] pick-decision record failed: %s', pd_err)
            record_conv_key(sticky, chosen_aff, route_key=sticky_route_key)
        if pinned_provider:
            logger.debug('[Dispatch] pick model=%s provider=%s key=%s pinned=%s',
                         chosen.model, chosen.provider_id, chosen.key_name, pinned_provider)
        if reserve:
            chosen.record_request()
            probe = key_health.probing.get(id(chosen))
            if probe is not None:
                self._billing_probe_registry()[probe] = chosen
                logger.info('[Dispatch] %s/%s:%s is the one probe of a 402 stop past day boundary',
                            probe[0], probe[1], chosen.model)
        return chosen

    def _billing_probe_registry(self) -> dict:
        registry = getattr(self, '_billing_probes', None)
        if registry is None:
            registry = self._billing_probes = {}
        return registry

    def pick_top_n(self, n=2, capability='text', prefer_model=None,
                   exclude_models=None, reserve=True) -> list[Slot]:
        self.initialize()
        from lib.llm_dispatch.provider_pin import get_pinned_provider
        ex_models = set(exclude_models or ())
        with _KeyAdmission(credentials=self._credential_index) as key_health, self._lock:
            scope = self._selection_scope(get_pinned_provider())
            views = []
            for idx, s in enumerate(scope):
                ok = (capability in s.capabilities and s.model not in ex_models
                      and s.is_available and not self._quota_blocks(s))
                admitted = bool(key_health.admits(s)) if ok else False
                views.append(self._slot_view(idx, s, key_admitted=admitted,
                                             score_val=s.score() if admitted else None,
                                             include_score=True))
            indices = _bridge.call('dispatcher_pick_top_n', {
                'scope': views, 'n': int(n), 'capability': str(capability),
                'prefer_model': str(prefer_model) if prefer_model else None,
                'exclude_models': sorted(ex_models), **self._index_payload(),
            })
            result = [scope[int(i)] for i in indices]
            if reserve:
                for s in result:
                    s.record_request()
            return result

    def pick_best_slots(self, capability='text', n=5) -> list[Slot]:
        return self.pick_top_n(n=n, capability=capability, reserve=False)

    def record_truncation(self, key_name: str, model: str, error: str = '') -> bool:
        with self._lock:
            for s in self.slots:
                if s.key_name == key_name and s.model == model:
                    s.record_truncation(error=error)
                    return True
        logger.debug('[Dispatch] record_truncation: no slot %s:%s found', key_name, model)
        return False

    def mark_model_route_missing(self, *, provider_id: str, model: str, error: str = '') -> int:
        provider_id, model = str(provider_id or ''), str(model or '')
        if not model:
            return 0
        changed = 0
        with self._lock:
            for slot in self._pool.by_provider(provider_id):
                if slot.model == model and slot.mark_route_missing(error):
                    changed += 1
        if changed:
            logger.warning('[Dispatch] Disabled %d slot(s) for unserved route %s/%s until rebuild',
                           changed, provider_id or '?', model)
        return changed

    def pick_key_for_model(self, model: str) -> tuple:
        self.initialize()
        from lib.llm_dispatch.provider_pin import get_pinned_provider
        with _KeyAdmission(credentials=self._credential_index) as key_health, self._lock:
            scope = self._selection_scope(get_pinned_provider())
            views = []
            for idx, s in enumerate(scope):
                ok = s.model == model and s.is_available and not self._quota_blocks(s)
                admitted = bool(key_health.admits(s)) if ok else False
                views.append(self._slot_view(idx, s, key_admitted=admitted,
                                             score_val=s.score() if admitted else None,
                                             include_score=True))
            chosen = _bridge.call('dispatcher_pick_key_for_model', {'scope': views, 'model': str(model)})
            if chosen is None:
                return '', '', None
            best = scope[int(chosen)]
            return best.api_key, best.key_name, best

    def has_capable_slots(self, capability: str = 'text', exclude_models=None,
                          exclude_keys=None, exclude_pairs=None, prefer_model=None) -> bool:
        self.initialize()
        ex_models, ex_keys, ex_pairs = set(exclude_models or ()), set(exclude_keys or ()), set(exclude_pairs or ())
        from lib.key_stats import is_strict_billing_stop_admission
        from lib.llm_dispatch.provider_pin import get_pinned_provider
        with _KeyAdmission(credentials=self._credential_index,
                           billing_stops_only=not is_strict_billing_stop_admission()) as key_health, self._lock:
            scope = self._selection_scope(get_pinned_provider())
            views = []
            for idx, s in enumerate(scope):
                ok = (capability in s.capabilities and s.is_available and s.model not in ex_models
                      and s.key_name not in ex_keys and (s.key_name, s.model) not in ex_pairs
                      and not self._quota_blocks(s))
                views.append(self._slot_view(idx, s, key_admitted=bool(key_health.admits(s)) if ok else False))
            return bool(_bridge.call('dispatcher_has_capable_slots', {
                'scope': views, 'capability': str(capability),
                'prefer_model': str(prefer_model) if prefer_model else None,
                'exclude_models': sorted(ex_models), 'exclude_keys': sorted(ex_keys),
                'exclude_pairs': [[k, m] for k, m in ex_pairs], **self._index_payload(),
            }))

    def route_admission(self, prefer_model: str, capability: str = 'text') -> dict:
        if self.pick_slot(capability, prefer_model=prefer_model, strict_model=True) is not None:
            return {'admissible': True, 'holds': []}
        from lib.llm_dispatch.provider_pin import get_pinned_provider
        with self._lock:
            scope = self._selection_scope(get_pinned_provider())
            return dict(_bridge.call('dispatcher_route_admission', {
                'scope': [self._slot_view(i, s) for i, s in enumerate(scope)],
                'prefer_model': str(prefer_model or ''), 'capability': str(capability),
                'now': float(time.time()), 'picked_available': False,
                **self._index_payload(),
            }))

    def probe_quota_holds(self, *, owner_user_id: int | None = None) -> int:
        self.initialize()
        from ._credential_outage import _bound_account_id
        with self._lock:
            scope = list(self._selection_scope(None))
            plan = _bridge.call('dispatcher_filter_quota_holds', {
                'slots': [{
                    'index': i, 'cooldown_reason': str(s.cooldown_reason or ''),
                    'cooldown_until': float(s.cooldown_until),
                    'routing_owner_user_id': int(s.routing_owner_user_id or 0),
                    'routing_tenant_id': str(s.routing_tenant_id or ''),
                    'bound_account_id': _bound_account_id(s),
                    'oauth': str(s.oauth or ''),
                } for i, s in enumerate(scope)],
                'owner_user_id': owner_user_id, 'now': float(time.time()),
            })
            indices = plan.get('clear_indices') or ()
            for idx in indices:
                slot = scope[int(idx)]
                with slot._lock:
                    slot.cooldown_until = 0.0
                    slot.provider_retry_at = 0.0
                    slot.cooldown_reason = ''
        if not indices:
            return 0
        from lib.model_routing.health import HealthTarget, owner_health_registry
        for t in plan.get('clear_health_targets') or ():
            owner_health_registry(t['owner_user_id'], t['tenant_id']).clear_failure(
                HealthTarget('subscription_account', t['account_id'], t['oauth']),
                reason_prefix=t['reason_prefix'])
        logger.info('[Dispatch] fresh owner request re-opened %d subscription-quota hold(s)', len(indices))
        return len(indices)

    def responses_state_binding(self, origin_deployments, *, prefer_model=None) -> frozenset:
        origins = frozenset(origin_deployments or ())
        if not origins:
            return frozenset()
        self.initialize()
        from lib.llm_dispatch.provider_pin import get_pinned_provider
        with self._lock:
            scope = self._selection_scope(get_pinned_provider())
            pairs = _bridge.call('dispatcher_responses_state_binding', {
                'scope': [self._slot_view(i, s) for i, s in enumerate(scope)],
                'origin_deployments': sorted(origins),
                'prefer_model': str(prefer_model) if prefer_model else None,
                **self._index_payload(),
            })
            return frozenset((str(k), str(m)) for k, m in pairs)

    # ── Shared-contention gates (Rust ContentionStore) ──

    @classmethod
    def _contention_config(cls) -> dict:
        return {
            'decay_grace_s': float(cls._CONTENTION_DECAY_GRACE_S),
            'reset_grace_s': float(cls._CONTENTION_RESET_GRACE_S),
            'base_retry_s': float(cls._CONTENTION_BASE_RETRY_S),
            'probe_spacing_s': float(cls._CONTENTION_PROBE_SPACING_S),
            'max_probe_spacing_s': float(cls._CONTENTION_MAX_PROBE_SPACING_S),
            'strikes_per_spacing_step': int(cls._CONTENTION_STRIKES_PER_SPACING_STEP),
            'max_wait_slice_s': float(cls._CONTENTION_MAX_WAIT_SLICE_S),
            'max_gates': int(cls._CONTENTION_MAX_GATES),
            'window_s': float(WINDOW_S),
        }

    @classmethod
    def _contention_probe_spacing_s(cls, strikes: int) -> float:
        return float(_bridge.call('contention_probe_spacing_s', {
            'strikes': int(strikes), 'config': cls._contention_config(),
        }))

    @staticmethod
    def _contention_gates(slot) -> tuple[tuple[str, str, str], ...]:
        provider, credential, model = slot.quota_lane()
        return (provider, credential, model), (provider, '', model)

    @staticmethod
    def pacing_lane(slot) -> tuple[str, str, str]:
        return slot.quota_lane()

    def _pacing_delay(self, slot) -> float:
        from lib.http_transport.provider_pacing import shared_pacer
        return shared_pacer().admission_delay(self.pacing_lane(slot))

    def _expire_shared_contention_locked(self, now: float) -> None:
        proxy = self._get_contention_proxy()
        res = _bridge.call('contention_store_expire', {
            'handle': proxy.handle, 'config': self._contention_config(), 'now': float(now),
        })
        proxy.open_gates(res.get('opened_gates'))

    def shared_contention_rejecting_past_window(self, slot) -> bool:
        provider, credential, model = slot.quota_lane()
        with self._lock:
            proxy = self._get_contention_proxy()
            res = _bridge.call('contention_store_rejecting_past_window', {
                'handle': proxy.handle, 'config': self._contention_config(),
                'provider': provider, 'credential': credential, 'model': model,
                'now': float(time.monotonic()),
            })
            proxy.open_gates(res.get('opened_gates'))
            return bool(res.get('past_window'))

    def note_shared_contention(self, slot, *, per_credential: bool = False,
                               retry_after_s: float | None = None) -> float:
        provider, credential, model = slot.quota_lane()
        safe_ra = (float(retry_after_s)
                   if (retry_after_s is not None and math.isfinite(float(retry_after_s))) else None)
        with self._lock:
            proxy = self._get_contention_proxy()
            res = _bridge.call('contention_store_note', {
                'handle': proxy.handle, 'config': self._contention_config(),
                'provider': provider, 'credential': credential, 'model': model,
                'per_credential': bool(per_credential), 'retry_after_s': safe_ra,
                'now': float(time.monotonic()), 'max_gates': int(self._CONTENTION_MAX_GATES),
            })
            proxy.open_gates(res.get('opened_gates'))
            rg = res['gate']
            gate = (str(rg[0]), str(rg[1]), str(rg[2]))
            proxy.signal_for(gate)
        log = logger.info if res.get('info_level') else logger.debug
        log('[Dispatch] shared-project contention on %s/%s:%s — next probe %.2fs (streak %d)',
            gate[0], gate[1] or '*', gate[2], float(res['next_probe_delay']), int(res['strikes']))
        return float(res['retry_delay'])

    def reserve_shared_contention_probe(self, slot) -> _SharedContentionAdmission:
        provider, credential, model = slot.quota_lane()
        with self._lock:
            proxy = self._get_contention_proxy()
            res = _bridge.call('contention_store_reserve_probe', {
                'handle': proxy.handle, 'config': self._contention_config(),
                'provider': provider, 'credential': credential, 'model': model,
                'now': float(time.monotonic()),
            })
            proxy.open_gates(res.get('opened_gates'))
            keys = tuple((str(g[0]), str(g[1]), str(g[2])) for g in (res.get('gates') or ()))
            return _SharedContentionAdmission(
                delay_s=float(res['delay_s']), admitted=bool(res['admitted']),
                openings=tuple(proxy.signal_for(g) for g in keys),
                gates=keys, wait_s=float(res.get('wait_s') or 0.0))

    def reserve_shared_contention_probe_now(self, slot) -> _SharedContentionAdmission:
        provider, credential, model = slot.quota_lane()
        with self._lock:
            proxy = self._get_contention_proxy()
            res = _bridge.call('contention_store_reserve_probe_now', {
                'handle': proxy.handle, 'config': self._contention_config(),
                'provider': provider, 'credential': credential, 'model': model,
                'now': float(time.monotonic()),
            })
            proxy.open_gates(res.get('opened_gates'))
            return _SharedContentionAdmission(delay_s=float(res['delay_s']), admitted=bool(res['admitted']))

    def note_shared_success(self, slot, *, admitted_at: float) -> bool:
        provider, credential, model = slot.quota_lane()
        with self._lock:
            proxy = self._get_contention_proxy()
            res = _bridge.call('contention_store_note_success', {
                'handle': proxy.handle, 'config': self._contention_config(),
                'provider': provider, 'credential': credential, 'model': model,
                'admitted_at': float(admitted_at), 'now': float(time.monotonic()),
            })
            proxy.open_gates(res.get('opened_gates'))
        for rec in res.get('recovered') or ():
            rg = rec['gate']
            logger.info('[Dispatch] shared-project contention on %s/%s:%s opened by a success '
                        '%.1fs after its last rejection (streak %d)',
                        rg[0], rg[1] or '*', rg[2], float(rec['elapsed_s']), int(rec['strikes']))
        return bool(res.get('any_opened'))

    def get_shared_contention_info(self) -> list[dict]:
        self.initialize()
        with self._lock:
            proxy = self._get_contention_proxy()
            res = _bridge.call('contention_store_info', {
                'handle': proxy.handle, 'config': self._contention_config(),
                'now': float(time.monotonic()),
            })
            proxy.open_gates(res.get('opened_gates'))
            return list(res.get('rows') or ())

    # ── Cooldown / Hold / Sticky / Summaries ──

    def _cooling_summary_rpc(self, capability: str, exclude_models, exclude_keys, exclude_pairs) -> dict:
        self.initialize()
        from lib.llm_dispatch.provider_pin import get_pinned_provider
        with self._lock:
            scope = self._selection_scope(get_pinned_provider())
            return dict(_bridge.call('dispatcher_cooling_cause_summary', {
                'scope': [self._slot_view(i, s) for i, s in enumerate(scope)],
                'capability': str(capability),
                'exclude_models': sorted(exclude_models or ()),
                'exclude_keys': sorted(exclude_keys or ()),
                'exclude_pairs': [[k, m] for k, m in (exclude_pairs or ())],
                'now': float(time.time()),
            }))

    def cooling_cause_summary(self, capability: str = 'text', exclude_models=None,
                              exclude_keys=None, exclude_pairs=None) -> set:
        return set(self._cooling_summary_rpc(
            capability, exclude_models, exclude_keys, exclude_pairs).get('causes') or ())

    def dominant_cooldown_cause(self, capability: str = 'text', exclude_models=None,
                                exclude_keys=None, exclude_pairs=None) -> str:
        causes = self.cooling_cause_summary(
            capability, exclude_models=exclude_models,
            exclude_keys=exclude_keys, exclude_pairs=exclude_pairs)
        return str(_bridge.call('dispatcher_dominant_cause', {'causes': sorted(str(c) for c in causes)}))

    def provider_hold(self, capability: str = 'text', *, exclude_models=None,
                      exclude_keys=None, exclude_pairs=None, prefer_model=None) -> dict | None:
        self.initialize()
        from lib.llm_dispatch.provider_pin import get_pinned_provider
        with self._lock:
            scope = self._selection_scope(get_pinned_provider())
            res = _bridge.call('dispatcher_provider_hold', {
                'scope': [self._slot_view(i, s) for i, s in enumerate(scope)],
                'capability': str(capability),
                'prefer_model': str(prefer_model) if prefer_model else None,
                'exclude_models': sorted(exclude_models or ()),
                'exclude_keys': sorted(exclude_keys or ()),
                'exclude_pairs': [[k, m] for k, m in (exclude_pairs or ())],
                'now': float(time.time()), **self._index_payload(),
            })
            return dict(res) if isinstance(res, dict) else None

    def sticky_cooldown_remaining_s(self, conv_id: str, prefer_model=None,
                                    *, exclude_keys=None, exclude_pairs=None):
        if not conv_id:
            return None
        sticky_affinity = get_preferred_key(conv_id, route_key=str(prefer_model or 'cap:text'))
        if not sticky_affinity:
            return None
        from lib.llm_dispatch.provider_pin import get_pinned_provider
        with self._lock:
            scope = self._selection_scope(get_pinned_provider())
            res = _bridge.call('dispatcher_sticky_cooldown_remaining', {
                'scope': [self._slot_view(i, s) for i, s in enumerate(scope)],
                'sticky_affinity': str(sticky_affinity),
                'prefer_model': str(prefer_model) if prefer_model else None,
                'exclude_keys': sorted(exclude_keys or ()),
                'exclude_pairs': [[k, m] for k, m in (exclude_pairs or ())],
                'now': float(time.time()), **self._index_payload(),
            })
            if not isinstance(res, dict):
                return None
            held_slot, remaining = scope[int(res['slot_index'])], float(res['remaining_s'])
        with _KeyAdmission(credentials=self._credential_index) as key_health:
            if self._quota_blocks(held_slot) or not key_health.admits(held_slot):
                return None
        return (remaining, sticky_affinity)

    def summarize_slots(self, capability: str | None = None) -> str:
        self.initialize()
        from lib.llm_dispatch.provider_pin import get_pinned_provider
        with self._lock:
            rows = []
            for s in self._selection_scope(get_pinned_provider()):
                sc = s.score()
                rows.append({
                    'key_name': str(s.key_name), 'model': str(s.model),
                    'capabilities': sorted(s.capabilities),
                    'current_rpm_usage': float(s.current_rpm_usage),
                    'rpm_limit': float(s.rpm_limit), 'inflight': int(s.inflight),
                    'consecutive_errors': int(s.consecutive_errors),
                    'score': float(sc) if math.isfinite(sc) else None,
                })
        return str(_bridge.call('dispatcher_summarize_slots', {
            'slots': rows, 'capability': capability,
        }))

    def get_slots_info(self) -> list[dict]:
        self.initialize()
        rows = []
        for s in self.slots:
            sc = s.score()
            rows.append({
                'owner_user_id': int(s.routing_owner_user_id or 0),
                'key_name': str(s.key_name), 'model': str(s.model),
                'capabilities': sorted(s.capabilities),
                'rpm_limit': float(s.rpm_limit), 'current_rpm_usage': float(s.current_rpm_usage),
                'rpm_headroom': float(s.rpm_headroom), 'latency_ema': float(s.latency_ema),
                'ttft_ema': float(s.ttft_ema), 'throughput_ema': float(s.throughput_ema),
                'inflight': int(s.inflight), 'consecutive_errors': int(s.consecutive_errors),
                'success_rate': float(s.success_rate), 'total_requests': int(s.total_requests),
                'total_errors': int(s.total_errors), 'contention_errors': int(s.contention_errors),
                'gateway_errors': int(s.gateway_errors), 'requests_5h': int(s.requests_5h),
                'provider_id': str(s.provider_id), 'base_url': str(s.base_url),
                'is_available': bool(s.is_available), 'cooldown_until': float(s.cooldown_until),
                'cooldown_reason': str(s.cooldown_reason),
                'last_success_time': float(s.last_success_time),
                'last_error_time': float(s.last_error_time),
                'last_error_msg': str(s.last_error_msg),
                'score': float(sc) if math.isfinite(sc) else None,
            })
        out = _bridge.call('dispatcher_format_slots_info', {'slots': rows})
        for row in out:
            if row.get('score') is None:
                row['score'] = float('inf')
        return out
