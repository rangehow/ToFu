"""Machine proxy integration for outbound egress (docs/NETWORK.md).

Responsibility: connect the shared route authority to the proxy control plane
that actually runs on this machine (mihomo/Clash external-controller). When a
real request cannot connect through any configured route, explain which rule,
group and node the local proxy chose and repair the layer that failed:

* a Selector whose current node is dead is rotated by the existing
  ``proxy_rotation`` action;
* a destination the rule sends DIRECT (or through a dead group) while the
  default proxy group can reach it gets a Tofu-owned loopback listener bound
  to that group. ``lib.proxy`` includes the listener as an ordinary route, so
  the existing connect-only failover uses it.

The user's proxy configuration file is never written. The fallback listener is
injected into the running process through ``PUT /configs`` with a payload
built from that same file; it disappears when the proxy restarts and is
re-provisioned on demand. The controller is loopback-only and its secret never
enters logs or audit records.

Entry points: ``explain``, ``repair``, ``note_route_exhaustion``,
``fallback_route``. Dependencies: ``proxy_rotation`` (controller client and
node rotation), ``network_routes`` (probe and ``Route``).
"""
from __future__ import annotations

import ipaddress
import os
import re
import socket
import threading
import time
import urllib.parse
from dataclasses import dataclass, field

from lib.log import audit_log, get_logger
from lib.network_routes import ProbeResult, Route
from lib.http_transport.proxy_rotation import (
    LocalController,
    MihomoController,
    NodeProbe,
    discover_local_controller,
)

logger = get_logger(__name__)

__all__ = [
    'EgressExplanation', 'FallbackState', 'LISTENER_NAME', 'LISTENER_PORT',
    'LISTENER_URL', 'MachineEgressError', 'RepairReport', 'RuleDecision',
    'explain', 'fallback_route', 'note_route_exhaustion', 'repair', 'reset',
]

# The loopback identity Tofu owns inside the machine proxy.  It is a product
# endpoint, not a user setting: one name and one port, so a repeated repair
# finds its own listener instead of creating another.
LISTENER_NAME = 'tofu-egress'
LISTENER_PORT = 17895
LISTENER_URL = f'http://127.0.0.1:{LISTENER_PORT}'
_LISTEN_ADDRESS = '127.0.0.1'
_LISTENER_READY_TIMEOUT_S = 3.0
_LISTENER_POLL_S = 0.1

# Rule types whose match can be decided from the host alone.  Anything else
# (GeoIP, RuleSet, GeoSite, process rules, ...) may match before a later
# simple rule, so a decision reached after one is marked uncertain.
_SIMPLE_RULE_TYPES = frozenset({'Domain', 'DomainSuffix', 'DomainKeyword', 'DomainRegex', 'Match'})
_GROUP_DIRECT = frozenset({'DIRECT', 'REJECT', 'REJECT-DROP', 'REJECT-TINYGIF'})
_GROUP_REJECT = frozenset({'REJECT', 'REJECT-DROP', 'REJECT-TINYGIF'})
_SELECTOR = 'Selector'


class MachineEgressError(RuntimeError):
    """The machine proxy cannot be explained or repaired."""


@dataclass(frozen=True)
class RuleDecision:
    """The local proxy rule that decides one destination."""

    index: int
    type: str
    payload: str
    proxy: str
    uncertain: bool = False

    @property
    def direct(self) -> bool:
        return self.proxy.upper() == 'DIRECT'

    @property
    def reject(self) -> bool:
        return self.proxy.upper() in _GROUP_REJECT

    def as_dict(self) -> dict:
        return {
            'index': self.index,
            'type': self.type,
            'payload': self.payload,
            'proxy': self.proxy,
            'uncertain': self.uncertain,
        }


@dataclass
class EgressExplanation:
    """Why the machine proxy does or does not reach one target."""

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
        return {
            'target_url': self.target_url,
            'host': self.host,
            'controller': self.controller,
            'rule': self.rule.as_dict() if self.rule else None,
            'direct_ok': self.direct_ok,
            'direct_detail': self.direct_detail,
            'group': self.group,
            'group_type': self.group_type,
            'group_ok': self.group_ok,
            'group_detail': self.group_detail,
            'fallback_group': self.fallback_group,
            'fallback_ok': self.fallback_ok,
            'fallback_detail': self.fallback_detail,
            'verdict': self.verdict,
            'detail': self.detail,
        }


