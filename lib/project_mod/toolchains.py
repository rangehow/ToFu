"""Per-project persistent toolchain registry: ``tofu.toolchains.json`` at the project root.

Validation, loading, environment application, and status probing are backed by
``tofu-project-cli`` (``packages/tofu-project/src/toolchains_core.rs``).
"""
from __future__ import annotations

import json
import os
import tempfile

from lib.project_mod import _rust_bridge

REGISTRY_FILENAME = 'tofu.toolchains.json'


class ToolchainRegistryError(ValueError):
    """The project's toolchain registry cannot be applied; names the file and the fix."""


def _temporary_roots() -> list[str]:
    roots = {'/tmp', '/var/tmp', '/dev/shm', tempfile.gettempdir()}
    return sorted({os.path.realpath(root) for root in roots})


def _default_is_temporary_location(path: str) -> bool:
    return bool(_rust_bridge.call('tc_is_temporary', {
        'path': path, 'tmp_roots': _temporary_roots(),
    }))


is_temporary_location = _default_is_temporary_location


def _effective_tmp_roots() -> list[str]:
    return _temporary_roots() if is_temporary_location is _default_is_temporary_location else []


def _check_monkeypatched_temp(parsed: dict | None, source: str) -> dict | None:
    if parsed is None or is_temporary_location is _default_is_temporary_location:
        return parsed
    for name, spec in parsed.items():
        if is_temporary_location(spec['location']):
            raise ToolchainRegistryError(
                f'{source}: toolchain {name}: location {spec["location"]} is under a temporary root '
                f'({", ".join(_temporary_roots())}), which is erased between hosts and tasks; '
                f'install it on persistent storage instead. Fix {REGISTRY_FILENAME} '
                '(see docs/PROJECT_TOOLCHAINS.md); commands of this project refuse to start until it is valid.')
    return parsed


def parse_registry(document, source: str = REGISTRY_FILENAME) -> dict:
    parsed = _rust_bridge.call('tc_parse_registry', {
        'document': document, 'source': source, 'tmp_roots': _effective_tmp_roots(),
    })
    return _check_monkeypatched_temp(parsed, source)


def registry_path(root: str) -> str:
    return os.path.join(root, REGISTRY_FILENAME)


def load_registry(root: str | None) -> dict | None:
    if not root:
        return None
    parsed = _rust_bridge.call('tc_load_registry', {
        'root': str(root), 'tmp_roots': _effective_tmp_roots(),
    })
    return _check_monkeypatched_temp(parsed, registry_path(str(root)))


def installed(spec: dict) -> bool:
    return os.path.isdir(spec['location'])


def apply_project_toolchains(environment: dict[str, str], root: str | None) -> list[str]:
    if not root:
        return []
    if is_temporary_location is not _default_is_temporary_location:
        load_registry(root)
    res = _rust_bridge.call('tc_apply', {
        'existing_path': environment.get('PATH'),
        'defpath': os.defpath,
        'root': str(root),
        'tmp_roots': _effective_tmp_roots(),
    })
    if not res:
        return []
    environment.update(res['env_updates'])
    if res.get('remove_missing'):
        environment.pop('TOFU_TOOLCHAINS_MISSING', None)
    return list(res['missing'])


def missing_toolchain_notices(environment, exit_code) -> list[str]:
    names = (environment or {}).get('TOFU_TOOLCHAINS_MISSING')
    return list(_rust_bridge.call('tc_missing_notices', {
        'missing_names': names, 'exit_code': int(exit_code) if isinstance(exit_code, int) else -1,
    }))


def status(root: str) -> list[dict]:
    if is_temporary_location is not _default_is_temporary_location:
        load_registry(root)
    return list(_rust_bridge.call('tc_status', {
        'root': str(root), 'tmp_roots': _effective_tmp_roots(),
    }))


def install(root: str, name: str, *, run=None) -> int:
    registry = load_registry(root) or {}
    if name not in registry:
        raise ToolchainRegistryError(f'{registry_path(root)} declares no toolchain {name!r}')
    spec = registry[name]
    import subprocess
    environment = {**os.environ, 'TOOLCHAIN_LOCATION': spec['location']}
    run = run or (lambda argv, env: subprocess.run(argv, env=env, cwd=root).returncode)
    return run(['sh', '-ec', spec['install']], environment)


def main(argv=None) -> int:
    import argparse
    parser = argparse.ArgumentParser(prog='python3 -m lib.project_mod.toolchains',
                                     description='Inspect or install the project toolchains of tofu.toolchains.json.')
    parser.add_argument('--project', default=os.getcwd(), help='project root (default: current directory)')
    sub = parser.add_subparsers(dest='action', required=True)
    sub.add_parser('status', help='list declared toolchains and whether each is installed')
    installer = sub.add_parser('install', help="run a toolchain's install recipe")
    installer.add_argument('name')
    arguments = parser.parse_args(argv)
    root = os.path.abspath(arguments.project)
    if arguments.action == 'status':
        print(json.dumps(status(root), indent=2))
        return 0
    return install(root, arguments.name)


if __name__ == '__main__':
    raise SystemExit(main())
