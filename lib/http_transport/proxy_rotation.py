"""Upstream proxy-node rotation for a local mihomo controller (docs/NETWORK.md).

This is an action on the proxy layer of the shared outbound network authority,
not another route selector.  Application requests still obtain their routes
from ``lib.proxy.network_route_specs`` and their health from
``lib.network_routes``; rotation repairs the node *behind* the configured
proxy, so every existing route heals without a per-domain decision.

The flow is always probe -> choose -> apply -> verify -> roll back:

* every candidate is exercised through mihomo's credential-free delay endpoint
  (a real HTTP request through that node, not a TCP ping);
* only a candidate whose probe succeeded can be selected;
* after selecting, the target is fetched once through the exact shared proxy
  route; a failure restores the previous selection;
* the current selection is probed first, so a working node is never moved;
* dry-run is the default and performs probes only.

The controller API is used read/write at runtime.  The mihomo configuration
file is read only to discover the loopback controller, and its secret is never
logged, printed or persisted.  When every candidate fails the report lists each
candidate and its failure; success is not escalated.
"""

from __future__ import annotations

import argparse
import glob
import json
import logging
import os
import threading
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass, field
from typing import Callable

from lib.log import audit_log, get_logger

logger = get_logger(__name__)

__all__ = [
    'MIHOMO_DELAY_TIMEOUT_MS', 'LocalController', 'MihomoController',
    'MihomoError', 'NodeProbe', 'RotationError', 'RotationReport',
    'discover_local_controller', 'main', 'resolve_target_group',
    'rotate_proxy_node', 'verify_through_shared_route',
]

# mihomo's external-controller delay endpoint requires this query field.  The
# value is the provider's documented probe budget for one node, not a Tofu
# tuning knob; no product setting may override it.
MIHOMO_DELAY_TIMEOUT_MS = 5000
# The controller is loopback, but the remote node's probe may consume the full
# provider budget; allow one budget for the probe and one for transport.
_CONTROLLER_READ_TIMEOUT_S = (MIHOMO_DELAY_TIMEOUT_MS / 1000.0) * 2
_MAX_RESPONSE_BYTES = 1_048_576
# Mihomo's GET /rules returns every loaded rule-set entry in one JSON array;
# subscription configs routinely carry ~10k-30k rules (~2.4-7 MiB). Truncating at
# 1 MiB broke JSON parsing and silently disabled MachineEgress auto-repair.
_MAX_RULES_RESPONSE_BYTES = 16 * 1024 * 1024
_MAX_DETAIL_CHARS = 300

_GROUP_TYPES = frozenset({'Selector', 'URLTest', 'Fallback', 'LoadBalance', 'Relay'})
_IP_RULE_TYPES = frozenset({'GeoIP', 'IPCIDR', 'IPCIDR6', 'SrcIPCIDR', 'SrcGeoIP'})
_HANDLED_RULE_TYPES = frozenset({'Domain', 'DomainSuffix', 'DomainKeyword', 'Match'})

_rotation_lock = threading.Lock()
# The controller is loopback and may receive an Authorization header; never
# route it through the very proxy it manages (or any ambient proxy).
_controller_opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))


class RotationError(RuntimeError):
    """Rotation cannot proceed; the current selection is unchanged."""


class MihomoError(RuntimeError):
    """The local mihomo controller rejected or failed a request."""


@dataclass(frozen=True)
class LocalController:
    """Discovered loopback controller; ``secret`` never enters repr or logs."""

    base_url: str
    secret: str = field(default='', repr=False)
    config_path: str = ''
    pid: int = 0


@dataclass(frozen=True)
class NodeProbe:
    name: str
    ok: bool
    latency_ms: 'float | None' = None
    detail: str = ''

    def as_dict(self) -> dict:
        return {
            'node': self.name,
            'ok': self.ok,
            'latency_ms': self.latency_ms,
            'detail': self.detail,
        }


