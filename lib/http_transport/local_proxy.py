"""Machine proxy integration for outbound egress (docs/NETWORK.md).

URL/external classification, rule matching, verdict/explanation/repair formatting,
and runtime config listener injection live in pure Rust
(`tofu_server_platform::http_transport::proxy_control`).
"""
from __future__ import annotations

import os
import socket
import threading
import time
from dataclasses import asdict, dataclass, field

from lib.log import audit_log, get_logger
from lib.network_routes import ProbeResult, Route
from lib.http_transport.proxy_rotation import (
    LocalController, MihomoController, NodeProbe, discover_local_controller,
)
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = [
    'EgressExplanation', 'FallbackState', 'LISTENER_NAME', 'LISTENER_PORT',
    'LISTENER_URL', 'MachineEgressError', 'RepairReport', 'RuleDecision',
    'explain', 'fallback_route', 'note_route_exhaustion', 'repair', 'reset',
]

LISTENER_NAME = 'tofu-egress'
LISTENER_PORT = 17895
LISTENER_URL = f'http://127.0.0.1:{LISTENER_PORT}'
_LISTEN_ADDRESS = '127.0.0.1'
_LISTENER_READY_TIMEOUT_S = 3.0
_LISTENER_POLL_S = 0.1
_GROUP_REJECT = frozenset({'REJECT', 'REJECT-DROP', 'REJECT-TINYGIF'})


class MachineEgressError(RuntimeError):
    """The machine proxy cannot be explained or repaired."""


@dataclass(frozen=True)
class RuleDecision:
    index: int
    type: str
    payload: str
    proxy: str
    uncertain: bool = False

    @property
    def direct(self) -> bool: return self.proxy.upper() == 'DIRECT'
    @property
    def reject(self) -> bool: return self.proxy.upper() in _GROUP_REJECT
    def as_dict(self) -> dict: return asdict(self)


@dataclass
class EgressExplanation:
    target_url: str
    host: str
    controller: str
    rule: 'RuleDecision | None' = None
    direct_ok: bool = False
    direct_detail: str = ''
    group: str = ''
    group_type: str = ''
    group_ok: bool = False
    group_detail: str = ''
    fallback_group: str = ''
    fallback_ok: bool = False
    fallback_detail: str = ''
    verdict: str = 'unknown'
    detail: str = ''

    def as_dict(self) -> dict:
        data = asdict(self)
        data['rule'] = self.rule.as_dict() if self.rule else None
        return data


@dataclass
class RepairReport:
    target_url: str
    host: str
    controller: str
    rule: dict = field(default_factory=dict)
    group: str = ''
    fallback_group: str = ''
    direct_ok: bool = False
    group_ok: bool = False
    fallback_ok: bool = False
    listener: bool = False
    verified: bool = False
    dry_run: bool = False
    verdict: str = ''
    detail: str = ''

    @property
    def ok(self) -> bool: return self.verified

    def as_dict(self) -> dict:
        data = asdict(self)
        data['rule'] = dict(self.rule)
        return data


@dataclass(frozen=True)
class FallbackState:
    proxy_url: str = field(repr=False)
    group: str = ''
    generation: int = 0


_state_lock = threading.Lock()
_listener_lock = threading.Lock()
_fallback: 'FallbackState | None' = None
_inflight: set[str] = set()
_generation = 0


def _classify_url(url: str) -> dict:
    return _rust_call('http_transport.egress_classify_url', {'url': str(url or '')})


def _origin(url: str) -> str: return str(_classify_url(url)['origin'])
def _host(url: str) -> str: return str(_classify_url(url)['host'])
def _is_external(url: str) -> bool: return bool(_classify_url(url)['is_external'])


def _http_url(url: str) -> str:
    info = _classify_url(url)
    if info.get('http_url_error'):
        raise MachineEgressError(info['http_url_error'])
    return str(info['http_url'])


def _probe(url: str, route: Route) -> ProbeResult:
    from lib.network_routes import probe_route
    return probe_route(_http_url(url), route)


