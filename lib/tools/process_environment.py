"""Child environment contract shared by every child process Tofu starts (pure-Rust backed)."""
from __future__ import annotations

import os
import shutil
import sys

from lib.tools import _rust_bridge as _bridge
from runtime_path_policy import get_runtime_base


def _is_sensitive_inherited_env(name: str) -> bool:
    return bool(_bridge.call('is_sensitive_inherited_env', {'name': str(name)}))


def inherited_child_environment() -> dict[str, str]:
    """This process's environment as every child Tofu starts receives it."""
    snapshot = dict(os.environ)
    return dict(_bridge.call('filter_inherited_child_environment', {'environ': snapshot}))


def validate_environment(environment: dict[str, str]) -> dict[str, str]:
    for key, value in environment.items():
        if not isinstance(key, str):
            raise ValueError('Invalid subprocess environment variable name')
        if not isinstance(value, str):
            raise ValueError('Subprocess environment values must be strings without NUL')
    _bridge.call('validate_environment', {'environ': environment}, strict=True)
    return environment


def tool_cache_root() -> str:
    # A process read, not a caller's mapping: scripts/check_config_knobs.py
    # inventories only process-environment reads.
    return os.environ.get('TOFU_MCP_CACHE_DIR') or os.path.join(
        get_runtime_base(), 'data', 'mcp-cache')


def bind_runtime_base(environment: dict[str, str]) -> None:
    """Give an agent or MCP child this process's Tofu runtime base."""
    environment.setdefault('TOFU_DATA_DIR', os.path.join(get_runtime_base(), 'data'))


def tool_cache_defaults(cache_root: str) -> dict[str, str]:
    root = os.path.abspath(cache_root)
    share = os.path.join(root, 'share')
    return {
        'UV_CACHE_DIR': os.path.join(root, 'uv'),
        'XDG_CACHE_HOME': root,
        'npm_config_cache': os.path.join(root, 'npm'),
        'PIP_CACHE_DIR': os.path.join(root, 'pip'),
        'XDG_DATA_HOME': share,
        'UV_PYTHON_INSTALL_DIR': os.path.join(share, 'uv', 'python'),
        'UV_TOOL_DIR': os.path.join(share, 'uv', 'tools'),
        'UV_TOOL_BIN_DIR': os.path.join(root, 'bin'),
        'UV_LINK_MODE': 'copy',
    }


def bundled_toolchain_bins() -> list[str]:
    """Project-bundled toolchain bins that outrank the home directories."""
    repo_root = os.path.dirname(os.path.dirname(os.path.dirname(
        os.path.abspath(__file__))))
    bins = [os.path.join(repo_root, '.tofu', 'node-toolchain', 'bin')]
    return [path for path in bins if os.path.isdir(path)]


def node_executable() -> str | None:
    """Absolute path of a Node binary that can actually RUN on this host."""
    for directory in bundled_toolchain_bins():
        candidate = os.path.join(directory, 'node')
        if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
            return candidate
    return shutil.which('node')


def apply_tool_paths(environment: dict[str, str], *, interpreter_first=False,
                     cache_root: str | None = None) -> None:
    """Discover installed tools again on every spawn, including after installers."""
    validate_environment(environment)
    if cache_root is not None:
        from chromium_env import playwright_registry
        registry = playwright_registry(environment)
        for key, value in tool_cache_defaults(cache_root).items():
            environment.setdefault(key, value)
        if registry and playwright_registry(environment) != registry:
            environment['PLAYWRIGHT_BROWSERS_PATH'] = registry
    home = environment.get('HOME') or environment.get('USERPROFILE')
    bins = bundled_toolchain_bins()
    if interpreter_first and sys.executable:
        bins.append(os.path.dirname(os.path.abspath(sys.executable)))
        bins.append(os.path.join(sys.base_prefix, 'Scripts' if os.name == 'nt' else 'bin'))
    if environment.get('UV_TOOL_BIN_DIR'):
        bins.append(environment['UV_TOOL_BIN_DIR'])
    if home:
        bins.extend([os.path.join(home, '.local', 'bin'),
                     os.path.join(home, '.cargo', 'bin')])
    if environment.get('CARGO_HOME'):
        bins.append(os.path.join(environment['CARGO_HOME'], 'bin'))
    npm_prefix = environment.get('npm_config_prefix') or environment.get('NPM_CONFIG_PREFIX')
    if npm_prefix:
        bins.append(npm_prefix if os.name == 'nt' else os.path.join(npm_prefix, 'bin'))
    environment['PATH'] = str(
        _bridge.call(
            'merge_tool_path',
            {
                'bins': bins,
                'existing': environment.get('PATH', os.defpath),
                'path_sep': os.pathsep,
            },
        )
    )
    validate_environment(environment)


def resolve_executable(command: str, environment: dict[str, str], *, cwd: str | None = None) -> str | None:
    """Resolve against the mapping the child will actually receive."""
    validate_environment(environment)
    path = environment.get('PATH', os.defpath)
    if cwd is not None:
        path = os.pathsep.join(entry if os.path.isabs(entry) else os.path.join(cwd, entry)
                               for entry in path.split(os.pathsep))
        if os.path.dirname(command) and not os.path.isabs(command):
            command = os.path.join(cwd, command)
    resolved = shutil.which(command, path=path)
    return os.path.abspath(resolved) if resolved else None


def environment_report(environment: dict[str, str], commands=(), *, cwd=None) -> dict:
    """Read-only, credential-free diagnostic of the final launch mapping."""
    validate_environment(environment)
    return {
        'path': environment.get('PATH', '').split(os.pathsep),
        'python_environment': environment.get('VIRTUAL_ENV'),
        'tool_bin': environment.get('UV_TOOL_BIN_DIR'),
        'executables': {command: resolve_executable(command, environment, cwd=cwd)
                        for command in commands},
    }
