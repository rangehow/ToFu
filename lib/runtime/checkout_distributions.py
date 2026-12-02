"""Installed first-party distributions load from the checkout that boots Tofu."""
from __future__ import annotations

from collections.abc import Mapping
import importlib
import importlib.machinery
import importlib.metadata
import os
from pathlib import Path
import sys

from lib.runtime._rust_bridge import call as _rust_call

CHECKOUT_DISTRIBUTIONS: Mapping[str, str] = {
    'tofu-environments': 'packages/tofu-environments',
    'tofu-meituan-environments': 'bundles/meituan/environment-provider',
}


def _canonical(name: str) -> str:
    return str(_rust_call('runtime.checkout_distributions.canonical_name', {'name': name}))


def installed_checkout_roots(project, distributions: Mapping[str, str] = CHECKOUT_DISTRIBUTIONS) -> tuple[str, ...]:
    plan = _rust_call('runtime.checkout_distributions.plan_member_candidates', {
        'project': os.fspath(project), 'distributions': dict(distributions),
        'sys_path': list(sys.path), 'cwd': os.getcwd(),
    })
    return tuple(root for name, root in plan['candidates']
                 if next(iter(importlib.metadata.distributions(name=name, path=plan['elsewhere'])), None))


class _CheckoutDistribution(importlib.metadata.Distribution):
    def __init__(self, root: str, declared: str) -> None:
        built = _rust_call('runtime.checkout_distributions.build_metadata_files', {'root': root, 'declared': declared})
        self._root, self._canonical_name, self._files = root, built['canonical_name'], built['files']

    def read_text(self, filename):
        return self._files.get(filename)

    def locate_file(self, path):
        return Path(self._root) / path


class _CheckoutDistributionFinder(importlib.metadata.DistributionFinder):
    def __init__(self, distributions: Mapping[str, _CheckoutDistribution]) -> None:
        self._distributions = dict(distributions)

    @staticmethod
    def find_spec(fullname, path=None, target=None):
        return None

    def find_distributions(self, context=None):
        context = context or importlib.metadata.DistributionFinder.Context()
        searched = {os.path.abspath(entry or os.curdir) for entry in context.path}
        wanted = None if context.name is None else _canonical(context.name)
        for root, distribution in self._distributions.items():
            if root in searched and wanted in (None, distribution._canonical_name):
                yield distribution


def serve_installed_from_checkout(project, distributions: Mapping[str, str] = CHECKOUT_DISTRIBUTIONS) -> tuple[str, ...]:
    roots = installed_checkout_roots(project, distributions)
    declared = {os.path.join(os.path.abspath(project), rel): name for name, rel in distributions.items()}
    finder = _CheckoutDistributionFinder({root: _CheckoutDistribution(root, declared[root]) for root in roots})
    if roots:
        sys.path[0:0] = [root for root in roots if root not in sys.path]
        position = next((i for i, item in enumerate(sys.meta_path)
                         if item is importlib.machinery.PathFinder), len(sys.meta_path))
        sys.meta_path.insert(position, finder)
        importlib.invalidate_caches()
    return roots