def _discover(controller: 'MihomoController | None',
              config_path: 'str | None') -> 'tuple[MihomoController, str]':
    if controller is not None:
        return controller, config_path or ''
    try:
        found: LocalController = discover_local_controller()
    except Exception as error:
        raise MachineEgressError(str(error)) from None
    return MihomoController(found.base_url, found.secret), config_path or found.config_path


def explain(url: str, *, controller: 'MihomoController | None' = None,
            config_path: 'str | None' = None, probe=_probe) -> EgressExplanation:
    """Read the local proxy's rule/group decision and probe each layer."""
    url_info = _classify_url(url)
    if url_info.get('http_url_error'):
        raise MachineEgressError(url_info['http_url_error'])
    host = str(url_info['host'])
    if not host:
        raise MachineEgressError(f'target has no host: {url!r}')
    http_url = str(url_info['http_url'])

    controller, config_path = _discover(controller, config_path)
    matched = _rust_call('http_transport.egress_match_rules', {
        'rules': controller.rules(), 'proxies': controller.proxies(), 'host': host,
    }, sanitize=True)
    rule_dict = matched.get('rule')
    group, fallback_group = str(matched['group']), str(matched['fallback_group'])

    direct = probe(url, Route('direct', 'direct', 'direct'))
    group_probe = controller.probe_node(group, http_url) if matched['should_probe_group'] else None
    fb_probe = (controller.probe_node(fallback_group, http_url)
                if matched['should_probe_fallback'] else None)

    v = _rust_call('http_transport.egress_evaluate_explanation', {
        'rule': rule_dict, 'direct_ok': bool(direct.ok),
        'direct_verdict': str(direct.verdict or ''), 'direct_latency_ms': direct.latency_ms,
        'group': group, 'group_probed': group_probe is not None,
        'group_ok': bool(group_probe and group_probe.ok),
        'group_probe_detail': group_probe.detail if group_probe else '',
        'fallback_group': fallback_group, 'fallback_probed': fb_probe is not None,
        'fallback_ok': bool(fb_probe and fb_probe.ok),
        'fallback_probe_detail': fb_probe.detail if fb_probe else '',
    }, sanitize=True)
    return EgressExplanation(
        target_url=url, host=host, controller=controller.base_url,
        rule=RuleDecision(**rule_dict) if rule_dict else None,
        direct_ok=bool(direct.ok), direct_detail=v['direct_detail'],
        group=group, group_type=str(matched['group_type']),
        group_ok=bool(v['group_ok']), group_detail=v['group_detail'],
        fallback_group=fallback_group, fallback_ok=bool(v['fallback_ok']),
        fallback_detail=v['fallback_detail'], verdict=v['verdict'], detail=v['detail'],
    )


def _listener_ready() -> bool:
    try:
        with socket.create_connection((_LISTEN_ADDRESS, LISTENER_PORT), timeout=1.0):
            return True
    except OSError:
        return False


def _transform_config(config_path: str, group: str = '') -> tuple[str, str]:
    import yaml

    if not config_path or not os.path.isfile(config_path):
        raise MachineEgressError('the running proxy has no readable config file')
    with open(config_path, 'r', encoding='utf-8') as handle:
        config = yaml.safe_load(handle) or {}
    if not isinstance(config, dict):
        raise MachineEgressError(f'{config_path} is not a mapping')
    out = _rust_call('http_transport.egress_transform_config', {
        'config': config, 'group': group, 'listener_name': LISTENER_NAME,
        'listen_address': _LISTEN_ADDRESS, 'listener_port': LISTENER_PORT,
        'default_listener_url': LISTENER_URL,
    }, sanitize=True)
    payload = (yaml.safe_dump(out['updated_config'], allow_unicode=True, sort_keys=False)
               if out.get('updated_config') is not None else '')
    return str(out['listener_url']), payload


def _restore_runtime_state(controller: 'MihomoController', extracted: dict) -> None:
    for name, node in (extracted.get('selections') or {}).items():
        try:
            if str(controller.group(name).get('now') or '') != node:
                controller.select(name, node)
        except Exception as error:
            logger.warning('[MachineEgress] could not restore selection %r -> %r: %s', name, node, error)
    fields = extracted.get('patch_fields') or {}
    if fields:
        try:
            controller.patch_config(**fields)
        except Exception as error:
            logger.debug('[MachineEgress] runtime restore failed: %s', error)


