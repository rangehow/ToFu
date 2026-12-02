"""lib/env_health.py — Detect half-overwritten site-packages installs (pure-Rust backed)."""

from __future__ import annotations

from dataclasses import dataclass, field
import os
import sysconfig

from lib._core_lib_rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)


@dataclass
class EnvIssue:
    kind: str
    package: str
    detail: str
    paths: list[str] = field(default_factory=list)
    severity: str = 'error'

    def __str__(self) -> str:
        return f'[{self.severity}:{self.kind}] {self.package}: {self.detail}'


def _issue_from_dict(d: dict) -> EnvIssue:
    return EnvIssue(
        kind=str(d['kind']),
        package=str(d['package']),
        detail=str(d['detail']),
        paths=list(d.get('paths') or []),
        severity=str(d.get('severity') or 'error'),
    )


def _issue_to_dict(issue: EnvIssue) -> dict:
    return {
        'kind': issue.kind, 'package': issue.package, 'detail': issue.detail,
        'paths': list(issue.paths), 'severity': issue.severity,
    }


def canonical_name(name: str) -> str:
    return str(_rust_call('env_health.canonical_name', {'name': str(name)}))


def _strip_ext_suffix(filename: str) -> str | None:
    return _rust_call('env_health.strip_ext_suffix', {'filename': str(filename)})


def find_duplicate_dist_info(site_packages: str) -> list[EnvIssue]:
    try:
        entries = os.listdir(site_packages)
    except OSError as e:
        logger.debug('env_health: cannot list %s: %s', site_packages, e)
        return []
    rows = _rust_call('env_health.analyze_dist_info', {'entries': entries})
    return [_issue_from_dict(r) for r in rows]


def _load_recorded_paths(site_packages: str) -> list[str]:
    recorded: set[str] = set()
    try:
        entries = os.listdir(site_packages)
    except OSError as e:
        logger.debug('env_health: cannot list %s: %s', site_packages, e)
        return []
    for dirname in entries:
        if not dirname.endswith('.dist-info'):
            continue
        record_path = os.path.join(site_packages, dirname, 'RECORD')
        try:
            with open(record_path, 'r', encoding='utf-8') as fh:
                for line in fh:
                    line = line.strip()
                    if not line:
                        continue
                    rel = line.split(',', 1)[0].strip()
                    if rel:
                        recorded.add(rel.replace('\\', '/'))
        except OSError as e:
            logger.debug('env_health: cannot read RECORD in %s: %s', dirname, e)
    return list(recorded)


def find_shadow_so(site_packages: str) -> list[EnvIssue]:
    recorded = _load_recorded_paths(site_packages)
    candidates: list[str] = []
    for root, dirs, files in os.walk(site_packages):
        dirs[:] = [d for d in dirs if d.isidentifier()]
        for fname in files:
            base = _strip_ext_suffix(fname)
            if base is None:
                continue
            if not os.path.isfile(os.path.join(root, base + '.py')):
                continue
            candidates.append(os.path.relpath(os.path.join(root, fname), site_packages))
    rows = _rust_call('env_health.analyze_shadow_so', {
        'candidates': candidates, 'recorded': recorded,
    })
    return [_issue_from_dict(r) for r in rows]


def scan_site_packages(site_packages: str) -> list[EnvIssue]:
    if not os.path.isdir(site_packages):
        logger.debug('env_health: not a directory: %s', site_packages)
        return []
    dupes = find_duplicate_dist_info(site_packages)
    shadows = find_shadow_so(site_packages)
    rows = _rust_call('env_health.correlate_issues', {
        'dupes': [_issue_to_dict(d) for d in dupes],
        'shadows': [_issue_to_dict(s) for s in shadows],
    })
    return [_issue_from_dict(r) for r in rows]


def _candidate_site_dirs() -> list[str]:
    dirs: list[str] = []
    for key in ('purelib', 'platlib'):
        try:
            p = sysconfig.get_paths().get(key)
        except Exception as e:
            logger.debug('env_health: sysconfig.get_paths failed: %s', e)
            p = None
        if p and os.path.isdir(p) and p not in dirs:
            dirs.append(p)
    return dirs


def scan_current_env() -> list[EnvIssue]:
    issues: list[EnvIssue] = []
    for d in _candidate_site_dirs():
        issues.extend(scan_site_packages(d))
    return issues
