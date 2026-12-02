"""Payload assembly (README §6): python, site-packages, Tofu tree, uv, launcher."""
from __future__ import annotations

from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import shutil
import subprocess
import tarfile

from .elf import _call_rust
from .fetch import fetch_pinned

HOST_TRIPLE = 'x86_64-unknown-linux-gnu'
PYTHON_MINOR = '3.12'
GUEST_ROOT = '/opt/tofu'
RUNTIME_DIR = Path(__file__).resolve().parents[1]
LAUNCHER = RUNTIME_DIR / 'payload' / 'bin' / 'tofu-local-kernel'
COMPILE_SCRIPT = Path(__file__).resolve().parent / 'compile_pyc.py'
EXCLUDED_SOURCE_TREES = (
    '.github', '.vscode', 'android', 'benchmarks', 'designs', 'ios',
    'packages/tofu-db', 'packages/tofu-runtime', 'packages/vendor',
    'screenshots', 'tests',
)
EXTRAS = ('app',)
OMITTED_DISTRIBUTIONS = ('uv',)
DEFAULT_INDEX = 'https://pypi.org/simple'
TOFUDB_LIBRARY = 'libtofu_db.so'
PROXY_VARIABLES = ('http_proxy', 'https_proxy', 'no_proxy', 'HTTP_PROXY', 'HTTPS_PROXY',
                   'NO_PROXY', 'all_proxy', 'ALL_PROXY')


@dataclass(frozen=True)
class Profile:
    abi: str
    triple: str
    python_platform: str
    machine: str


PROFILES = {
    'arm64-v8a': Profile('arm64-v8a', 'aarch64-unknown-linux-gnu', 'aarch64-manylinux_2_39',
                         'aarch64'),
    'x86_64': Profile('x86_64', 'x86_64-unknown-linux-gnu', 'x86_64-manylinux_2_35', 'x86_64'),
}


class PayloadError(RuntimeError):
    """The payload cannot be assembled from the given inputs."""


def run(command: list[str], *, env: dict | None = None, cwd: Path | None = None,
        capture: bool = False) -> subprocess.CompletedProcess:
    result = subprocess.run(command, env=env, cwd=cwd, capture_output=capture, check=False)
    if result.returncode != 0:
        detail = (result.stderr or b'').decode('utf-8', 'replace').strip()[-4000:] if capture else ''
        raise PayloadError(f'{" ".join(map(str, command))} exited {result.returncode}\n{detail}')
    return result


def tool_environment(home: Path, cache: Path) -> dict:
    """A clean environment for host tools: no inherited TOFU_*, UV_* or PYTHON* state."""
    env = {'PATH': '/usr/bin:/bin', 'HOME': str(home), 'LANG': 'C.UTF-8',
           'UV_CACHE_DIR': str(cache / 'uv'), 'PYTHONHASHSEED': '0',
           'PYTHONDONTWRITEBYTECODE': '1'}
    env.update({name: os.environ[name] for name in PROXY_VARIABLES if name in os.environ})
    return env


def extract_tarball(tarball: Path, destination: Path) -> None:
    destination.mkdir(parents=True, exist_ok=True)
    with tarfile.open(tarball) as archive:
        archive.extractall(destination, filter='tar')


def host_tools(pins: dict, cache: Path, work: Path) -> tuple[Path, Path]:
    python_asset = pins['python_build_standalone']['assets'][HOST_TRIPLE]
    uv_asset = pins['uv']['assets'][HOST_TRIPLE]
    python_root = work / 'host-python'
    if not (python_root / 'python' / 'bin' / 'python3').exists():
        extract_tarball(fetch_pinned(python_asset['url'], python_asset['sha256'], None, cache),
                        python_root)
    uv_root = work / 'host-uv'
    if not (uv_root / f'uv-{HOST_TRIPLE}' / 'uv').exists():
        extract_tarball(fetch_pinned(uv_asset['url'], uv_asset['sha256'], None, cache), uv_root)
    return python_root / 'python' / 'bin' / 'python3', uv_root / f'uv-{HOST_TRIPLE}' / 'uv'


def resolve_commit(repo: Path, revision: str) -> str:
    out = run(['git', '-C', str(repo), 'rev-parse', '--verify', f'{revision}^{{commit}}'],
              capture=True).stdout
    return out.decode('ascii').strip()


def _excluded(path: str) -> bool:
    return any(path == tree or path.startswith(tree + '/') for tree in EXCLUDED_SOURCE_TREES)


