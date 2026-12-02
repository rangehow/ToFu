"""Lazy, reconstructible runtime dependencies for an owned task worktree.

Entry point: prepare_workspace_runtime(source, workspace). Python gets a
private environment prefix with the source's installed packages readable;
pip writes stay local. Node packages are shared through an ignored private directory;
the frontend toolchain's caches stay local to each checkout.
The caller owns task authorization, serialization and durable path receipts.
"""
from __future__ import annotations

import os
import shlex
import shutil
from pathlib import Path
import subprocess

from lib.project_mod import _rust_bridge

NODE_TOOL_CACHE_DIRECTORIES = frozenset({'.vite', '.vite-temp', '.vitest-cache'})
SOURCE_PACKAGES_PTH = 'tofu-source-packages.pth'


def _includes_system_site_packages(environment: Path) -> bool:
    return bool(_rust_bridge.call('wr_includes_system_site_packages', {'env_path': str(environment)}))


def _align_system_site_packages(source_env: Path, task_env: Path) -> None:
    _rust_bridge.call('wr_align_system_site_packages', {
        'source_env': str(source_env), 'task_env': str(task_env), 'pth_name': SOURCE_PACKAGES_PTH,
    })


def prepare_workspace_runtime(source: str, workspace: str, *, restricted: bool = False) -> list[str]:
    source_root, task_root = Path(source), Path(workspace)
    created = []
    source_env = source_root / '.venv'
    task_env = task_root / '.venv'
    python = source_env / ('Scripts/python.exe' if os.name == 'nt' else 'bin/python')
    source_marked = (source_env / 'pyvenv.cfg').is_file()
    if source_marked and restricted and not source_env.resolve().is_relative_to(source_root.resolve()):
        raise ValueError('Project .venv escapes its authorized environment root')
    if source_marked and not task_env.exists():
        if not python.is_file() or not os.access(python, os.X_OK):
            # Preserve the unavailable Python selection in the private tree;
            # unrelated commands still run, Python cannot select server packages.
            task_env.mkdir()
            try:
                shutil.copyfile(source_env / 'pyvenv.cfg', task_env / 'pyvenv.cfg')
            except BaseException:
                shutil.rmtree(task_env)
                raise
            created.append('.venv')
        else:
            try:
                from lib.tools.process_environment import inherited_child_environment
                environment = inherited_child_environment()
                environment['PYTHONNOUSERSITE'] = '1'
                for key in ('PYTHONHOME', 'PYTHONPATH', 'VIRTUAL_ENV', 'LD_LIBRARY_PATH'):
                    environment.pop(key, None)
                system_site = (['--system-site-packages']
                               if _includes_system_site_packages(source_env) else [])
                subprocess.run([str(python), '-m', 'venv', '--without-pip', *system_site, str(task_env)],
                               env=environment, check=True, capture_output=True, timeout=60)
                code = 'import sysconfig; print(sysconfig.get_path("purelib"))'
                packages = subprocess.run([str(python), '-c', code], env=environment,
                                          check=True, capture_output=True, text=True, timeout=30).stdout.strip()
                local_packages = subprocess.run(
                    [str(task_env / ('Scripts/python.exe' if os.name == 'nt' else 'bin/python')), '-c', code],
                    env=environment, check=True, capture_output=True, text=True, timeout=30).stdout.strip()
                package_root = Path(local_packages)
                if (not package_root.is_relative_to(task_env)
                        or not Path(packages).resolve().is_relative_to(source_env.resolve())):
                    raise ValueError('Workspace Python environment returned an unrelated package directory')
                (package_root / SOURCE_PACKAGES_PTH).write_text(
                    f'import site; site.addsitedir({packages!r})\n', encoding='utf-8')
                if os.name != 'nt':
                    script = '#!/bin/sh\nexec ' + shlex.quote(str(task_env / 'bin/python')) + ' -m pip "$@"\n'
                    for name in ('pip', 'pip3'):
                        pip = task_env / 'bin' / name
                        pip.write_text(script, encoding='utf-8')
                        pip.chmod(0o700)
                created.append('.venv')
            except BaseException:
                if task_env.exists():
                    shutil.rmtree(task_env)
                raise
    elif source_marked and (task_env / 'pyvenv.cfg').is_file():
        _align_system_site_packages(source_env, task_env)
    if _rust_bridge.call('wr_link_node_modules', {
        'source_root': str(source_root), 'task_root': str(task_root),
        'cache_dirs': sorted(NODE_TOOL_CACHE_DIRECTORIES),
    }):
        created.append('node_modules')
    return created
