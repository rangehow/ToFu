"""Upstream proxy-node rotation for a local mihomo controller (docs/NETWORK.md).

Rule resolution, controller URL validation, `/proc` discovery parsing, leaf
candidate filtering, and report formatting live in pure Rust
(`tofu_server_platform::http_transport::proxy_control`).
"""
from __future__ import annotations

import argparse
import json
import logging
import os
import threading
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import asdict, dataclass, field
from typing import Callable

from lib.log import audit_log, get_logger
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = [
    'MIHOMO_DELAY_TIMEOUT_MS', 'LocalController', 'MihomoController',
    'MihomoError', 'NodeProbe', 'RotationError', 'RotationReport',
    'discover_local_controller', 'main', 'resolve_target_group',
    'rotate_proxy_node', 'verify_through_shared_route',
]

MIHOMO_DELAY_TIMEOUT_MS = 5000
_CONTROLLER_READ_TIMEOUT_S = (MIHOMO_DELAY_TIMEOUT_MS / 1000.0) * 2
_MAX_RESPONSE_BYTES = 1_048_576
_MAX_RULES_RESPONSE_BYTES = 16 * 1024 * 1024
_rotation_lock = threading.Lock()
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
        return {'node': self.name, 'ok': self.ok, 'latency_ms': self.latency_ms, 'detail': self.detail}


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

    def _formatted(self) -> dict:
        return _rust_call('http_transport.rotation_report_format', asdict(self), sanitize=True)

    @property
    def ok(self) -> bool:
        return bool(self._formatted()['ok'])

    @property
    def would_apply(self) -> bool:
        return bool(self._formatted()['would_apply'])

    def as_dict(self) -> dict:
        return dict(self._formatted()['as_dict'])

    def summary(self) -> str:
        return str(self._formatted()['summary'])


class MihomoController:
    """Minimal loopback-only client for mihomo's external-controller API."""

    def __init__(self, base_url: str, secret: str = ''):
        normalized = _rust_call('http_transport.normalize_controller_url', {
            'value': str(base_url or ''), 'require_loopback': True,
        })
        self.base_url = normalized['base_url']
        self._secret = secret or ''

    def __repr__(self) -> str:
        return (f'MihomoController({self.base_url!r}, secret=<set>)'
                if self._secret else f'MihomoController({self.base_url!r})')

    def _request(self, method: str, path: str, payload: 'dict | None' = None,
                 *, max_bytes: int = _MAX_RESPONSE_BYTES):
        data = None
        headers = {'Accept': 'application/json'}
        if payload is not None:
            data = json.dumps(payload, ensure_ascii=False).encode('utf-8')
            headers['Content-Type'] = 'application/json'
        if self._secret:
            headers['Authorization'] = 'Bearer ' + self._secret
        request = urllib.request.Request(self.base_url + path, data=data, headers=headers, method=method)
        try:
            with _controller_opener.open(request, timeout=_CONTROLLER_READ_TIMEOUT_S) as response:
                body = response.read(max_bytes + 1)
        except urllib.error.HTTPError as error:
            detail = ''
            try:
                detail = error.read(512).decode('utf-8', 'replace')
            except OSError as read_err:
                logger.debug('[ProxyRotation] HTTP error body read failed: %s', read_err)
            raise MihomoError(_one_line(f'{method} {path} rejected: HTTP {error.code} {detail}')) from None
        except (urllib.error.URLError, TimeoutError, OSError) as error:
            raise MihomoError(_one_line(f'{method} {path} failed: {type(error).__name__}: {error}')) from None
        if len(body) > max_bytes:
            raise MihomoError(f'{method} {path} response exceeded {max_bytes} byte limit')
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
        query = urllib.parse.urlencode({'url': probe_url, 'timeout': MIHOMO_DELAY_TIMEOUT_MS})
        path = f'/proxies/{urllib.parse.quote(node, safe="")}/delay?{query}'
        try:
            delay = int((self._request('GET', path) or {}).get('delay') or 0)
            return (NodeProbe(node, True, float(delay), '') if delay > 0
                    else NodeProbe(node, False, None, 'controller returned no delay'))
        except (MihomoError, ValueError, TypeError) as error:
            return NodeProbe(node, False, None, _short_probe_error(error))

    def select(self, group: str, node: str) -> None:
        self._request('PUT', '/proxies/' + urllib.parse.quote(group, safe=''), {'name': node})

    def put_config(self, payload: str, *, force: bool = False) -> None:
        self._request('PUT', '/configs' + ('?force=true' if force else ''), {'path': '', 'payload': payload})

    def config(self) -> dict:
        data = self._request('GET', '/configs')
        return data if isinstance(data, dict) else {}

    def patch_config(self, **fields) -> None:
        self._request('PATCH', '/configs', fields)


