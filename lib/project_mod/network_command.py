"""Network-aware planning for bounded ``run_command`` invocations.

Responsibility: recognize one explicit network destination, race lightweight
direct/proxy probes, and project the selected route into one child process.
The original command is never hedged or replayed.  Command execution, approval,
filesystem attribution, timeout, and cancellation remain owned by
``run_command.py``; proxy configuration remains owned by ``lib.proxy``.

Entry points:
``prepare_network_command`` -> ``apply_network_environment`` ->
``finalize_network_command``.
"""

from __future__ import annotations

import os
import re
import socket
import subprocess
import sys
import threading
import time
from collections import OrderedDict
from dataclasses import dataclass
from urllib.parse import urlparse, urlsplit

from lib.log import get_logger
from lib.project_mod import _rust_bridge
from lib.project_mod.command_analysis import _split_pipeline
from lib.project_mod.proxy_connect import (
    ProxyConnectError,
    open_http_connect_tunnel,
)
from lib.runtime.pinned_helper_source import PinnedHelperSource
from lib.network_routes import ProbeResult, Route, RouteManager


logger = get_logger(__name__)
# ssh runs the connector in Git's cwd, where ``-m lib...`` resolves to whatever
# checkout (or nothing) that directory offers. Run the source loaded here.
_PROXY_CONNECTOR = PinnedHelperSource(
    os.path.join(os.path.dirname(__file__), "proxy_connect.py"))

__all__ = [
    "NetworkTarget",
    "PreparedNetworkCommand",
    "detect_network_target",
    "prepare_network_command",
    "apply_network_environment",
    "finalize_network_command",
    "format_network_preflight_failure",
    "reset_for_test",
]


_PROXY_ENV_NAMES = (
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
)
_NO_PROXY_ENV_NAMES = ("no_proxy", "NO_PROXY")
_ROUTE_ASSIGNMENT_NAMES = frozenset(
    {
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
        "git_proxy_command",
    }
)
_ASSIGNMENT_RE = re.compile(r"^([A-Za-z_][A-Za-z0-9_]*)=(.*)$", re.DOTALL)
_SCP_REMOTE_RE = re.compile(
    r"^(?:(?P<user>[^@\s/:]+)@)?"
    r"(?P<host>[A-Za-z0-9_.-]+):(?P<path>.+)$"
)
_GIT_NETWORK_SUBCOMMANDS = frozenset(
    {
        "clone",
        "fetch",
        "ls-remote",
        "pull",
        "push",
        "submodule",
    }
)
_HTTP_EXECUTABLES = frozenset({"curl", "wget"})
_DEFAULT_PORTS = {"http": 80, "https": 443, "ssh": 22}
_AUTH_REDIRECT_RE = re.compile(
    r"(?:^|[./?&=_-])(sso|login|signin|oauth|authorize)(?:[./?&=_-]|$)",
    re.IGNORECASE,
)


def _bounded_float(name: str, default: float, low: float, high: float) -> float:
    try:
        value = float(os.environ.get(name, str(default)))
    except (TypeError, ValueError):
        value = default
    if not low <= value <= high:
        value = default
    return value


def _bounded_int(name: str, default: int, low: int, high: int) -> int:
    try:
        value = int(os.environ.get(name, str(default)))
    except (TypeError, ValueError):
        value = default
    return min(high, max(low, value))


_CONNECT_TIMEOUT_S = _bounded_float("TOFU_RUN_NETWORK_CONNECT_TIMEOUT", 2.0, 0.2, 10.0)
_READ_TIMEOUT_S = _bounded_float("TOFU_RUN_NETWORK_READ_TIMEOUT", 3.0, 0.2, 10.0)
_RACE_TIMEOUT_S = _bounded_float("TOFU_RUN_NETWORK_RACE_TIMEOUT", 5.5, 0.5, 12.0)
_MAX_TRACKED_TARGETS = _bounded_int("TOFU_RUN_NETWORK_MAX_TARGETS", 64, 8, 256)


@dataclass(frozen=True)
class NetworkTarget:
    """One credential-free network destination extracted from a command."""

    command_kind: str
    scheme: str
    host: str
    port: int
    probe_url: str

    @property
    def route_key(self) -> str:
        return f"{self.scheme}://{self.host.lower()}:{self.port}"

    @property
    def display_origin(self) -> str:
        return self.route_key