@dataclass
class RotationReport:
    target_url: str
    group: str
    controller: str
    previous: str
    dry_run: bool
    probe_url: str = ''
    current_probe: 'NodeProbe | None' = None
    probes: list[NodeProbe] = field(default_factory=list)
    verification_attempts: list[dict] = field(default_factory=list)
    chosen: str = ''
    last_applied: str = ''
    applied: bool = False
    verified: bool = False
    rolled_back: bool = False
    skipped_reason: str = ''
    failure: str = ''
    verification_detail: str = ''

    @property
    def ok(self) -> bool:
        if self.failure:
            return False
        if self.applied:
            return self.verified
        return bool(self.chosen)

    @property
    def would_apply(self) -> bool:
        return bool(self.dry_run and self.chosen and not self.applied
                    and not self.skipped_reason)

    def as_dict(self) -> dict:
        return {
            'target_url': self.target_url,
            'group': self.group,
            'controller': self.controller,
            'probe_url': self.probe_url,
            'previous': self.previous,
            'current_probe': self.current_probe.as_dict() if self.current_probe else None,
            'dry_run': self.dry_run,
            'probes': [probe.as_dict() for probe in self.probes],
            'verification_attempts': list(self.verification_attempts),
            'chosen': self.chosen,
            'last_applied': self.last_applied,
            'would_apply': self.would_apply,
            'applied': self.applied,
            'verified': self.verified,
            'rolled_back': self.rolled_back,
            'skipped_reason': self.skipped_reason,
            'failure': self.failure,
            'verification_detail': self.verification_detail,
        }

    def summary(self) -> str:
        """One owner-facing conclusion; detailed candidates follow on failure."""
        if self.skipped_reason == 'current_healthy':
            probe = self.current_probe
            latency = f' ({int(probe.latency_ms)} ms)' if probe and probe.latency_ms else ''
            return (f'Proxy group {self.group!r} already works for {self.target_url} '
                    f'via {self.previous!r}{latency}; no change.')
        if self.failure:
            lines = [f'Proxy rotation FAILED for {self.target_url} '
                     f'(group {self.group!r}): {self.failure}.']
            if self.current_probe is not None:
                detail = f' — {self.current_probe.detail}' if self.current_probe.detail else ''
                lines.append(
                    f'  current {self.current_probe.name!r}: '
                    f'{"ok" if self.current_probe.ok else "failed"}{detail}')
            for probe in self.probes:
                detail = f' — {probe.detail}' if probe.detail else ''
                latency = f' ({int(probe.latency_ms)} ms)' if probe.latency_ms else ''
                lines.append(
                    f'  tried {probe.name!r}: '
                    f'{"ok" if probe.ok else "failed"}{latency}{detail}')
            for attempt in self.verification_attempts:
                detail = f' — {attempt["detail"]}' if attempt.get('detail') else ''
                lines.append(
                    f'  end-to-end {attempt["node"]!r}: '
                    f'{"passed" if attempt.get("verified") else "failed"}{detail}')
            if self.rolled_back:
                lines.append(f'  rolled back to {self.previous!r}.')
            elif self.last_applied:
                lines.append(f'  current selection may still be {self.last_applied!r}.')
            else:
                lines.append(f'  current selection remains {self.previous!r}.')
            return '\n'.join(lines)
        latency = ''
        if self.probes:
            hit = next((p for p in self.probes if p.name == self.chosen), None)
            if hit is not None and hit.latency_ms:
                latency = f' (node probe {int(hit.latency_ms)} ms)'
        if self.would_apply:
            return (f'Proxy rotation dry-run for {self.target_url}: current '
                    f'{self.previous!r} failed; would switch group {self.group!r} '
                    f'to {self.chosen!r}{latency}. No change made.')
        return (f'Proxy rotation switched group {self.group!r} from '
                f'{self.previous!r} to {self.chosen!r}{latency}; '
                f'end-to-end verification passed.')