@dataclass
class RepairReport:
    """One repair attempt; also the audit record."""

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
    def ok(self) -> bool:
        return self.verified

    def as_dict(self) -> dict:
        return {
            'target_url': self.target_url,
            'host': self.host,
            'controller': self.controller,
            'rule': dict(self.rule),
            'group': self.group,
            'fallback_group': self.fallback_group,
            'direct_ok': self.direct_ok,
            'group_ok': self.group_ok,
            'fallback_ok': self.fallback_ok,
            'listener': self.listener,
            'verified': self.verified,
            'dry_run': self.dry_run,
            'verdict': self.verdict,
            'detail': self.detail,
        }


@dataclass(frozen=True)
class FallbackState:
    """The verified listener route this process may add to a request plan."""

    proxy_url: str = field(repr=False)  # may carry the machine proxy's credentials
    group: str = ''
    generation: int = 0


_state_lock = threading.Lock()
_listener_lock = threading.Lock()
_fallback: 'FallbackState | None' = None
_inflight: set[str] = set()
_generation = 0


def _origin(url: str) -> str:
    parts = urllib.parse.urlsplit(url)
    scheme = {'ws': 'http', 'wss': 'https'}.get(parts.scheme, parts.scheme)
    host = (parts.hostname or '').lower()
    if not host:
        return ''
    authority = f'[{host}]' if ':' in host else host
    port = parts.port or (443 if scheme == 'https' else 80)
    return f'{scheme}://{authority}:{port}'


def _host(url: str) -> str:
    return (urllib.parse.urlsplit(url).hostname or '').lower()


def _http_url(url: str) -> str:
    """Probe WebSocket destinations through their HTTP(S) TLS origin."""
    parts = urllib.parse.urlsplit(url)
    scheme = {'ws': 'http', 'wss': 'https'}.get(parts.scheme, parts.scheme)
    if scheme not in ('http', 'https'):
        raise MachineEgressError(f'{url!r} is not an HTTP(S)/WebSocket target')
    return urllib.parse.urlunsplit((scheme, parts.netloc, parts.path or '/', '', ''))


def _is_external(url: str) -> bool:
    host = _host(url)
    if not host or host == 'localhost' or host.endswith(('.local', '.internal', '.lan', '.home')):
        return False
    try:
        address = ipaddress.ip_address(host)
    except ValueError:
        return '.' in host
    return not (address.is_loopback or address.is_link_local or address.is_private)


def _probe(url: str, route: Route) -> ProbeResult:
    from lib.network_routes import probe_route

    return probe_route(_http_url(url), route)


def _probe_detail(result: ProbeResult) -> str:
    latency = f' {int(result.latency_ms)} ms' if result.latency_ms else ''
    return f'{result.verdict or ("ok" if result.ok else "failed")}{latency}'


def _discover(controller: 'MihomoController | None',
              config_path: 'str | None') -> 'tuple[MihomoController, str]':
    if controller is not None:
        return controller, config_path or ''
    try:
        found: LocalController = discover_local_controller()
    except Exception as error:
        raise MachineEgressError(str(error)) from None
    return MihomoController(found.base_url, found.secret), config_path or found.config_path


def _rule_matches(rule: dict, host: str) -> bool:
    kind = str(rule.get('type') or '')
    payload = str(rule.get('payload') or '').strip()
    if kind == 'Domain':
        return host == payload.lower()
    if kind == 'DomainSuffix':
        suffix = payload.lower()
        return bool(suffix) and (host == suffix or host.endswith('.' + suffix))
    if kind == 'DomainKeyword':
        return bool(payload) and payload.lower() in host
    if kind == 'DomainRegex':
        try:
            return re.search(payload, host) is not None
        except re.error:
            return False
    if kind == 'Match':
        return True
    return False


