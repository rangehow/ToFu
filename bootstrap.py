#!/usr/bin/env python3
"""bootstrap.py — Thin shim delegating smart launch/repair to Rust ``tofu bootstrap``.

Wave 7A retired the Python launcher, status page, installer, and provider
catalogue internals into ``packages/tofu-cli`` (``tofu bootstrap``). This facade
retains CLI compatibility (--help/--version/dotenv preflight) and historical
re-exports for external test harnesses.
"""
from __future__ import annotations

import os
import socket  # noqa: F401
import sys
import time  # noqa: F401
import urllib.error  # noqa: F401
import urllib.parse  # noqa: F401
import urllib.request  # noqa: F401


def _print_cli_help() -> None:
    print(
        'usage: python bootstrap.py\n\n'
        'Start Tofu with automatic dependency diagnosis and bounded repair.\n'
        'Server configuration is read from the environment and project .env.\n'
        'This repair launcher does not accept server command-line options.\n\n'
        'For normal managed startup, prefer: python server.py\n'
        'For lifecycle diagnostics, run:  python serverctl.py doctor\n'
        'For this help, run:              python bootstrap.py --help'
    )


if __name__ == '__main__':
    if any(arg in ('-h', '--help') for arg in sys.argv[1:]):
        _print_cli_help()
        raise SystemExit(0)
    if '--version' in sys.argv[1:]:
        try:
            with open(os.path.join(os.path.dirname(__file__), 'VERSION'), encoding='utf-8') as _vf:
                _version = _vf.read().strip() or 'unknown'
        except OSError:
            _version = 'unknown'
        print(f'Tofu {_version}')
        raise SystemExit(0)
    if sys.argv[1:]:
        print(
            'bootstrap.py: server command-line options are not supported; '
            'use `python server.py [SERVER_OPTIONS]`, or put persistent '
            'settings such as PORT in the project .env.',
            file=sys.stderr,
        )
        raise SystemExit(2)

from bootstrap_pkg.env_reexec import (
    BASE_DIR,
    _tofu_export_env_native_paths,
    _tofu_maybe_reexec_into_env,
)

_tofu_maybe_reexec_into_env()

from bootstrap_pkg.runtime import _load_dotenv

try:
    _load_dotenv()
except OSError as _dotenv_error:
    if __name__ != '__main__':
        raise
    print(f'[bootstrap] Invalid project .env: {_dotenv_error}', file=sys.stderr)
    print(
        '[bootstrap] Fix or replace the project .env, then run '
        '`python serverctl.py doctor`.',
        file=sys.stderr,
    )
    raise SystemExit(2) from None

from bootstrap_pkg.install import (
    _CONDA_PYTHON_DEPS,
    _CRITICAL_BOOT_PACKAGES,
    _INSTALL_BLOCKLIST,
    PIP_TIMEOUT,
    _is_import_or_package_error,
    _is_mypyc_error,
    _pip_install,
    _running_in_conda_env,
    _try_conda_install_deps,
    _try_fix_mypyc,
    _try_requirements_txt,
)
from bootstrap_pkg.launcher import MAX_REPAIR_ROUNDS, _is_external_kill, main
from bootstrap_pkg.providers import (
    _BUILTIN_PROVIDER_TEMPLATES,
    _bootstrap_choose_model,
    _bootstrap_data_root,
    _bootstrap_discover_models,
    _bootstrap_infer_capabilities,
    _bootstrap_persist_provider,
    _bootstrap_template_models,
    _load_provider_templates,
)

__all__ = [
    'socket', 'urllib', 'BASE_DIR', '_tofu_export_env_native_paths',
    '_tofu_maybe_reexec_into_env', '_load_dotenv',
    '_BUILTIN_PROVIDER_TEMPLATES', '_bootstrap_choose_model',
    '_bootstrap_data_root', '_bootstrap_discover_models',
    '_bootstrap_infer_capabilities', '_bootstrap_persist_provider',
    '_bootstrap_template_models', '_load_provider_templates',
    '_CONDA_PYTHON_DEPS', '_CRITICAL_BOOT_PACKAGES', '_INSTALL_BLOCKLIST',
    'PIP_TIMEOUT', '_is_import_or_package_error', '_is_mypyc_error',
    '_pip_install', '_running_in_conda_env', '_try_conda_install_deps',
    '_try_fix_mypyc', '_try_requirements_txt',
    'MAX_REPAIR_ROUNDS', '_is_external_kill', 'main',
]

if __name__ == '__main__':
    raise SystemExit(main())