@dataclass(frozen=True)
class PreparedNetworkCommand:
    """A route decision, or a terminal preflight failure before spawn."""

    target: NetworkTarget
    route: "Route | None"
    decision_reason: str
    probe_ms: float
    attempted_route_ids: tuple[str, ...]
    error: str = ""

    @property
    def selected(self) -> bool:
        return self.route is not None and not self.error


def _route_target_key(url: str) -> str:
    return _rust_bridge.call('netcmd_route_target_key', {'url': str(url or '')})


def _probe_http(url: str, route: Route) -> ProbeResult:
    import requests

    started = time.monotonic()
    session = requests.Session()
    session.trust_env = False
    try:
        response = session.get(
            url,
            headers={"Accept": "*/*", "User-Agent": "Tofu-Netpath-Probe/1"},
            timeout=(_CONNECT_TIMEOUT_S, _READ_TIMEOUT_S),
            proxies=(route.requests_proxies() if route.mode == "proxy" else None),
            allow_redirects=False,
            stream=True,
        )
        status = int(response.status_code or 0)
        headers = getattr(response, "headers", {}) or {}
        location = str(headers.get("Location", ""))
        content_type = str(headers.get("Content-Type", "")).lower()
        response.close()
        latency_ms = (time.monotonic() - started) * 1000.0
        verdict = _rust_bridge.call('netcmd_classify_http_probe', {
            'status': status, 'query': urlsplit(url).query,
            'location': location, 'content_type_lower': content_type,
        })
        if verdict['quality'] is not None:
            return ProbeResult(verdict['kind'], latency_ms, status, int(verdict['quality']))
        return ProbeResult(verdict['kind'], latency_ms, status)
    except requests.exceptions.ProxyError as error:
        # Squid commonly surfaces CONNECT 407 only inside ProxyError rather
        # than as a response. Preserve the actionable credential verdict
        # without copying the credential-bearing exception into diagnostics.
        if "407" in str(error):
            return ProbeResult("proxy_auth", None, 407)
        return ProbeResult("proxy_connect")
    except requests.exceptions.SSLError:
        return ProbeResult("tls_handshake")
    except requests.exceptions.Timeout:
        return ProbeResult("connect_timeout")
    except requests.exceptions.ConnectionError:
        return ProbeResult("network_fail")
    except Exception as error:
        logger.debug("[CommandNet] HTTP probe failed (%s)", type(error).__name__)
        return ProbeResult("network_fail")
    finally:
        session.close()


def _probe_ssh(url: str, route: Route) -> ProbeResult:
    try:
        parsed = urlparse(url)
        host = parsed.hostname or ""
        port = parsed.port or 22
    except (TypeError, ValueError):
        return ProbeResult("invalid_target")
    started = time.monotonic()
    stream = None
    try:
        if route.mode == "proxy":
            stream, _prefetched = open_http_connect_tunnel(
                route.proxy_url, host, port, timeout=_CONNECT_TIMEOUT_S
            )
        else:
            stream = socket.create_connection((host, port), timeout=_CONNECT_TIMEOUT_S)
        latency_ms = (time.monotonic() - started) * 1000.0
        # CONNECT/TCP establishment is sufficient path proof. Do not present
        # SSH credentials during probes merely to learn reachability.
        return ProbeResult("ok", latency_ms, 200)
    except ProxyConnectError as error:
        return ProbeResult(error.kind, None, error.status_code)
    except socket.timeout:
        return ProbeResult("connect_timeout")
    except socket.gaierror:
        return ProbeResult("dns_failure")
    except ConnectionRefusedError:
        return ProbeResult("connection_refused")
    except OSError:
        return ProbeResult("network_fail")
    finally:
        if stream is not None:
            try:
                stream.close()
            except OSError:
                pass


def _probe_route(url: str, route: Route) -> ProbeResult:
    try:
        scheme = (urlparse(url).scheme or "").lower()
    except (TypeError, ValueError):
        return ProbeResult("invalid_target")
    if scheme == "ssh":
        return _probe_ssh(url, route)
    if scheme in ("http", "https"):
        return _probe_http(url, route)
    return ProbeResult("unsupported_protocol")