def _match_rule(rules: list, host: str) -> 'RuleDecision | None':
    """The first decidable matching rule; a prior opaque rule marks it uncertain."""
    uncertain = False
    for index, rule in enumerate(rules):
        kind = str(rule.get('type') or '')
        if kind not in _SIMPLE_RULE_TYPES:
            uncertain = True
            continue
        if not _rule_matches(rule, host):
            continue
        return RuleDecision(
            index=int(rule.get('index', index)),
            type=kind,
            payload=str(rule.get('payload') or ''),
            proxy=str(rule.get('proxy') or ''),
            uncertain=uncertain,
        )
    return None


def _default_group(rules: list) -> str:
    """The group the final Match rule sends unmatched traffic through."""
    for rule in reversed(rules):
        if str(rule.get('type') or '') != 'Match':
            continue
        proxy = str(rule.get('proxy') or '')
        return '' if proxy.upper() in _GROUP_DIRECT else proxy
    return ''


def _group_info(proxies: dict, name: str) -> dict:
    info = proxies.get(name)
    return info if isinstance(info, dict) else {}


def _probe_proxy(controller: 'MihomoController', proxies: dict, name: str,
                 url: str) -> 'NodeProbe | None':
    if not name or name.upper() in _GROUP_DIRECT or not _group_info(proxies, name):
        return None
    return controller.probe_node(name, _http_url(url))


def _verdict(explanation: EgressExplanation) -> str:
    if explanation.rule is not None and explanation.rule.reject:
        return 'rule_rejected'
    if explanation.group_ok:
        return 'proxy_ok'
    if explanation.rule is not None and explanation.rule.direct and not explanation.direct_ok:
        return 'rule_direct_dead' if explanation.fallback_ok else 'direct_dead'
    if explanation.direct_ok and not explanation.group:
        return 'direct_ok'
    if explanation.fallback_ok:
        return 'fallback_available'
    return 'no_working_egress'


def _explanation_detail(explanation: EgressExplanation) -> str:
    rule = explanation.rule
    if rule is None:
        head = 'no decidable proxy rule matches this host'
    else:
        head = (f'rule {rule.index} {rule.type} {rule.payload!r} sends it to '
                f'{rule.proxy!r}' + (' (a prior rule type was not evaluated)' if rule.uncertain else ''))
    parts = [head, f'direct: {explanation.direct_detail or "not probed"}']
    if explanation.group:
        parts.append(f'group {explanation.group!r}: {explanation.group_detail or "not probed"}')
    if explanation.fallback_group and explanation.fallback_group != explanation.group:
        parts.append(f'group {explanation.fallback_group!r}: '
                     f'{explanation.fallback_detail or "not probed"}')
    return '; '.join(parts)


def explain(url: str, *, controller: 'MihomoController | None' = None,
            config_path: 'str | None' = None,
            probe=_probe) -> EgressExplanation:
    """Read the local proxy's rule/group decision and probe each layer."""
    _http_url(url)  # reject non-HTTP(S)/WebSocket targets before any I/O
    host = _host(url)
    if not host:
        raise MachineEgressError(f'target has no host: {url!r}')
    controller, config_path = _discover(controller, config_path)
    rules = controller.rules()
    proxies = controller.proxies()
    match = _match_rule(rules, host)
    fallback_group = _default_group(rules)
    explanation = EgressExplanation(
        target_url=url, host=host, controller=controller.base_url, rule=match,
        group=match.proxy if match and not match.direct and not match.reject else '',
        fallback_group=fallback_group,
    )
    if explanation.group:
        explanation.group_type = str(_group_info(proxies, explanation.group).get('type') or '')
    direct = probe(url, Route('direct', 'direct', 'direct'))
    explanation.direct_ok = bool(direct.ok)
    explanation.direct_detail = _probe_detail(direct)
    if explanation.group:
        group_probe = _probe_proxy(controller, proxies, explanation.group, url)
        explanation.group_ok = bool(group_probe and group_probe.ok)
        explanation.group_detail = ('ok' if group_probe and group_probe.ok
                                    else (group_probe.detail if group_probe else 'unknown proxy'))
    if fallback_group and fallback_group != explanation.group:
        fallback_probe = _probe_proxy(controller, proxies, fallback_group, url)
        explanation.fallback_ok = bool(fallback_probe and fallback_probe.ok)
        explanation.fallback_detail = ('ok' if fallback_probe and fallback_probe.ok
                                       else (fallback_probe.detail if fallback_probe else 'not a group'))
    explanation.verdict = _verdict(explanation)
    explanation.detail = _explanation_detail(explanation)
    return explanation


