"""lib/self_update/_git.py — git executable resolution, runners, and repo/upstream probes."""

from __future__ import annotations

from dataclasses import dataclass
import os
import shutil
import subprocess
import threading
from typing import Optional

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.log import get_logger
from lib.self_update._config import (
    _FALLBACK_BRANCH, _FALLBACK_REMOTE, _ROOT, update_source_overrides,
)

logger = get_logger(__name__)
_git_exe_cache: Optional[str] = None


def _git_exe() -> str:
    global _git_exe_cache
    if _git_exe_cache:
        return _git_exe_cache
    win_bases = [
        os.environ.get('ProgramFiles', r'C:\Program Files'),
        os.environ.get('ProgramFiles(x86)', r'C:\Program Files (x86)'),
        os.environ.get('LocalAppData', ''),
    ] if os.name == 'nt' else []
    candidates = _rust_call('su_git_candidate_paths', {
        'initial': shutil.which('git'),
        'path_matches': [p for d in os.get_exec_path() if (p := shutil.which('git', path=d))],
        'is_windows': os.name == 'nt',
        'windows_bases': win_bases,
    })['candidates']
    for candidate in candidates:
        try:
            probe = subprocess.run([candidate, '--version'], capture_output=True, text=True, timeout=3)
            if _rust_call('su_git_validate_version', {'returncode': probe.returncode, 'stdout': probe.stdout})['valid']:
                _git_exe_cache = candidate
                return candidate
            logger.warning('[Update] Git candidate unusable: %s (exit %s)', candidate, probe.returncode)
        except (OSError, subprocess.SubprocessError) as exc:
            logger.warning('[Update] Git candidate unusable: %s (%s)', candidate, exc)
    _git_exe_cache = 'git'
    return 'git'


def _run_git(args: list[str], timeout: int = 30) -> subprocess.CompletedProcess:
    from lib.project_mod.git_inspection_execution import (
        GitInspectionPreparationError, prepare_git_index_read,
    )
    executable = _git_exe()
    try:
        with prepare_git_index_read(executable, list(args), _ROOT, environment=dict(os.environ)) as (arguments, environment):
            return subprocess.run(
                [executable, *arguments], cwd=_ROOT, capture_output=True, text=True, timeout=timeout, env=environment,
            )
    except GitInspectionPreparationError as error:
        if isinstance(error.__cause__, FileNotFoundError):
            raise error.__cause__ from None
        raise subprocess.SubprocessError(str(error)) from error


def _run_git_streaming(args: list[str], timeout: int = 30, on_progress=None) -> subprocess.CompletedProcess:
    argv = _rust_call('su_git_streaming_argv', {'exe': _git_exe(), 'args': list(args)})['argv']
    proc = subprocess.Popen(argv, cwd=_ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    stderr_lines: list[str] = []

    def _pump_stderr():
        buf, stream = '', proc.stderr
        if stream is None:
            return
        while ch := stream.read(1):
            if ch not in ('\r', '\n'):
                buf += ch
                continue
            line, buf = buf.strip(), ''
            if not line:
                continue
            stderr_lines.append(line)
            parsed = _rust_call('su_parse_git_progress', {'line': line}) if on_progress else None
            if parsed is not None:
                try:
                    on_progress(parsed['phase'], parsed['pct'], line)
                except Exception as e:
                    logger.debug('[Update] git progress cb failed: %s', e)
        if buf.strip():
            stderr_lines.append(buf.strip())

    t = threading.Thread(target=_pump_stderr, daemon=True)
    t.start()
    try:
        stdout, _ = proc.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.communicate()
        raise
    t.join(timeout=2)
    return subprocess.CompletedProcess(argv, proc.returncode, stdout=stdout or '', stderr='\n'.join(stderr_lines))


@dataclass(frozen=True)
class RepositoryObservation:
    discovered: bool
    head: Optional[str]


def observe_repository() -> RepositoryObservation:
    try:
        cp = _run_git(['rev-parse', '--git-dir', 'HEAD'])
    except (FileNotFoundError, subprocess.SubprocessError) as e:
        logger.warning('[Update] git not available: %s', e)
        return RepositoryObservation(discovered=False, head=None)
    obs = _rust_call('su_parse_repo_observation', {'returncode': cp.returncode, 'stdout': cp.stdout})
    return RepositoryObservation(discovered=obs['discovered'], head=obs['head'])


def git_available(observation: Optional[RepositoryObservation] = None) -> bool:
    if not os.path.isdir(os.path.join(_ROOT, '.git')):
        return False
    if observation is not None:
        return observation.discovered
    try:
        return _run_git(['rev-parse', '--git-dir']).returncode == 0
    except (FileNotFoundError, subprocess.SubprocessError) as e:
        logger.warning('[Update] git not available: %s', e)
        return False


def _head_sha() -> Optional[str]:
    try:
        cp = _run_git(['rev-parse', 'HEAD'])
        return cp.stdout.strip() if cp.returncode == 0 else None
    except (FileNotFoundError, subprocess.SubprocessError) as e:
        logger.warning('[Update] rev-parse HEAD failed: %s', e)
        return None


@dataclass(frozen=True)
class UpdateUpstream:
    remote: str
    branch: str


def _current_branch_upstream() -> Optional[UpdateUpstream]:
    try:
        head = _run_git(['symbolic-ref', '--quiet', 'HEAD'])
        branch = _rust_call('su_parse_symbolic_ref', {'returncode': head.returncode, 'stdout': head.stdout})['branch']
        if not branch:
            return None
        remote = _run_git(['config', '--get', f'branch.{branch}.remote'])
        merge = _run_git(['config', '--get', f'branch.{branch}.merge'])
    except (FileNotFoundError, subprocess.SubprocessError) as e:
        logger.warning('[Update] upstream lookup failed: %s', e)
        return None
    parsed = _rust_call('su_parse_branch_upstream', {
        'remote_rc': remote.returncode, 'remote_stdout': remote.stdout,
        'merge_rc': merge.returncode, 'merge_stdout': merge.stdout,
    })
    return UpdateUpstream(remote=parsed['remote'], branch=parsed['branch']) if parsed else None


def resolve_update_upstream() -> UpdateUpstream:
    ov = update_source_overrides()
    tr = None if (ov.remote and ov.branch) else _current_branch_upstream()
    res = _rust_call('su_resolve_update_upstream', {
        'override_remote': ov.remote, 'override_branch': ov.branch,
        'tracked_remote': tr.remote if tr else None, 'tracked_branch': tr.branch if tr else None,
        'fallback_remote': _FALLBACK_REMOTE, 'fallback_branch': _FALLBACK_BRANCH,
    })
    return UpdateUpstream(remote=res['remote'], branch=res['branch'])


def _remote_url(remote: str) -> Optional[str]:
    try:
        cp = _run_git(['ls-remote', '--get-url', remote])
    except (FileNotFoundError, subprocess.SubprocessError) as e:
        logger.warning('[Update] remote URL lookup failed: %s', e)
        return None
    return (cp.stdout.strip() or None) if cp.returncode == 0 else None
