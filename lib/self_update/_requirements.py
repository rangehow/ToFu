"""lib/self_update/_requirements.py — dependency (requirements.txt) handling."""

from __future__ import annotations

import os
import subprocess
import threading
import time
from typing import Optional

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.log import get_logger, log_context
from lib.self_update._config import _PIP_TIMEOUT, _REQUIREMENTS, _ROOT
from lib.self_update._git import _run_git

logger = get_logger(__name__)
_DEPS_LOG_MAX = 20000


def _requirements_changed(before_sha: Optional[str], after_sha: Optional[str]) -> bool:
    plan = _rust_call('su_requirements_plan_check', {'before_sha': before_sha, 'after_sha': after_sha})
    if plan['action'] == 'unchanged':
        return False
    if plan['action'] == 'defensive':
        logger.warning('[Update] missing commit SHA — will install dependencies defensively')
        return True
    try:
        cp = _run_git(['diff', '--name-only', before_sha, after_sha])
    except (FileNotFoundError, subprocess.SubprocessError) as e:
        logger.warning('[Update] requirements diff failed (%s) — will install defensively', e)
        return True
    ev = _rust_call('su_requirements_eval_diff', {
        'returncode': cp.returncode, 'stdout': cp.stdout, 'requirements_name': _REQUIREMENTS,
    })
    if ev['warn_rc'] is not None:
        logger.warning('[Update] requirements diff returned %d — will install defensively', ev['warn_rc'])
    return bool(ev['changed'])


def _install_requirements(on_line=None) -> dict:
    req_path = os.path.join(_ROOT, _REQUIREMENTS)
    if not os.path.isfile(req_path):
        logger.info('[Update] No %s — skipping dependency install', _REQUIREMENTS)
        return {'ok': True, 'detail': 'no requirements.txt'}
    from serverctl_pkg.runtime_replica import authoritative_interpreter
    cmd = [authoritative_interpreter(), '-m', 'pip', 'install', '--progress-bar', 'off', '-r', req_path]
    logger.info('[Update] Installing dependencies: %s', ' '.join(cmd))
    with log_context('self_update.pip_install', logger=logger):
        try:
            if on_line is None:
                cp = subprocess.run(cmd, cwd=_ROOT, capture_output=True, text=True, timeout=_PIP_TIMEOUT)
                out, rc, err = cp.stdout or '', cp.returncode, cp.stderr or ''
            else:
                out_lines: list[str] = []
                proc = subprocess.Popen(cmd, cwd=_ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, bufsize=1)

                def _pump():
                    for raw in (proc.stdout or ()):
                        line = raw.rstrip('\n')
                        if not line.strip():
                            continue
                        out_lines.append(line)
                        try:
                            on_line(line)
                        except Exception as e:
                            logger.debug('[Update] pip line cb failed: %s', e)

                pump = threading.Thread(target=_pump, daemon=True)
                pump.start()
                deadline = time.monotonic() + _PIP_TIMEOUT
                while proc.poll() is None:
                    if time.monotonic() > deadline:
                        proc.kill()
                        proc.wait()
                        logger.error('[Update] pip install timed out after %ds', _PIP_TIMEOUT)
                        return {'ok': False, 'detail': f'pip install timed out after {_PIP_TIMEOUT}s'}
                    time.sleep(0.2)
                pump.join(timeout=3)
                out, rc, err = '\n'.join(out_lines), proc.returncode, ''
        except (FileNotFoundError, OSError, subprocess.TimeoutExpired, subprocess.SubprocessError) as e:
            logger.error('[Update] pip install errored: %s', e, exc_info=True)
            return {'ok': False, 'detail': str(e)[:500]}

    ev = _rust_call('su_requirements_eval_install', {'returncode': rc, 'stdout': out, 'stderr': err, 'max_log': _DEPS_LOG_MAX})
    if not ev['ok']:
        logger.error('[Update] pip install failed (exit %d): %s', rc, ev['error_tail'])
    else:
        logger.info('[Update] Dependencies installed successfully')
    return {'ok': ev['ok'], 'detail': ev['detail']}