def _listener_ready() -> bool:
    try:
        with socket.create_connection((_LISTEN_ADDRESS, LISTENER_PORT), timeout=1.0):
            return True
    except OSError:
        return False


def _read_config(config_path: str) -> dict:
    import yaml

    if not config_path or not os.path.isfile(config_path):
        raise MachineEgressError('the running proxy has no readable config file')
    with open(config_path, 'r', encoding='utf-8') as handle:
        config = yaml.safe_load(handle) or {}
    if not isinstance(config, dict):
        raise MachineEgressError(f'{config_path} is not a mapping')
    return config


def _listener_payload(config_path: str, group: str) -> str:
    """A full runtime config with our listener added; the file is only read."""
    import yaml

    config = _read_config(config_path)
    listeners = [item for item in (config.get('listeners') or [])
                 if isinstance(item, dict) and item.get('name') != LISTENER_NAME]
    listeners.append({
        'name': LISTENER_NAME,
        'type': 'mixed',
        'listen': _LISTEN_ADDRESS,
        'port': LISTENER_PORT,
        'proxy': group,
    })
    config['listeners'] = listeners
    return yaml.safe_dump(config, allow_unicode=True, sort_keys=False)


def _listener_url(config_path: str) -> str:
    """The listener endpoint with the proxy's own authentication, if any.

    Mihomo applies the global ``authentication`` list to inbound listeners.
    Credentials travel only in the route's proxy URL; ``Route`` omits that
    field from repr and audit metadata.
    """
    for entry in _read_config(config_path).get('authentication') or ():
        if isinstance(entry, str) and ':' in entry:
            user, password = entry.split(':', 1)
            return (f'http://{urllib.parse.quote(user, safe="")}:'
                    f'{urllib.parse.quote(password, safe="")}@'
                    f'{_LISTEN_ADDRESS}:{LISTENER_PORT}')
    return LISTENER_URL


def _selector_selections(controller: 'MihomoController') -> dict:
    selections = {}
    for name, info in controller.proxies().items():
        if str((info or {}).get('type') or '') == _SELECTOR and (info or {}).get('now'):
            selections[name] = str(info['now'])
    return selections


def _restore_selections(controller: 'MihomoController', selections: dict) -> None:
    for name, node in selections.items():
        try:
            if str(controller.group(name).get('now') or '') != node:
                controller.select(name, node)
        except Exception as error:
            logger.warning('[MachineEgress] could not restore selection %r -> %r: %s',
                           name, node, error)


def _restore_runtime(controller: 'MihomoController', runtime: dict) -> None:
    """Restore runtime-only mode/log-level a payload reload resets."""
    fields = {}
    if runtime.get('mode'):
        fields['mode'] = runtime['mode']
    if runtime.get('log-level'):
        fields['log-level'] = runtime['log-level']
    if not fields:
        return
    try:
        controller.patch_config(**fields)
    except Exception as error:
        logger.debug('[MachineEgress] runtime restore failed: %s', error)


def _ensure_listener(controller: 'MihomoController', config_path: str,
                     group: str, verify) -> 'str | None':
    """Inject the group-bound listener into the running proxy, never its file.

    Returns the verified listener URL, or None. A port that answers but cannot
    carry the target is not ours (or points at a dead group), so it does not
    suppress provisioning.
    """
    with _listener_lock:
        listener_url = _listener_url(config_path)
        if _listener_ready() and verify(listener_url):
            return listener_url
        payload = _listener_payload(config_path, group)
        selections = _selector_selections(controller)
        runtime = controller.config()
        controller.put_config(payload)
        _restore_selections(controller, selections)
        _restore_runtime(controller, runtime)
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
        _fallback = FallbackState(proxy_url=proxy_url, group=group,
                                  generation=_generation)