class MihomoController:
    """Minimal client for mihomo's external-controller API.

    Only loopback controllers are accepted so a configured secret cannot be
    sent to another host by mistake.
    """

    def __init__(self, base_url: str, secret: str = ''):
        normalized = _normalize_controller_url(base_url)
        parts = urllib.parse.urlsplit(normalized)
        host = (parts.hostname or '').lower()
        if host not in ('127.0.0.1', 'localhost', '::1'):
            raise ValueError(
                'mihomo external-controller must be loopback; '
                f'refusing {host or base_url!r}')
        self.base_url = normalized.rstrip('/')
        self._secret = secret or ''

    def __repr__(self) -> str:
        return f'MihomoController({self.base_url!r}, secret=<set>)' if self._secret \
            else f'MihomoController({self.base_url!r})'

    def _request(self, method: str, path: str, payload: 'dict | None' = None,
                 *, max_bytes: int = _MAX_RESPONSE_BYTES):
        url = self.base_url + path
        data = None
        headers = {'Accept': 'application/json'}
        if payload is not None:
            data = json.dumps(payload, ensure_ascii=False).encode('utf-8')
            headers['Content-Type'] = 'application/json'
        if self._secret:
            headers['Authorization'] = 'Bearer ' + self._secret
        request = urllib.request.Request(url, data=data, headers=headers, method=method)
        try:
            with _controller_opener.open(
                    request, timeout=_CONTROLLER_READ_TIMEOUT_S) as response:
                body = response.read(max_bytes + 1)
        except urllib.error.HTTPError as error:
            detail = ''
            try:
                detail = error.read(512).decode('utf-8', 'replace')
            except Exception:
                pass
            raise MihomoError(
                _one_line(f'{method} {path} rejected: HTTP {error.code} {detail}')
            ) from None
        except (urllib.error.URLError, TimeoutError, OSError) as error:
            raise MihomoError(
                _one_line(f'{method} {path} failed: {type(error).__name__}: {error}')
            ) from None
        if len(body) > max_bytes:
            raise MihomoError(
                f'{method} {path} response exceeded {max_bytes} byte limit')
        if not body:
            return {}
        try:
            return json.loads(body.decode('utf-8', 'replace'))
        except json.JSONDecodeError:
            raise MihomoError(f'{method} {path} returned non-JSON') from None

    def proxies(self) -> dict:
        data = self._request('GET', '/proxies')
        proxies = data.get('proxies') if isinstance(data, dict) else None
        if not isinstance(proxies, dict):
            raise MihomoError('GET /proxies returned no proxy map')
        return proxies

    def group(self, name: str) -> dict:
        data = self._request('GET', '/proxies/' + urllib.parse.quote(name, safe=''))
        if not isinstance(data, dict) or 'all' not in data:
            raise MihomoError(f'proxy group {name!r} is not a selectable group')
        return data

    def rules(self) -> list:
        data = self._request('GET', '/rules', max_bytes=_MAX_RULES_RESPONSE_BYTES)
        rules = data.get('rules') if isinstance(data, dict) else None
        if not isinstance(rules, list):
            raise MihomoError('GET /rules returned no rule list')
        return rules

    def probe_node(self, node: str, probe_url: str) -> NodeProbe:
        query = urllib.parse.urlencode({
            'url': probe_url,
            'timeout': MIHOMO_DELAY_TIMEOUT_MS,
        })
        path = (f'/proxies/{urllib.parse.quote(node, safe="")}/delay?{query}')
        try:
            data = self._request('GET', path)
            delay = int((data or {}).get('delay') or 0)
            if delay <= 0:
                return NodeProbe(node, False, None, 'controller returned no delay')
            return NodeProbe(node, True, float(delay), '')
        except (MihomoError, ValueError, TypeError) as error:
            return NodeProbe(node, False, None, _short_probe_error(error))

    def select(self, group: str, node: str) -> None:
        self._request(
            'PUT',
            '/proxies/' + urllib.parse.quote(group, safe=''),
            {'name': node},
        )

    def put_config(self, payload: str, *, force: bool = False) -> None:
        """Load a full runtime config from memory; the config file is untouched."""
        path = '/configs' + ('?force=true' if force else '')
        self._request('PUT', path, {'path': '', 'payload': payload})

    def config(self) -> dict:
        data = self._request('GET', '/configs')
        return data if isinstance(data, dict) else {}

    def patch_config(self, **fields) -> None:
        """Restore runtime-only fields a payload reload resets."""
        self._request('PATCH', '/configs', fields)