def _normalize_controller_url(value: str) -> str:
    return str(_rust_call('http_transport.normalize_controller_url', {
        'value': str(value or ''), 'require_loopback': False,
    })['url'])


def _one_line(value: object) -> str:
    return str(_rust_call('http_transport.proxy_format_error', {
        'kind': 'one_line', 'value': '' if value is None else str(value),
    })['text'])


def _short_probe_error(error: object) -> str:
    return str(_rust_call('http_transport.proxy_format_error', {
        'kind': 'short_probe_error', 'value': '' if error is None else str(error),
    })['text'])


def _config_from_process(argv: list[str]) -> 'str | None':
    return _rust_call('http_transport.parse_mihomo_argv', {'argv': list(argv)})['config_path']


def discover_local_controller() -> LocalController:
    """Find the running mihomo instance from its process arguments/config."""
    import yaml

    for entry in _rust_call('http_transport.discover_mihomo_configs')['configs']:
        config_path = entry['config_path']
        if not os.path.isfile(config_path):
            continue
        try:
            with open(config_path, 'r', encoding='utf-8') as handle:
                config = yaml.safe_load(handle) or {}
        except (OSError, yaml.YAMLError) as error:
            logger.debug('[ProxyRotation] cannot read %s: %s', config_path, error)
            continue
        extracted = _rust_call(
            'http_transport.extract_controller_from_config', {'config': config}, sanitize=True)
        if extracted.get('found'):
            return LocalController(
                base_url=extracted['base_url'], secret=extracted['secret'],
                config_path=config_path, pid=int(entry['pid']))
    raise RotationError(
        'no running local mihomo with an open loopback external-controller; '
        'pass --controller/--config explicitly')


def resolve_target_group(controller: MihomoController, target_url: str) -> str:
    """Discover which Selector owns the target's mihomo rule."""
    matched = _rust_call('http_transport.resolve_target_rule', {
        'target_url': target_url, 'rules': controller.rules(),
    }, sanitize=True)
    if not matched.get('ok'):
        raise RotationError(matched['error'])
    proxy = matched['proxy']
    checked = _rust_call('http_transport.validate_selector_group', {
        'host': matched['host'], 'proxy': proxy, 'group_info': controller.group(proxy),
    }, sanitize=True)
    if not checked.get('ok'):
        raise RotationError(checked['error'])
    return proxy


def _leaf_candidates(controller: MihomoController, group_info: dict,
                     previous: 'str | None' = None) -> list[str]:
    return list(_rust_call('http_transport.filter_leaf_candidates', {
        'proxies': controller.proxies(), 'group_info': group_info, 'previous': previous,
    }, sanitize=True)['candidates'])


def _shared_proxy_route(target_url: str):
    from lib.proxy import network_route_specs

    routes = [r for r in network_route_specs(target_url, scope='global') if r.mode != 'direct']
    if not routes:
        raise RotationError(
            f'no configured proxy route for {target_url}; rotation cannot verify through the shared egress')
    return routes[0]


def verify_through_shared_route(target_url: str):
    from lib.network_routes import probe_route

    return probe_route(target_url, _shared_proxy_route(target_url))


