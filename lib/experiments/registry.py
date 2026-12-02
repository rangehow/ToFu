"""Typed experiment provider registry and ``tofu.experiments`` discovery."""

from __future__ import annotations

import os
import threading
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from importlib.metadata import entry_points
from pathlib import Path
from typing import Any

from lib.error_envelope import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)
ENTRY_POINT_GROUP = "tofu.experiments"


class ExperimentPluginError(RuntimeError):
    """Raised for ambiguous, missing, or invalid experiment capabilities."""


_rust_bridge.register_error_type(
    "ExperimentPluginError", lambda _resp, msg: ExperimentPluginError(msg),
)

StrategyResolver = Callable[[Mapping[str, Any]], Mapping[str, Any]]
StrategyConflict = Callable[[Mapping[str, Any]], str | None]
StrategyApply = Callable[[Mapping[str, Any], Mapping[str, Any]], dict[str, Any]]
MetricExtract = Callable[[Mapping[str, Any]], float | bool | None]
AnalyzerRun = Callable[[Mapping[str, Any]], dict[str, Any]]


def implementation_digest(path: str | Path) -> str:
    """Fingerprint one provider source file for immutable experiment specs."""
    return str(_rust_bridge.call("exp_implementation_digest", {"path": os.fspath(Path(path))}))


def _validate(kind: str, **fields: Any) -> None:
    _rust_bridge.call("exp_validate_provider", {"kind": kind, **fields})


@dataclass(frozen=True, slots=True)
class StrategyProvider:
    """Trusted request-policy implementation contributed by one plugin."""

    plugin_id: str
    strategy_id: str
    version: str
    implementation_digest: str
    description: str
    config_schema: Mapping[str, Any]
    resolve: StrategyResolver
    conflict: StrategyConflict
    apply: StrategyApply

    def __post_init__(self) -> None:
        _validate(
            "strategy", plugin_id=self.plugin_id, capability_id=self.strategy_id,
            version=self.version, digest=self.implementation_digest,
            callbacks_callable=(
                callable(self.resolve) and callable(self.conflict) and callable(self.apply)
            ),
        )

    def resolve_config(self, raw: Mapping[str, Any]) -> dict[str, Any]:
        """Resolve and detach one strategy configuration."""
        if not isinstance(raw, Mapping):
            raise ExperimentPluginError("strategy config must be an object")
        value = self.resolve(raw)
        if not isinstance(value, Mapping):
            raise ExperimentPluginError("strategy resolver must return an object")
        from .contracts import _call_contract

        return _call_contract("exp_canonical_clone", {"value": dict(value)})


@dataclass(frozen=True, slots=True)
class MetricProvider:
    """Outcome metric definition with one pure extractor."""

    plugin_id: str
    metric_id: str
    version: str
    implementation_digest: str
    description: str
    unit: str
    direction: str
    extract: MetricExtract

    def __post_init__(self) -> None:
        _validate(
            "metric", plugin_id=self.plugin_id, capability_id=self.metric_id,
            version=self.version, digest=self.implementation_digest,
            unit=self.unit, direction=self.direction, extract_callable=callable(self.extract),
        )


@dataclass(frozen=True, slots=True)
class AnalyzerProvider:
    """Pure report analyzer consuming assignment-unit observations."""

    plugin_id: str
    analyzer_id: str
    version: str
    implementation_digest: str
    description: str
    analyze: AnalyzerRun

    def __post_init__(self) -> None:
        _validate(
            "analyzer", plugin_id=self.plugin_id, capability_id=self.analyzer_id,
            version=self.version, digest=self.implementation_digest,
            analyze_callable=callable(self.analyze),
        )


@dataclass(frozen=True, slots=True)
class ExperimentPlugin:
    """Atomic capability bundle published by one install-time plugin."""

    plugin_id: str
    version: str
    description: str = ""
    strategies: tuple[StrategyProvider, ...] = ()
    metrics: tuple[MetricProvider, ...] = ()
    analyzers: tuple[AnalyzerProvider, ...] = ()

    def __post_init__(self) -> None:
        _validate(
            "plugin", plugin_id=self.plugin_id, version=self.version,
            providers=[
                {"plugin_id": p.plugin_id, "version": p.version}
                for p in (*self.strategies, *self.metrics, *self.analyzers)
            ],
        )