def _normalize_controller_url(value: str) -> str:
    text = str(value or '').strip()
    if not text:
        raise ValueError('empty mihomo external-controller address')
    if '://' not in text:
        text = 'http://' + text
    parts = urllib.parse.urlsplit(text)
    host = (parts.hostname or '').lower()
    # A wildcard bind address is reached over loopback; keep the port.
    if host in ('0.0.0.0', '::', '[::]'):
        netloc = '127.0.0.1'
        if parts.port:
            netloc += f':{parts.port}'
        text = urllib.parse.urlunsplit((parts.scheme, netloc, parts.path, '', ''))
    return text


def _one_line(value: object) -> str:
    text = ' '.join(str(value or '').split())
    return text[:_MAX_DETAIL_CHARS]


def _short_probe_error(error: object) -> str:
    text = _one_line(error)
    marker = text.find('HTTP ')
    return text[marker:] if marker >= 0 else text


def _config_from_process(argv: list[str]) -> 'str | None':
    directory = ''
    config = ''
    index = 0
    while index < len(argv):
        arg = argv[index]
        if arg in ('-d', '--directory') and index + 1 < len(argv):
            directory = argv[index + 1]
            index += 2
            continue
        if arg in ('-f', '--config') and index + 1 < len(argv):
            config = argv[index + 1]
            index += 2
            continue
        if arg.startswith('--directory='):
            directory = arg.split('=', 1)[1]
        elif arg.startswith('--config='):
            config = arg.split('=', 1)[1]
        index += 1
    if config:
        return config if os.path.isabs(config) or not directory \
            else os.path.join(directory, config)
    if directory:
        return os.path.join(directory, 'config.yaml')
    return None


def _iter_running_mihomo_configs():
    for path in glob.glob('/proc/[0-9]*/cmdline'):
        try:
            with open(path, 'rb') as handle:
                raw = handle.read(65536)
        except OSError:
            continue
        argv = [part.decode('utf-8', 'replace') for part in raw.split(b'\0') if part]
        if not argv:
            continue
        if os.path.basename(argv[0]) not in ('mihomo', 'clash-meta', 'clash'):
            continue
        pid = int(os.path.basename(os.path.dirname(path)))
        config = _config_from_process(argv[1:])
        if config:
            yield pid, config


def discover_local_controller() -> LocalController:
    """Find the running mihomo instance from its process arguments/config.

    Reads only ``external-controller`` and ``secret`` (kept in memory); no
    other configuration value is inspected or logged.
    """
    import yaml

    for pid, config_path in _iter_running_mihomo_configs():
        if not os.path.isfile(config_path):
            continue
        try:
            with open(config_path, 'r', encoding='utf-8') as handle:
                config = yaml.safe_load(handle) or {}
        except (OSError, yaml.YAMLError) as error:
            logger.debug('[ProxyRotation] cannot read %s: %s', config_path, error)
            continue
        if not isinstance(config, dict):
            continue
        external = str(config.get('external-controller') or '').strip()
        if not external:
            continue
        base_url = _normalize_controller_url(external)
        host = (urllib.parse.urlsplit(base_url).hostname or '').lower()
        if host not in ('127.0.0.1', 'localhost', '::1'):
            continue
        secret = str(config.get('secret') or '')
        return LocalController(
            base_url=base_url, secret=secret, config_path=config_path, pid=pid)
    raise RotationError(
        'no running local mihomo with an open loopback external-controller; '
        'pass --controller/--config explicitly')


def _rule_matches_host(rule: dict, host: str) -> bool:
    kind = str(rule.get('type') or '')
    payload = str(rule.get('payload') or '').strip().lower()
    if kind == 'Domain':
        return host == payload
    if kind == 'DomainSuffix':
        return bool(payload) and (host == payload or host.endswith('.' + payload))
    if kind == 'DomainKeyword':
        return bool(payload) and payload in host
    if kind == 'Match':
        return True
    return False