def _rollback(controller: MihomoController, group: str, previous: str) -> bool:
    if not previous:
        return False
    try:
        controller.select(group, previous)
        current = str(controller.group(group).get('now') or '')
    except Exception as error:
        logger.error('[ProxyRotation] rollback of group %r to %r failed: %s', group, previous, error)
        return False
    if current != previous:
        logger.error('[ProxyRotation] rollback of group %r did not take effect (now %r)', group, current)
        return False
    logger.warning('[ProxyRotation] rolled group %r back to %r', group, previous)
    return True


def _verification_result(check, target_url: str) -> 'tuple[bool, str]':
    try:
        result = check(target_url)
        verified = bool(getattr(result, 'ok', result))
        detail = _rust_call('http_transport.proxy_format_error', {
            'kind': 'verification_detail', 'verified': verified,
            'verdict': str(getattr(result, 'verdict', '') or ''),
            'status': int(getattr(result, 'status_code', 0) or 0),
            'latency_ms': getattr(result, 'latency_ms', None),
        }, sanitize=True)['text']
        return verified, detail
    except Exception as error:
        return False, _one_line(f'{type(error).__name__}: {error}')


def _finish(report: RotationReport, level: int, extra: str = '') -> RotationReport:
    if extra:
        logger.log(level, '[ProxyRotation] %s %s', report.summary(), extra)
    else:
        logger.log(level, '[ProxyRotation] %s', report.summary())
    _audit(report)
    return report


def rotate_proxy_node(
        target_url: str, *, group: 'str | None' = None, dry_run: bool = True,
        controller: 'MihomoController | None' = None,
        verifier: 'Callable[[str], object] | None' = None,
        probe_url: 'str | None' = None) -> RotationReport:
    """Probe candidates, select the first verified one, verify, roll back."""
    with _rotation_lock:
        if controller is None:
            found = discover_local_controller()
            logger.info('[ProxyRotation] discovered mihomo pid=%s controller=%s config=%s',
                        found.pid, found.base_url, found.config_path)
            controller = MihomoController(found.base_url, found.secret)
        group = resolve_target_group(controller, target_url) if group is None else group
        group_info = controller.group(group)
        previous = str(group_info.get('now') or '')
        eff_probe_url = probe_url or target_url
        report = RotationReport(
            target_url=target_url, group=group, controller=controller.base_url,
            previous=previous, dry_run=bool(dry_run), probe_url=eff_probe_url)

        current_probe = controller.probe_node(previous, eff_probe_url) if previous else None
        report.current_probe = current_probe
        if current_probe is not None and current_probe.ok:
            report.chosen, report.skipped_reason = previous, 'current_healthy'
            return _finish(report, logging.INFO)
        if current_probe is not None:
            logger.info('[ProxyRotation] current node %r failed for %s: %s',
                        previous, target_url, current_probe.detail)
        try:
            candidates = _leaf_candidates(controller, group_info, previous=previous)
        except Exception as error:
            report.failure = f'candidate_enumeration_failed: {_one_line(error)}'
            return _finish(report, logging.ERROR)
        if not candidates:
            report.failure = 'no_candidate_nodes'
            return _finish(report, logging.WARNING)

        check = verifier or verify_through_shared_route
        probe_passed_any = False
        for name in candidates:
            probe = controller.probe_node(name, eff_probe_url)
            report.probes.append(probe)
            if not probe.ok:
                logger.info('[ProxyRotation] node %r failed for %s: %s', name, target_url, probe.detail)
                continue
            probe_passed_any = True
            logger.info('[ProxyRotation] node %r passed for %s: %s ms',
                        name, target_url, int(probe.latency_ms or 0))
            if dry_run:
                report.chosen = name
                return _finish(report, logging.INFO)
            try:
                controller.select(group, name)
                report.applied, report.last_applied = True, name
            except Exception as error:
                report.failure = f'apply_failed: {_one_line(error)}'
                report.rolled_back = _rollback(controller, group, previous)
                return _finish(report, logging.ERROR)
            try:
                applied_current = str(controller.group(group).get('now') or '')
            except Exception as error:
                logger.debug('[ProxyRotation] group re-read failed: %s', error)
                applied_current = ''
                report.verification_detail = f'group re-read failed: {_one_line(error)}'
            if applied_current != name:
                report.failure = (
                    f'selection_not_applied: controller reports {applied_current!r}, expected {name!r}')
                report.rolled_back = _rollback(controller, group, previous)
                return _finish(report, logging.ERROR)

            verified, detail = _verification_result(check, target_url)
            report.verification_detail = detail
            report.verification_attempts.append({'node': name, 'verified': verified, 'detail': detail})
            if verified:
                report.chosen, report.verified, report.rolled_back = name, True, False
                return _finish(report, logging.INFO, f'(verification: {detail})')
            if not _rollback(controller, group, previous):
                report.failure = 'rollback_failed'
                return _finish(report, logging.ERROR, f'(verification: {detail})')
            report.rolled_back = True
            logger.warning('[ProxyRotation] node %r passed probe but failed verification (%s); rolled back to %r',
                           name, detail, previous)

        report.chosen = ''
        report.failure = 'no_candidate_passed_verification' if (probe_passed_any and not dry_run) else 'all_candidates_failed'
        if probe_passed_any and not dry_run:
            report.rolled_back = True
        return _finish(report, logging.WARNING)