_route_manager = RouteManager(
    probe=_probe_route,
    target_key=_route_target_key,
    max_workers=8,
)
_tracked_targets: OrderedDict[str, None] = OrderedDict()
_tracked_targets_lock = threading.Lock()
_observed_proxy_topology_epoch: "int | None" = None


def _observe_proxy_topology(routes: list[Route]) -> None:
    """Discard command health when the central proxy topology changes."""
    global _observed_proxy_topology_epoch
    current_epoch = _rust_bridge.call('netcmd_proxy_topology_epoch', {
        'route_ids': [r.route_id for r in routes],
    })
    if current_epoch is None:
        return
    should_reset = False
    with _tracked_targets_lock:
        if (_observed_proxy_topology_epoch is not None
                and current_epoch != _observed_proxy_topology_epoch):
            _tracked_targets.clear()
            should_reset = True
        _observed_proxy_topology_epoch = current_epoch
    if should_reset:
        _route_manager.reset()


def _touch_target(route_key: str) -> None:
    """Bound reconstructible route state without leaving resident workers."""
    should_reset = False
    with _tracked_targets_lock:
        if route_key in _tracked_targets:
            _tracked_targets.move_to_end(route_key)
            return
        if len(_tracked_targets) >= _MAX_TRACKED_TARGETS:
            _tracked_targets.clear()
            should_reset = True
        _tracked_targets[route_key] = None
    if should_reset:
        # Reset invalidates late probe generations and retires the lazy
        # executor. A cache-wide reset is deliberately simpler and safer than
        # evicting one target while one of its probes is still in flight.
        _route_manager.reset()


def _effective_mode() -> str:
    return _rust_bridge.call('netcmd_effective_mode', {
        'raw': os.environ.get("TOFU_RUN_NETWORK_ROUTE", "auto"),
    })


def _split_command_words(segment: str) -> tuple[list[str], dict[str, str]]:
    res = _rust_bridge.call('netcmd_split_command_words', {
        'segment': segment,
        'posix': os.name != "nt",
    })
    return list(res[0]), dict(res[1])


def _contains_explicit_route(words: list[str], assignments: dict[str, str]) -> bool:
    return bool(_rust_bridge.call('netcmd_contains_explicit_route', {
        'words': list(words),
        'assignments': dict(assignments),
    }))


def _ssh_command_port(command: str) -> "int | None":
    return _rust_bridge.call('netcmd_ssh_command_port', {'command': command or ''})