def fallback_route(url: str, *, priority: int = 0) -> 'Route | None':
    """The verified listener as an ordinary route candidate, or None."""
    state = _fallback
    if state is None or not _is_external(url):
        return None
    return Route(
        route_id=f'machine:g{state.generation}',
        label=f'local proxy fallback ({state.group})',
        mode='proxy',
        priority=priority,
        proxy_url=state.proxy_url,
    )


def _listener_verified(url: str, probe, proxy_url: str) -> bool:
    route = Route('machine:listener', 'local proxy fallback', 'proxy',
                  proxy_url=proxy_url)
    result = probe(url, route)
    return bool(result.ok)


def repair(url: str, *, dry_run: bool = False, controller: 'MihomoController | None' = None,
           config_path: 'str | None' = None, probe=_probe) -> RepairReport:
    """Explain and repair one origin through the machine proxy."""
    controller, config_path = _discover(controller, config_path)
    explanation = explain(url, controller=controller, config_path=config_path, probe=probe)
    report = RepairReport(
        target_url=url,
        host=explanation.host,
        controller=explanation.controller,
        rule=explanation.rule.as_dict() if explanation.rule else {},
        group=explanation.group,
        fallback_group=explanation.fallback_group,
        direct_ok=explanation.direct_ok,
        group_ok=explanation.group_ok,
        fallback_ok=explanation.fallback_ok,
        dry_run=bool(dry_run),
        verdict=explanation.verdict,
        detail=explanation.detail,
    )
    if (not explanation.direct_ok and explanation.fallback_group
            and explanation.fallback_ok
            and not (explanation.rule and explanation.rule.reject)):
        if dry_run:
            report.listener = False
        else:
            listener_url = _ensure_listener(
                controller, config_path, explanation.fallback_group,
                lambda proxy_url: _listener_verified(url, probe, proxy_url))
            if listener_url:
                report.listener = True
                report.verified = True
                _activate(explanation.fallback_group, listener_url)
    if report.verified:
        report.verdict = 'repaired'
    elif report.listener:
        report.verdict = 'listener_unverified'
    else:
        report.verdict = explanation.verdict
    logger.info('[MachineEgress] %s', _repair_summary(report))
    _audit(report)
    return report


def _repair_summary(report: RepairReport) -> str:
    parts = [f'{report.target_url} via {report.controller}']
    if report.rule:
        parts.append(f"rule {report.rule.get('type')} {report.rule.get('payload')!r} -> "
                     f"{report.rule.get('proxy')!r}")
    parts.append(f'direct={"ok" if report.direct_ok else "dead"}')
    parts.append(f'group {report.group or "-"}={"ok" if report.group_ok else "dead"}')
    parts.append(f'fallback {report.fallback_group or "-"}={"ok" if report.fallback_ok else "dead"}')
    if report.listener:
        parts.append('listener provisioned' if report.verified else 'listener unverified')
    return '; '.join(parts)


def _audit(report: RepairReport) -> None:
    try:
        audit_log('machine_egress_repair', **report.as_dict())
    except Exception as error:
        logger.debug('[MachineEgress] audit write failed: %s', error)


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
    """Request a background repair after every route failed before delivery.

    Never raises and never delays the caller's typed failure: the next request
    (or the channel supervisor's next tick) uses the repaired route plan.
    """
    try:
        if not _is_external(url):
            return
        with _state_lock:
            if _fallback is not None:
                return  # a verified fallback is already in the plan
            key = _origin(url)
            if key in _inflight:
                return
            _inflight.add(key)
        threading.Thread(target=_repair_worker, args=(url,), daemon=True,
                         name=f'machine-egress-{len(_inflight)}').start()
    except Exception as error:
        logger.debug('[MachineEgress] cannot start repair for %s: %s', url, error)


def reset() -> None:
    """Forget the process-local fallback (tests and proxy restarts)."""
    global _fallback, _generation
    with _state_lock:
        _fallback = None
        _generation = 0
        _inflight.clear()