def _audit(report: RotationReport) -> None:
    try:
        audit_log('proxy_node_rotation', **report.as_dict())
    except Exception as error:
        logger.debug('[ProxyRotation] audit write failed: %s', error)


def _build_controller(args, parser: argparse.ArgumentParser) -> MihomoController:
    base_url, secret = args.controller, ''
    if args.config:
        import yaml
        try:
            with open(args.config, 'r', encoding='utf-8') as handle:
                config = yaml.safe_load(handle) or {}
        except (OSError, yaml.YAMLError) as error:
            parser.error(f'cannot read --config {args.config}: {error}')
        if not isinstance(config, dict):
            parser.error(f'--config {args.config} is not a mapping')
        base_url = base_url or str(config.get('external-controller') or '').strip()
        secret = str(config.get('secret') or '')
    if not base_url:
        discovered = discover_local_controller()
        base_url, secret = discovered.base_url, secret or discovered.secret
    return MihomoController(base_url, secret)


def main(argv: 'list[str] | None' = None) -> int:
    parser = argparse.ArgumentParser(
        prog='python3 -m lib.http_transport.proxy_rotation',
        description='Rotate a local mihomo selector to a verified node (dry-run unless --apply is given).')
    parser.add_argument('--target', required=True, help='URL whose real request must succeed')
    parser.add_argument('--group', help='mihomo selector group; default: discovered from matching rule')
    parser.add_argument('--apply', action='store_true', help='actually switch the selector after verification')
    parser.add_argument('--dry-run', action='store_true', help='probe and report only (the default)')
    parser.add_argument('--controller', help='loopback external-controller URL')
    parser.add_argument('--config', help='mihomo config.yaml used to discover the controller/secret')
    parser.add_argument('--json', action='store_true', help='print JSON report')
    args = parser.parse_args(argv)
    if args.apply and args.dry_run:
        parser.error('--apply and --dry-run are mutually exclusive')
    logging.basicConfig(level=logging.INFO, format='%(message)s')
    try:
        report = rotate_proxy_node(
            args.target, group=args.group, dry_run=not args.apply,
            controller=_build_controller(args, parser))
    except (RotationError, MihomoError, ValueError, OSError) as error:
        print(f'proxy rotation unavailable: {error}')
        return 2
    print(json.dumps(report.as_dict(), ensure_ascii=False, indent=2) if args.json else report.summary())
    return 0 if report.ok else 1


if __name__ == '__main__':
    raise SystemExit(main())