def _resolve_ssh_endpoint(
    host: str, port: "int | None", ssh_command: str = ""
) -> tuple[str, int, bool]:
    """Resolve Host/Port and whether ssh_config already owns the route."""
    command_port = _ssh_command_port(ssh_command)
    effective_port = command_port or port
    argv = ["ssh", "-G"]
    if effective_port:
        argv.extend(["-p", str(effective_port)])
    argv.append(host)
    try:
        result = subprocess.run(
            argv,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            stdin=subprocess.DEVNULL,
            text=True,
            timeout=2,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return host.lower(), int(effective_port or 22), False
    res = _rust_bridge.call('netcmd_parse_ssh_g', {
        'stdout': result.stdout or '',
        'host': host,
        'effective_port': effective_port,
    })
    return str(res[0]), int(res[1]), bool(res[2])


def _target_from_dict(d: dict) -> NetworkTarget:
    return NetworkTarget(
        d['command_kind'], d['scheme'], d['host'], int(d['port']), d['probe_url'],
    )


def _sanitized_http_probe_url(raw_url: str, command_kind: str) -> NetworkTarget:
    res = _rust_bridge.call('netcmd_sanitized_http_probe_url', {
        'raw_url': raw_url,
        'command_kind': command_kind,
    })
    return _target_from_dict(res)


def _finalize_extraction(extracted: dict) -> tuple["NetworkTarget | None", bool]:
    kind = extracted.get('kind')
    if kind == 'http':
        return _target_from_dict(extracted['target']), False
    if kind == 'ssh':
        host, port, configured = _resolve_ssh_endpoint(
            extracted['host'], extracted.get('port'), extracted.get('ssh_command', ''),
        )
        return (
            NetworkTarget(extracted['command_kind'], "ssh", host, port, f"ssh://{host}:{port}/"),
            configured,
        )
    return None, False


def _target_from_url(
    token: str, command_kind: str, ssh_command: str = ""
) -> tuple["NetworkTarget | None", bool]:
    return _finalize_extraction(_rust_bridge.call('netcmd_extract_url_target', {
        'token': token,
        'command_kind': command_kind,
        'ssh_command': ssh_command,
    }))


def _git_target(
    words: list[str], assignments: dict[str, str]
) -> tuple["NetworkTarget | None", bool]:
    return _finalize_extraction(_rust_bridge.call('netcmd_extract_git_target', {
        'words': list(words),
        'assignments': dict(assignments),
    }))


def _http_command_targets(words: list[str]) -> list[NetworkTarget]:
    rows = _rust_bridge.call('netcmd_extract_http_targets', {'words': list(words)})
    return [_target_from_dict(r) for r in rows]


def detect_network_target(
    command: str, *, child_env: "dict | None" = None, cwd: "str | None" = None
) -> "NetworkTarget | None":
    """Return one eligible target, else preserve configuration/shell semantics."""
    groups = [_split_command_words(segment) for segment in _split_pipeline(command or "")]
    groups = [(words, assignments) for words, assignments in groups if words]
    from .package_network import prepare_package_registry

    handled, kind, index_url = prepare_package_registry(
        command, groups, child_env or {}, cwd=cwd)
    if handled:
        return _sanitized_http_probe_url(index_url, kind) if kind else None
    targets: dict[str, NetworkTarget] = {}
    for words, assignments in groups:
        if _contains_explicit_route(words, assignments):
            return None
        target, ssh_configured = _git_target(words, assignments)
        if ssh_configured:
            return None
        segment_targets = (
            [target] if target is not None else _http_command_targets(words)
        )
        for segment_target in segment_targets:
            targets[segment_target.route_key] = segment_target
            if len(targets) > 1:
                return None
    if len(targets) != 1:
        return None
    return next(iter(targets.values()))


def prepare_network_command(
    command: str, child_env: dict, task=None, *, cwd: "str | None" = None
) -> "PreparedNetworkCommand | None":
    """Select a route without ever launching or replaying ``command``."""
    mode = _effective_mode()
    if mode == "inherit":
        return None
    target = detect_network_target(command, child_env=child_env, cwd=cwd)
    if target is None:
        return None
    is_package = target.command_kind.startswith('package:')
    if target.scheme == "ssh":
        inherited_ssh_command = str(child_env.get("GIT_SSH_COMMAND") or "")
        allowed, inherited_port = _rust_bridge.call('netcmd_inherited_ssh_allows_proxy', {
            'inherited_ssh_command': inherited_ssh_command,
        })
        if not allowed:
            return None
        if inherited_port and inherited_port != target.port:
            target = NetworkTarget(
                target.command_kind,
                target.scheme,
                target.host,
                int(inherited_port),
                f"ssh://{target.host}:{inherited_port}/",
            )

    from lib.proxy import global_egress_route_specs

    respect_no_proxy = os.environ.get(
        "TOFU_RUN_NETWORK_RESPECT_NO_PROXY", ""
    ).strip().lower() in ("1", "true", "yes", "on")
    routes = global_egress_route_specs(
        target.probe_url,
        include_bypassed=(not respect_no_proxy and not is_package),
        limit=4,
    )
    _observe_proxy_topology(routes)
    attempted = tuple(route.route_id for route in routes)
    dec = _rust_bridge.call('netcmd_decide_route', {
        'mode': mode, 'route_modes': [r.mode for r in routes],
        'aborted': bool(task and task.get("aborted")),
    })
    if dec['action'] == 'none':
        return None
    if dec['action'] == 'select':
        return PreparedNetworkCommand(target, routes[dec['index']], dec['reason'], 0.0, attempted)
    if dec['action'] == 'error':
        return PreparedNetworkCommand(target, None, dec['reason'], 0.0, attempted, dec['error'])

    _touch_target(target.route_key)
    cached = _route_manager.cached_candidates(target.probe_url, routes)
    started = time.monotonic()
    candidates = _route_manager.candidates(
        target.probe_url,
        routes,
        wait_timeout=_RACE_TIMEOUT_S,
        cancelled=((lambda: bool(task.get("aborted"))) if task is not None else None),
        wait_for_all=(
            target.command_kind.startswith("git:")
            and target.scheme in ("http", "https")
        ),
        minimum_quality=2,
    )
    probe_ms = (time.monotonic() - started) * 1000.0
    if task and task.get("aborted"):
        return PreparedNetworkCommand(
            target,
            None,
            "aborted",
            probe_ms,
            attempted,
            "Command aborted during network route selection.",
        )
    if not candidates:
        return PreparedNetworkCommand(
            target,
            None,
            "parallel_probe_exhausted",
            probe_ms,
            attempted,
            "Direct and configured proxy probes could not reach the target.",
        )
    return PreparedNetworkCommand(
        target,
        candidates[0],
        "cached_health" if cached else "parallel_probe",
        probe_ms,
        attempted,
    )


def apply_network_environment(
    child_env: dict, prepared: "PreparedNetworkCommand | None"
) -> None:
    """Apply one selected route to one child env; never mutate ``os.environ``."""
    if prepared is None or not prepared.selected:
        return
    route, target = prepared.route, prepared.target
    assert route is not None
    plan = _rust_bridge.call('netcmd_apply_env_plan', {
        'scheme': target.scheme, 'route_mode': route.mode,
        'proxy_url': route.proxy_url or '', 'command_kind': target.command_kind,
        'existing_ssh': str(child_env.get("GIT_SSH_COMMAND") or ""),
        'connector_path': _PROXY_CONNECTOR.path() if (target.scheme == "ssh" and route.mode == "proxy") else '',
        'python_exe': sys.executable, 'connect_timeout_s': float(_CONNECT_TIMEOUT_S),
    })
    for name in plan['unset']:
        child_env.pop(name, None)
    child_env.update(plan['set'])


def _classify_network_output(output: str) -> str:
    return _rust_bridge.call('netcmd_classify_output', {'output': output or ''})


def _insert_annotations(output: str, annotations: list[str]) -> str:
    return _rust_bridge.call('netcmd_insert_annotations', {
        'output': output,
        'annotations': list(annotations),
    })


def finalize_network_command(
    prepared: "PreparedNetworkCommand | None", output: str
) -> str:
    """Report the real outcome and add credential-free model diagnostics (Rust engine)."""
    if prepared is None or not prepared.selected:
        return output
    route = prepared.route
    assert route is not None
    is_package = prepared.target.command_kind.startswith('package:')
    fin = _rust_bridge.call('netcmd_finalize_output', {
        'mode': route.mode,
        'route_id': route.route_id,
        'display_origin': prepared.target.display_origin,
        'decision_reason': prepared.decision_reason,
        'probe_ms': float(prepared.probe_ms),
        'is_package': is_package,
        'output': output or '',
    })
    outcome = fin['outcome']
    route_ok = bool(fin['route_ok'])
    if not is_package:
        try:
            _route_manager.report(
                prepared.target.probe_url,
                route,
                route_ok,
                failure_kind=outcome if not route_ok else "network_fail",
            )
            if route.pool_id:
                from lib.proxy import pool_note_outcome
                pool_note_outcome(route.pool_id, route_ok)
        except Exception as error:
            logger.debug("[CommandNet] outcome report failed (%s)", type(error).__name__)
    return fin['rendered']


def format_network_preflight_failure(
    command: str, prepared: PreparedNetworkCommand
) -> str:
    """Return a normal run-command refusal (no fake process exit marker)."""
    return _rust_bridge.call('netcmd_format_preflight_failure', {
        'command': command,
        'display_origin': prepared.target.display_origin,
        'error': prepared.error,
        'attempted_route_ids': list(prepared.attempted_route_ids),
    })


def reset_for_test() -> None:
    """Reset bounded process-local health without touching proxy settings."""
    global _observed_proxy_topology_epoch
    with _tracked_targets_lock:
        _tracked_targets.clear()
        _observed_proxy_topology_epoch = None
    _route_manager.reset()