class ExperimentRegistry:
    """Thread-safe, version-aware registry for trusted capabilities."""

    def __init__(self, *, discover: Callable[[], Any] | None = None) -> None:
        self._discover = discover
        self._lock = threading.RLock()
        self._plugins: dict[tuple[str, str], ExperimentPlugin] = {}
        self._strategies: dict[tuple[str, str, str], StrategyProvider] = {}
        self._metrics: dict[tuple[str, str, str], MetricProvider] = {}
        self._analyzers: dict[tuple[str, str, str], AnalyzerProvider] = {}
        self._generation = 0

    @property
    def generation(self) -> int:
        with self._lock:
            return self._generation

    def register(self, plugin: ExperimentPlugin) -> Callable[[], None]:
        """Register one complete bundle or raise before mutating the registry."""
        if not isinstance(plugin, ExperimentPlugin):
            raise ExperimentPluginError("experiment entry point returned no plugin")
        plugin_key = (plugin.plugin_id, plugin.version)
        s_keys = [(i.plugin_id, i.strategy_id, i.version) for i in plugin.strategies]
        m_keys = [(i.plugin_id, i.metric_id, i.version) for i in plugin.metrics]
        a_keys = [(i.plugin_id, i.analyzer_id, i.version) for i in plugin.analyzers]
        with self._lock:
            _rust_bridge.call("exp_registry_check_register", {
                "plugin_id": plugin.plugin_id, "version": plugin.version,
                "existing_plugins": [list(k) for k in self._plugins],
                "existing_strategies": [list(k) for k in self._strategies],
                "existing_metrics": [list(k) for k in self._metrics],
                "existing_analyzers": [list(k) for k in self._analyzers],
                "strategy_keys": [list(k) for k in s_keys],
                "metric_keys": [list(k) for k in m_keys],
                "analyzer_keys": [list(k) for k in a_keys],
            })
            self._plugins[plugin_key] = plugin
            self._strategies.update(zip(s_keys, plugin.strategies))
            self._metrics.update(zip(m_keys, plugin.metrics))
            self._analyzers.update(zip(a_keys, plugin.analyzers))
            self._generation += 1

        disposed = False

        def dispose() -> None:
            nonlocal disposed
            with self._lock:
                if disposed or self._plugins.get(plugin_key) is not plugin:
                    disposed = True
                    return
                disposed = True
                self._plugins.pop(plugin_key, None)
                for mapping, keys, items in (
                    (self._strategies, s_keys, plugin.strategies),
                    (self._metrics, m_keys, plugin.metrics),
                    (self._analyzers, a_keys, plugin.analyzers),
                ):
                    for key, provider in zip(keys, items):
                        if mapping.get(key) is provider:
                            mapping.pop(key, None)
                self._generation += 1

        return dispose

    def _require_provider(
        self, providers: Mapping[tuple[str, str, str], Any], *,
        kind: str, plugin_id: str, capability_id: str, version: str | None,
    ) -> Any:
        version = _rust_bridge.call("exp_registry_validate_version", {"version": version})
        if self._discover is not None and (
            version is None or (plugin_id, capability_id, version) not in providers
        ):
            self._discover()
        with self._lock:
            by_version = {
                ver: provider for (pid, cid, ver), provider in providers.items()
                if pid == plugin_id and cid == capability_id
            }
        matched = _rust_bridge.call("exp_registry_select_version", {
            "kind": kind, "plugin_id": plugin_id, "capability_id": capability_id,
            "version": version, "available_versions": list(by_version),
        })
        return by_version[matched]

    def require_strategy(self, plugin_id: str, strategy_id: str, version: str | None = None) -> StrategyProvider:
        return self._require_provider(self._strategies, kind="strategy", plugin_id=plugin_id, capability_id=strategy_id, version=version)

    def require_metric(self, plugin_id: str, metric_id: str, version: str | None = None) -> MetricProvider:
        return self._require_provider(self._metrics, kind="metric", plugin_id=plugin_id, capability_id=metric_id, version=version)

    def require_analyzer(self, plugin_id: str, analyzer_id: str, version: str | None = None) -> AnalyzerProvider:
        return self._require_provider(self._analyzers, kind="analyzer", plugin_id=plugin_id, capability_id=analyzer_id, version=version)

    def catalog(self) -> dict[str, Any]:
        """Return callback-free provider metadata for settings and tooling."""
        with self._lock:
            plugins = list(self._plugins.values())
        return _rust_bridge.call("exp_registry_catalog", {
            "plugins": [{
                "pluginId": p.plugin_id, "version": p.version, "description": p.description,
                "strategies": [{
                    "strategyId": s.strategy_id, "description": s.description,
                    "implementationDigest": s.implementation_digest,
                    "configSchema": dict(s.config_schema),
                } for s in p.strategies],
                "metrics": [{
                    "metricId": m.metric_id, "description": m.description,
                    "unit": m.unit, "direction": m.direction,
                    "implementationDigest": m.implementation_digest,
                } for m in p.metrics],
                "analyzers": [{
                    "analyzerId": a.analyzer_id, "description": a.description,
                    "implementationDigest": a.implementation_digest,
                } for a in p.analyzers],
            } for p in plugins],
        })