def resolve_target_group(controller: MihomoController, target_url: str) -> str:
    """Discover which Selector owns the target's mihomo rule.

    This only reads the controller's rule list to find the group to repair;
    mihomo remains the authority that routes the actual connection.
    """
    host = (urllib.parse.urlsplit(target_url).hostname or '').lower()
    if not host:
        raise RotationError(f'target has no host: {target_url!r}')
    for rule in controller.rules():
        kind = str(rule.get('type') or '')
        if kind in _IP_RULE_TYPES:
            raise RotationError(
                f'target {host!r} routing depends on an IP rule ({kind}); '
                'pass --group explicitly')
        if kind not in _HANDLED_RULE_TYPES:
            raise RotationError(
                f'target {host!r} routing depends on unsupported rule type '
                f'{kind!r}; pass --group explicitly')
        if not _rule_matches_host(rule, host):
            continue
        proxy = str(rule.get('proxy') or '')
        if not proxy or proxy.upper() in ('DIRECT', 'REJECT', 'REJECT-DROP'):
            raise RotationError(
                f'target {host!r} is routed to {proxy or "no proxy"}; '
                'there is no selector node to rotate')
        info = controller.group(proxy)
        if str(info.get('type') or '') != 'Selector':
            raise RotationError(
                f'target {host!r} is routed to {proxy!r} ({info.get("type")}); '
                'only a Selector group can be pinned to a verified node')
        if not info.get('all'):
            raise RotationError(f'proxy group {proxy!r} has no members')
        return proxy
    raise RotationError(f'no mihomo rule matches target host {host!r}')


def _leaf_candidates(controller: MihomoController, group_info: dict) -> list[str]:
    proxies = controller.proxies()
    candidates = []
    for name in group_info.get('all') or []:
        info = proxies.get(name) or {}
        if info.get('all') or name.upper() in ('DIRECT', 'REJECT', 'REJECT-DROP'):
            # Nested policy groups have no single node identity; the delay
            # endpoint would test their current child, not the member itself.
            continue
        if str(info.get('type') or '') in _GROUP_TYPES:
            continue
        candidates.append(name)
    return candidates


def _shared_proxy_route(target_url: str):
    from lib.proxy import network_route_specs

    routes = [route for route in network_route_specs(target_url, scope='global')
              if route.mode != 'direct']
    if not routes:
        raise RotationError(
            f'no configured proxy route for {target_url}; rotation cannot '
            'verify through the shared egress')
    return routes[0]


def verify_through_shared_route(target_url: str):
    """Probe the target through the same route construction requests use."""
    from lib.network_routes import probe_route

    return probe_route(target_url, _shared_proxy_route(target_url))


def _rollback(controller: MihomoController, group: str, previous: str) -> bool:
    if not previous:
        return False
    try:
        controller.select(group, previous)
        current = str(controller.group(group).get('now') or '')
    except Exception as error:
        logger.error('[ProxyRotation] rollback of group %r to %r failed: %s',
                     group, previous, error)
        return False
    if current != previous:
        logger.error('[ProxyRotation] rollback of group %r did not take effect '
                     '(now %r)', group, current)
        return False
    logger.warning('[ProxyRotation] rolled group %r back to %r', group, previous)
    return True


def _verification_result(check, target_url: str) -> 'tuple[bool, str]':
    try:
        result = check(target_url)
        verified = bool(getattr(result, 'ok', result))
        latency = getattr(result, 'latency_ms', None)
        verdict = getattr(result, 'verdict', '')
        status = getattr(result, 'status_code', 0)
        detail = _one_line(
            f'verdict={verdict or ("ok" if verified else "failed")} '
            f'status={status} latency_ms={int(latency) if latency else 0}')
        return verified, detail
    except Exception as error:
        return False, _one_line(f'{type(error).__name__}: {error}')