def export_source(repo: Path, commit: str, destination: Path, work: Path) -> None:
    archive_path = work / 'source.tar'
    run(['git', '-C', str(repo), 'archive', '--format=tar', '-o', str(archive_path), commit])
    destination.mkdir(parents=True)
    with tarfile.open(archive_path) as archive:
        members = [member for member in archive.getmembers()
                   if member.name != 'pax_global_header' and not _excluded(member.name.rstrip('/'))]
        archive.extractall(destination, members=members, filter='tar')
    archive_path.unlink()


@dataclass
class Requirements:
    """``uv export`` output split by how each requirement can be installed."""
    wheels: list[str]
    sdists: list[str]
    sdist_names: list[str]
    workspace: list[str]


def _lock_payload(lock: dict | Path | str) -> dict:
    if isinstance(lock, dict):
        return {'lock': lock}
    return {'lock_path': os.fspath(lock)}


def split_requirements(exported: str, lock: dict | Path | str) -> Requirements:
    res = _call_rust(
        'android.split_requirements',
        {'exported': exported, **_lock_payload(lock)},
        error_cls=PayloadError,
    )
    return Requirements(res['wheels'], res['sdists'], res['sdist_names'], res['workspace'])


def build_constraints(lock: dict | Path | str) -> str:
    return _call_rust('android.build_constraints', _lock_payload(lock), error_cls=PayloadError)


def install_site_packages(*, uv: Path, host_python: Path, source: Path, site: Path,
                          profile: Profile, env: dict, work: Path) -> dict:
    lock_path = source / 'uv.lock'
    exported = work / 'requirements-export.txt'
    command = [str(uv), 'export', '--frozen', '--no-config', '--format', 'requirements-txt',
               '--no-dev', '--no-emit-project', '--no-editable', '--no-header', '--no-annotate',
               '-o', str(exported)]
    for extra in EXTRAS:
        command += ['--extra', extra]
    for distribution in OMITTED_DISTRIBUTIONS:
        command += ['--no-emit-package', distribution]
    run(command, env=env, cwd=source, capture=True)
    split = split_requirements(exported.read_text(encoding='utf-8'), lock_path)
    constraints = work / 'build-constraints.txt'
    constraints.write_text(build_constraints(lock_path), encoding='utf-8')
    common = [str(uv), 'pip', 'install', '--no-config', '--target', str(site),
              '--python', str(host_python), '--python-platform', profile.python_platform,
              '--no-deps', '--link-mode', 'copy', '--default-index', DEFAULT_INDEX]
    wheels = work / 'requirements-wheels.txt'
    wheels.write_text('\n'.join(split.wheels) + '\n', encoding='utf-8')
    run(common + ['--require-hashes', '--no-build', '-r', str(wheels)], env=env, capture=True)
    if split.sdists:
        sdists = work / 'requirements-sdists.txt'
        sdists.write_text('\n'.join(split.sdists) + '\n', encoding='utf-8')
        run(common + ['--require-hashes', '--build-constraints', str(constraints), '-r', str(sdists)],
            env=env, capture=True)
    if split.workspace:
        install_workspace_members(uv=uv, host_python=host_python, source=source,
                                  members=split.workspace, constraints=constraints,
                                  common=common, env=env, work=work)
    drop_build_host_metadata(site)
    return {
        'requirements_sha256': hashlib.sha256(exported.read_bytes()).hexdigest(),
        'built_from_sdist': split.sdist_names + [PurePosixPath(member).name
                                                 for member in split.workspace],
        'distributions': installed_distributions(site),
        'omitted': list(OMITTED_DISTRIBUTIONS),
    }


def drop_build_host_metadata(site: Path) -> None:
    _call_rust('android.drop_build_host_metadata', {'site': os.fspath(site)}, error_cls=PayloadError)


def install_workspace_members(*, uv: Path, host_python: Path, source: Path, members: list[str],
                              constraints: Path, common: list[str], env: dict, work: Path) -> None:
    wheelhouse = work / 'wheelhouse'
    wheelhouse.mkdir()
    for member in members:
        copy = work / 'workspace' / PurePosixPath(member).name
        shutil.copytree(source / member, copy)
        run([str(uv), 'build', '--no-config', '--wheel', '--out-dir', str(wheelhouse),
             '--build-constraints', str(constraints), '--python', str(host_python), str(copy)],
            env=env, capture=True)
    requirements = _call_rust('android.wheelhouse_requirements', {'wheelhouse': os.fspath(wheelhouse)})
    run(common + ['--no-index', '--find-links', str(wheelhouse), *requirements], env=env,
        capture=True)