def _ensure_listener(controller: 'MihomoController', config_path: str,
                     group: str, verify) -> 'str | None':
    with _listener_lock:
        listener_url, payload = _transform_config(config_path, group)
        if _listener_ready() and verify(listener_url):
            return listener_url
        extracted = _rust_call('http_transport.egress_extract_runtime_restore', {
            'proxies': controller.proxies(), 'runtime': controller.config(),
        }, sanitize=True)
        controller.put_config(payload)
        _restore_runtime_state(controller, extracted)
        deadline = time.monotonic() + _LISTENER_READY_TIMEOUT_S
        while time.monotonic() < deadline:
            if _listener_ready():
                return listener_url if verify(listener_url) else None
            time.sleep(_LISTENER_POLL_S)
        return None


def _activate(group: str, proxy_url: str = LISTENER_URL) -> None:
    global _fallback, _generation
    with _state_lock:
        _generation += 1
        _fallback = FallbackState(proxy_url=proxy_url, group=group, generation=_generation)


def fallback_route(url: str, *, priority: int = 0) -> 'Route | None':
    state = _fallback
    if state is None or not _is_external(url):
        return None
    return Route(route_id=f'machine:g{state.generation}',
                 label=f'local proxy fallback ({state.group})',
                 mode='proxy', priority=priority, proxy_url=state.proxy_url)


def repair(url: str, *, dry_run: bool = False, controller: 'MihomoController | None' = None,
           config_path: 'str | None' = None, probe=_probe) -> RepairReport:
    """Explain and repair one origin through the machine proxy."""
    controller, config_path = _discover(controller, config_path)
    explanation = explain(url, controller=controller, config_path=config_path, probe=probe)
    report = RepairReport(
        target_url=url, host=explanation.host, controller=explanation.controller,
        rule=explanation.rule.as_dict() if explanation.rule else {},
        group=explanation.group, fallback_group=explanation.fallback_group,
        direct_ok=explanation.direct_ok, group_ok=explanation.group_ok,
        fallback_ok=explanation.fallback_ok, dry_run=bool(dry_run),
        verdict=explanation.verdict, detail=explanation.detail)
    if (not explanation.direct_ok and explanation.fallback_group and explanation.fallback_ok
            and not (explanation.rule and explanation.rule.reject) and not dry_run):
        listener_url = _ensure_listener(
            controller, config_path, explanation.fallback_group,
            lambda proxy_url: bool(probe(url, Route(
                'machine:listener', 'local proxy fallback', 'proxy', proxy_url=proxy_url)).ok))
        if listener_url:
            report.listener = report.verified = True
            _activate(explanation.fallback_group, listener_url)
    finalized = _rust_call('http_transport.egress_finalize_repair', {
        **report.as_dict(), 'explanation_verdict': explanation.verdict,
    }, sanitize=True)
    report.verdict = finalized['verdict']
    logger.info('[MachineEgress] %s', finalized['summary'])
    try:
        audit_log('machine_egress_repair', **report.as_dict())
    except Exception as error:
        logger.debug('[MachineEgress] audit write failed: %s', error)
    return report


def _repair_worker(url: str) -> None:
    key = _origin(url)
    try:
        repair(url)
    except MachineEgressError as error:
        logger.debug('[MachineEgress] unavailable for %s: %s', _host(url), error)
    except Exception as error:
        logger.warning('[MachineEgress] repair failed for %s: %s', _host(url), error)
    finally:
        with _state_lock:
            _inflight.discard(key)


def note_route_exhaustion(url: str) -> None:
    try:
        if not _is_external(url):
            return
        with _state_lock:
            if _fallback is not None:
                return
            key = _origin(url)
            if key in _inflight:
                return
            _inflight.add(key)
        threading.Thread(target=_repair_worker, args=(url,), daemon=True,
                         name=f'machine-egress-{len(_inflight)}').start()
    except Exception as error:
        logger.debug('[MachineEgress] cannot start repair for %s: %s', url, error)


def reset() -> None:
    global _fallback, _generation
    with _state_lock:
        _fallback = None
        _generation = 0
        _inflight.clear()
