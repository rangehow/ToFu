"""Execution generation identity; no application boot or durable-state access."""
from __future__ import annotations

from pathlib import Path
import sys

from serverctl_pkg._rust_bridge import call as _rust_call

PLAN_FORMAT = 'tofu.execution-plan/v1'
SOURCE_FIELDS = frozenset({'sourceSha256', 'sourceFiles'})
PLAN_FIELDS = SOURCE_FIELDS | {'format', 'python', 'environmentFingerprint', 'configurationSha256'}
SOURCE_CHANGED_BEFORE_BOOT = 'source_changed_before_boot'


class ExecutionSourceChanged(RuntimeError):
    """Only executable source changed; no new launch policy is admitted."""


source_only_change = lambda expected, actual: bool(_rust_call('serverctl_eplan_source_only_change', {'expected': expected, 'actual': actual}))
require_plan_match = lambda expected, actual, *, stage: _rust_call('serverctl_eplan_require_plan_match', {'expected': expected, 'actual': actual, 'stage': stage})


def prepare_plan(project: Path, environment: dict[str, str], *, python: str = sys.executable) -> dict:
    from lib.runtime.checkout_distributions import installed_checkout_roots
    from lib.runtime.pinned_import_source import application_sources, source_identity
    project = project.resolve()
    policy = prepare_launch_policy(project, environment, python=python)
    search = Path(environment.get('TOFU_SEARCH_PATH') or project / 'packages/tofu-search')
    roots = [project] + ([search.resolve()] if search.is_dir() else []) + [Path(r) for r in installed_checkout_roots(project)]
    sources = {Path(p) for r in roots for p in application_sources(str(r))}

    def read_sources():
        for path in sorted(sources):
            b, data, a = path.stat(), path.read_bytes(), path.stat()
            if (b.st_dev, b.st_ino, b.st_size, b.st_mtime_ns, b.st_ctime_ns) != (a.st_dev, a.st_ino, a.st_size, a.st_mtime_ns, a.st_ctime_ns):
                raise ExecutionSourceChanged(f'Execution source changed during preparation: {path}')
            yield str(path), data
    return {**policy, **source_identity(read_sources())}


def prepare_launch_policy(project: Path, environment: dict[str, str], *, python: str = sys.executable) -> dict:
    from lib.storage.storage_boundary import require_exclusive_sidecar_boundary
    from runtime_guards import without_materialized_resource_defaults
    from serverctl_pkg.runtime_replica import describe_environment, fingerprint
    require_exclusive_sidecar_boundary(project.resolve())
    installed = describe_environment(python)
    return {'format': PLAN_FORMAT, 'python': python,
            'environmentFingerprint': None if installed is None else fingerprint(installed),
            'configurationSha256': _rust_call('serverctl_eplan_config_sha256', {'environment': without_materialized_resource_defaults(environment)})}