def rotate_proxy_node(
        target_url: str, *,
        group: 'str | None' = None,
        dry_run: bool = True,
        controller: 'MihomoController | None' = None,
        verifier: 'Callable[[str], object] | None' = None,
        probe_url: 'str | None' = None) -> RotationReport:
    """Probe candidates, select the first verified one, verify, roll back.

    ``dry_run`` defaults to True: candidates are exercised, nothing is
    switched.  A working current selection is never moved.  The returned
    report is also written to the audit log so the conclusion is visible from
    Tofu without reading a terminal.
    """
    with _rotation_lock:
        if controller is None:
            discovered = discover_local_controller()
            logger.info('[ProxyRotation] discovered mihomo pid=%s controller=%s '
                        'config=%s', discovered.pid, discovered.base_url,
                        discovered.config_path)
            controller = MihomoController(discovered.base_url, discovered.secret)
        controller_url = controller.base_url
        if group is None:
            group = resolve_target_group(controller, target_url)
        group_info = controller.group(group)
        previous = str(group_info.get('now') or '')
        effective_probe_url = probe_url or target_url
        report = RotationReport(
            target_url=target_url,
            group=group,
            controller=controller_url,
            previous=previous,
            dry_run=bool(dry_run),
            probe_url=effective_probe_url,
        )

        current_probe = controller.probe_node(previous, effective_probe_url) \
            if previous else None
        report.current_probe = current_probe
        if current_probe is not None and current_probe.ok:
            report.chosen = previous
            report.skipped_reason = 'current_healthy'
            logger.info('[ProxyRotation] %s', report.summary())
            _audit(report)
            return report
        if current_probe is not None:
            logger.info('[ProxyRotation] current node %r failed for %s: %s',
                        previous, target_url, current_probe.detail)

        try:
            candidates = [name for name in _leaf_candidates(controller, group_info)
                          if name != previous]
        except Exception as error:
            report.failure = f'candidate_enumeration_failed: {_one_line(error)}'
            logger.error('[ProxyRotation] %s', report.summary())
            _audit(report)
            return report
        if not candidates:
            report.failure = 'no_candidate_nodes'
            logger.warning('[ProxyRotation] %s', report.summary())
            _audit(report)
            return report

        check = verifier or verify_through_shared_route

        if dry_run:
            chosen = ''
            for name in candidates:
                probe = controller.probe_node(name, effective_probe_url)
                report.probes.append(probe)
                if probe.ok:
                    chosen = name
                    logger.info('[ProxyRotation] node %r passed for %s: %s ms',
                                name, target_url, int(probe.latency_ms or 0))
                    break
                logger.info('[ProxyRotation] node %r failed for %s: %s',
                            name, target_url, probe.detail)
            report.chosen = chosen
            if not chosen:
                report.failure = 'all_candidates_failed'
                logger.warning('[ProxyRotation] %s', report.summary())
            else:
                logger.info('[ProxyRotation] %s', report.summary())
            _audit(report)
            return report

        probe_passed_any = False
        for name in candidates:
            probe = controller.probe_node(name, effective_probe_url)
            report.probes.append(probe)
            if not probe.ok:
                logger.info('[ProxyRotation] node %r failed for %s: %s',
                            name, target_url, probe.detail)
                continue
            probe_passed_any = True
            logger.info('[ProxyRotation] node %r passed for %s: %s ms',
                        name, target_url, int(probe.latency_ms or 0))
            try:
                controller.select(group, name)
                report.applied = True
                report.last_applied = name
            except Exception as error:
                report.failure = f'apply_failed: {_one_line(error)}'
                report.rolled_back = _rollback(controller, group, previous)
                logger.error('[ProxyRotation] %s', report.summary())
                _audit(report)
                return report

            try:
                applied_current = str(controller.group(group).get('now') or '')
            except Exception as error:
                applied_current = ''
                report.verification_detail = f'group re-read failed: {_one_line(error)}'
            if applied_current != name:
                report.failure = (
                    'selection_not_applied: '
                    f'controller reports {applied_current!r}, expected {name!r}')
                report.rolled_back = _rollback(controller, group, previous)
                logger.error('[ProxyRotation] %s', report.summary())
                _audit(report)
                return report

            verified, detail = _verification_result(check, target_url)
            report.verification_detail = detail
            report.verification_attempts.append({
                'node': name,
                'verified': verified,
                'detail': detail,
            })
            if verified:
                report.chosen = name
                report.verified = True
                report.rolled_back = False
                logger.info('[ProxyRotation] %s (verification: %s)',
                            report.summary(), detail)
                _audit(report)
                return report

            if not _rollback(controller, group, previous):
                report.failure = 'rollback_failed'
                logger.error('[ProxyRotation] %s (verification: %s)',
                             report.summary(), detail)
                _audit(report)
                return report
            report.rolled_back = True
            logger.warning(
                '[ProxyRotation] node %r passed its probe but failed end-to-end '
                'verification (%s); rolled back to %r',
                name, detail, previous)

        report.chosen = ''
        report.failure = ('no_candidate_passed_verification' if probe_passed_any
                          else 'all_candidates_failed')
        if probe_passed_any:
            report.rolled_back = True
        logger.warning('[ProxyRotation] %s', report.summary())
        _audit(report)
        return report