_REGISTRY = ExperimentRegistry(discover=lambda: discover_experiment_plugins())
_LOAD_LOCK = threading.RLock()
_BUILTINS_LOADED = False
_DISCOVERY_LOADED = False


def _load_builtins() -> None:
    global _BUILTINS_LOADED
    with _LOAD_LOCK:
        if _BUILTINS_LOADED:
            return
        from .builtin_context_cost import plugin
        from .builtin_long_agent import plugin as long_agent_plugin

        _REGISTRY.register(plugin())
        _REGISTRY.register(long_agent_plugin())
        _BUILTINS_LOADED = True


def discover_experiment_plugins(*, entries: Any = None, fail_fast: bool = False) -> int:
    """Discover external bundles once; active references remain fail-loud."""
    global _DISCOVERY_LOADED
    with _LOAD_LOCK:
        if entries is None and _DISCOVERY_LOADED:
            return 0
        try:
            selected = entry_points(group=ENTRY_POINT_GROUP) if entries is None else entries
        except TypeError:
            selected = entry_points().get(ENTRY_POINT_GROUP, [])
        except Exception as exc:
            if fail_fast:
                raise ExperimentPluginError("experiment discovery failed") from exc
            logger.warning("[Experiments] plugin discovery failed: %s", exc)
            return 0
        loaded = 0
        for entry in selected:
            name = str(getattr(entry, "name", "plugin"))
            try:
                value = entry.load()
                value = value() if callable(value) else value
                for bundle in (value if isinstance(value, (list, tuple)) else [value]):
                    _REGISTRY.register(bundle)
                    loaded += 1
            except Exception as exc:
                if fail_fast:
                    raise ExperimentPluginError(f"experiment plugin {name!r} failed") from exc
                logger.warning("[Experiments] optional plugin %r failed: %s", name, exc, exc_info=True)
        if entries is None:
            _DISCOVERY_LOADED = True
        return loaded


def registry(*, discover: bool = True) -> ExperimentRegistry:
    """Return the process registry after mounting built-in capabilities."""
    _load_builtins()
    if discover:
        discover_experiment_plugins()
    return _REGISTRY


__all__ = [
    "AnalyzerProvider", "ENTRY_POINT_GROUP", "ExperimentPlugin",
    "ExperimentPluginError", "ExperimentRegistry", "MetricProvider",
    "StrategyProvider", "discover_experiment_plugins",
    "implementation_digest", "registry",
]
