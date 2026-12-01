"""Pre-boot dependency manifest and thin shim delegating to Rust ``tofu install``.

Wave 7A retired the Python conda/pip/mypyc installer logic into
``packages/tofu-cli/src/bootstrap_install.rs``. The canonical declarative
conda-forge dependency list remains here so static drift guards
(``test_mcp_sdk_pin_bounded.py`` and ``test_bootstrap_conda_deps_coverage.py``)
stay synchronized with Rust ``CONDA_PYTHON_DEPS``.
"""
from __future__ import annotations

import json
import os
import sys

from .env_reexec import BASE_DIR
from .runtime import run_tofu

PIP_TIMEOUT = 300

_INSTALL_BLOCKLIST = frozenset({
    'python', 'python3', 'gcc', 'g++', 'make', 'cmake', 'apt', 'yum',
    'brew', 'sudo', 'pip', 'setuptools', 'wheel',
})

_CONDA_PYTHON_DEPS = [
    'quart>=0.20',
    'hypercorn>=0.17',
    'orjson>=3.9',
    'psycopg>=3.2',
    'psycopg-pool>=3.2',
    'requests>=2.31',
    'psutil>=5.9',
    'trafilatura>=2.3.1',
    'playwright>=1.40',
    'pillow>=13.0.0',
    'python-pptx>=0.6.21',
    'defusedxml>=0.7.1',
    'fonttools>=4.40',
    'brotli>=1.1',
    'lxml>=5.3',
    'lxml_html_clean>=0.4',
    'mcp>=2,<3',
]

_CRITICAL_BOOT_PACKAGES = ('quart', 'hypercorn', 'orjson')


def _running_in_conda_env() -> bool:
    return bool(sys.prefix and os.path.isdir(os.path.join(sys.prefix, 'conda-meta')))


def _is_import_or_package_error(stderr_text: str) -> bool:
    return any(ind in stderr_text for ind in (
        'ModuleNotFoundError', 'ImportError', 'No module named',
        'cannot import name', 'pkg_resources.DistributionNotFound',
        'No matching distribution found',
    ))


def _is_mypyc_error(stderr_text: str) -> bool:
    return '__mypyc' in stderr_text


def _try_conda_install_deps() -> bool:
    res = run_tofu(['install', 'conda-deps', '--project', BASE_DIR, '--prefix', sys.prefix])
    return res.returncode == 0


def _try_requirements_txt() -> bool:
    res = run_tofu([
        'install', 'requirements', '--project', BASE_DIR,
        '--python', sys.executable, '--prefix', sys.prefix,
    ])
    return res.returncode == 0


def _pip_install(packages: list[str]) -> tuple[bool, str]:
    if not isinstance(packages, list) or not all(isinstance(p, str) for p in packages):
        return False, 'Expected between 1 and 32 Python package suggestions.'
    res = run_tofu(['install', 'pip', '--project', BASE_DIR, '--python', sys.executable, *packages])
    try:
        payload = json.loads(res.stdout)
        return bool(payload.get('ok')), str(payload.get('output') or '')
    except ValueError:
        return False, (res.stderr or res.stdout).strip()


def _try_fix_mypyc(stderr_text: str) -> bool:
    res = run_tofu(
        ['install', 'mypyc', '--project', BASE_DIR, '--python', sys.executable],
        input_text=stderr_text,
    )
    return res.returncode == 0