def installed_distributions(site: Path) -> list[dict]:
    return _call_rust('android.installed_distributions', {'site': os.fspath(site)}, error_cls=PayloadError)


def require_pure(distributions: list[dict], names: list[str]) -> None:
    _call_rust('android.require_pure', {'distributions': distributions, 'names': names},
               error_cls=PayloadError)


def install_frontend(dist: Path, tofu: Path, host_python: Path, env: dict, work: Path) -> dict:
    target = tofu / 'static' / 'vite'
    if target.exists():
        raise PayloadError('the source tree already contains static/vite')
    shutil.copytree(dist, target, symlinks=False)
    validator_env = dict(env, TOFU_DATA_DIR=str(work / 'validator-data'))
    code = ('import json, sys\n'
            'sys.path.insert(0, ".")\n'
            'from lib import vite_assets\n'
            'manifest = vite_assets.validate_source_vite_artifact()\n'
            'main = manifest[vite_assets.VITE_ENTRY]\n'
            'print(json.dumps({"authoring_sha256": main[vite_assets.VITE_AUTHORING_DIGEST_FIELD],'
            ' "i18n_sha256": main[vite_assets.I18N_CATALOG_DIGEST_FIELD]}))\n')
    result = run([str(host_python), '-B', '-c', code], env=validator_env, cwd=tofu, capture=True)
    return json.loads(result.stdout.decode('utf-8').strip().splitlines()[-1])


def compile_bytecode(host_python: Path, stage: Path, roots: list[str], env: dict) -> list[str]:
    result = run([str(host_python), str(COMPILE_SCRIPT), str(stage), GUEST_ROOT, *roots],
                 env=env, capture=True)
    return json.loads(result.stdout.decode('utf-8'))


def remove_bytecode(root: Path) -> None:
    _call_rust('android.remove_bytecode', {'root': os.fspath(root)})


def assemble_payload(*, pins: dict, profile: Profile, repo: Path, commit: str,
                     frontend_dist: Path, tofudb: Path | None, cache: Path,
                     work: Path) -> tuple[Path, dict]:
    stage = work / 'payload'
    if stage.exists():
        shutil.rmtree(stage)
    home = work / 'home'
    home.mkdir(parents=True, exist_ok=True)
    env = tool_environment(home, cache)
    host_python, host_uv = host_tools(pins, cache, work)

    pbs = pins['python_build_standalone']
    python_asset = pbs['assets'][profile.triple]
    extract_tarball(fetch_pinned(python_asset['url'], python_asset['sha256'], None, cache), stage)
    remove_bytecode(stage / 'python')
    site = stage / 'python' / 'lib' / f'python{PYTHON_MINOR}' / 'site-packages'

    tofu = stage / 'tofu'
    export_source(repo, commit, tofu, work)
    _call_rust(
        'android.validate_payload_lock',
        {
            'tofu_dir': os.fspath(tofu),
            'python_minor': PYTHON_MINOR,
            'pbs_version': pbs['version'],
            'uv_version': pins['uv']['version'],
        },
        error_cls=PayloadError,
    )
    wheels = install_site_packages(uv=host_uv, host_python=host_python, source=tofu, site=site,
                                   profile=profile, env=env, work=work)
    require_pure(wheels['distributions'], wheels['built_from_sdist'])
    frontend = install_frontend(frontend_dist, tofu, host_python, env, work)

    uv_asset = pins['uv']['assets'][profile.triple]
    uv_root = work / 'target-uv'
    if uv_root.exists():
        shutil.rmtree(uv_root)
    extract_tarball(fetch_pinned(uv_asset['url'], uv_asset['sha256'], None, cache), uv_root)
    staged = _call_rust('android.stage_payload_binaries', {
        'stage': os.fspath(stage), 'launcher': os.fspath(LAUNCHER),
        'uv_root': os.fspath(uv_root), 'triple': profile.triple,
        'library_name': TOFUDB_LIBRARY,
        'tofudb': os.fspath(tofudb) if tofudb is not None else None,
    })
    failures = compile_bytecode(host_python, stage, ['python/lib', 'tofu'], env)
    report = {
        'tofu': {'version': staged['version'], 'commit': commit},
        'python': {'version': pbs['version'], 'release': pbs['release'], 'triple': profile.triple},
        'uv': pins['uv']['version'],
        'python_platform': profile.python_platform,
        'wheels': wheels,
        'frontend': frontend,
        'tofudb': staged['tofudb'],
        'excluded_source_trees': list(EXCLUDED_SOURCE_TREES),
        'bytecode_failures': failures,
    }
    return stage, report