def _audit(report: RotationReport) -> None:
    try:
        audit_log('proxy_node_rotation', **report.as_dict())
    except Exception as error:
        logger.debug('[ProxyRotation] audit write failed: %s', error)


def _build_controller(args, parser: argparse.ArgumentParser) -> MihomoController:
    config_path = args.config
    base_url = args.controller
    secret = ''
    if config_path:
        import yaml

        try:
            with open(config_path, 'r', encoding='utf-8') as handle:
                config = yaml.safe_load(handle) or {}
        except (OSError, yaml.YAMLError) as error:
            parser.error(f'cannot read --config {config_path}: {error}')
        if not isinstance(config, dict):
            parser.error(f'--config {config_path} is not a mapping')
        external = str(config.get('external-controller') or '').strip()
        if not base_url and external:
            base_url = external
        secret = str(config.get('secret') or '')
    if not base_url:
        discovered = discover_local_controller()
        base_url = discovered.base_url
        if not secret:
            secret = discovered.secret
    return MihomoController(base_url, secret)


def main(argv: 'list[str] | None' = None) -> int:
    parser = argparse.ArgumentParser(
        prog='python3 -m lib.http_transport.proxy_rotation',
        description='Rotate a local mihomo selector to a verified node '
                    '(dry-run unless --apply is given).')
    parser.add_argument('--target', required=True,
                        help='URL whose real request must succeed (for example '
                             'https://chatgpt.com/)')
    parser.add_argument('--group', help='mihomo selector group; default: '
                                       'discovered from the matching rule')
    parser.add_argument('--apply', action='store_true',
                        help='actually switch the selector after verification')
    parser.add_argument('--dry-run', action='store_true',
                        help='probe and report only (the default)')
    parser.add_argument('--controller', help='loopback external-controller URL')
    parser.add_argument('--config', help='mihomo config.yaml used to discover '
                                        'the controller/secret (read-only)')
    parser.add_argument('--json', action='store_true', help='print JSON report')
    args = parser.parse_args(argv)
    if args.apply and args.dry_run:
        parser.error('--apply and --dry-run are mutually exclusive')
    logging.basicConfig(level=logging.INFO, format='%(message)s')
    try:
        controller = _build_controller(args, parser)
        report = rotate_proxy_node(
            args.target,
            group=args.group,
            dry_run=not args.apply,
            controller=controller,
        )
    except (RotationError, MihomoError, ValueError, OSError) as error:
        print(f'proxy rotation unavailable: {error}')
        return 2
    if args.json:
        print(json.dumps(report.as_dict(), ensure_ascii=False, indent=2))
    else:
        print(report.summary())
    return 0 if report.ok else 1


if __name__ == '__main__':
    raise SystemExit(main())
