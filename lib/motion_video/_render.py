"""lib/motion_video/_render.py — HyperFrames CLI subprocess wrapper (Rust-backed verdict/classification)."""

from __future__ import annotations

from contextlib import ExitStack
import os
import signal
import subprocess
import tempfile
import time

from lib.log import get_logger
from lib.runtime.work_process_priority import work_process_argv
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['lint_project', 'validate_project', 'inspect_project',
           'check_project', 'render_project', 'is_infra_category',
           'INFRA_CATEGORIES', 'COMPOSITION_CATEGORIES', 'ALL_CATEGORIES']

INFRA_CATEGORIES = frozenset({
    'env_missing',
    'aborted',
    'timeout',
    'chrome',
    'infra',
    'io',
})

COMPOSITION_CATEGORIES = frozenset({'lint', 'unknown', 'continuity_failure'})

ALL_CATEGORIES = INFRA_CATEGORIES | COMPOSITION_CATEGORIES

_TAIL = 1500


def is_infra_category(category: str | None) -> bool:
    """True when ``category`` is an infrastructure outcome, not a verdict."""
    return bool(_rust_call('motion_render_is_infra_category', {
        'category': str(category or ''),
    }))


def _run_cli(args: list[str], *, cwd: str, timeout: int,
             abort_event=None, env: dict | None = None) -> dict:
    """Run ``hyperframes <args>`` with timeout + abort polling."""
    from lib.motion_video._env import build_render_env
    env = env or build_render_env()
    start = time.time()
    try:
        proc = subprocess.Popen(
            work_process_argv(args, cwd=cwd, env=env), cwd=cwd, env=env,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, start_new_session=True)
    except FileNotFoundError as _e:
        logger.debug('run cli: missing (%s)', _e)
        return {'rc': None, 'out': '', 'err': f'executable not found: {args[0]}',
                'elapsed': 0.0, 'category': 'env_missing'}
    except Exception as e:
        logger.error('[MotionVideo] spawn failed for %s: %s', args[0], e, exc_info=True)
        return {'rc': None, 'out': '', 'err': str(e), 'elapsed': 0.0, 'category': 'io'}

    out_chunks: list[str] = []
    err_chunks: list[str] = []
    category = ''
    deadline = start + timeout if timeout and timeout > 0 else None
    while True:
        try:
            out, err = proc.communicate(timeout=1.0)
            out_chunks.append(out or '')
            err_chunks.append(err or '')
            break
        except subprocess.TimeoutExpired:
            if abort_event is not None and abort_event.is_set():
                category = 'aborted'
                break
            if deadline is not None and time.time() > deadline:
                category = 'timeout'
                break
    if category:
        logger.warning('[MotionVideo] %s %s — killing process group %s',
                       args[0], category, proc.pid)
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except Exception as e:
            logger.debug('[MotionVideo] killpg failed: %s', e)
        try:
            out, err = proc.communicate(timeout=10)
            out_chunks.append(out or '')
            err_chunks.append(err or '')
        except Exception as e:
            logger.debug('[MotionVideo] communicate-after-kill failed: %s', e)
    return {'rc': proc.poll(), 'out': ''.join(out_chunks),
            'err': ''.join(err_chunks), 'elapsed': time.time() - start,
            'category': category}


def _classify_failure(res: dict) -> str:
    """Map a non-zero CLI result onto a failure category."""
    return str(_rust_call('motion_render_classify_failure', {
        'category': str(res.get('category') or ''),
        'err': str(res.get('err') or ''),
        'out': str(res.get('out') or ''),
    }))


def _cli_or_env_error() -> str:
    """Resolve the hyperframes binary or return '' (caller builds env_missing)."""
    from lib.motion_video._env import hyperframes_bin
    return hyperframes_bin()


def _env_missing_result(tool: str) -> dict:
    return {'ok': False, 'category': 'env_missing',
            'detail': 'hyperframes CLI not found — run motion_video_env_check '
                      f'with install=true first (before {tool})'}


def _collect_findings(data) -> tuple[list, bool]:
    """Pull findings out of a CLI JSON report, flat or nested."""
    res = _rust_call('motion_render_collect_findings', {'data': data})
    return list(res['findings']), bool(res['ok'])


_DEFAULT_COLLECT_FINDINGS = _collect_findings


def _gate(subcmd: str, project_dir: str, *, timeout: int,
          abort_event=None) -> dict:
    cli = _cli_or_env_error()
    if not cli:
        return _env_missing_result(subcmd)
    res = _run_cli([cli, subcmd, project_dir, '--json'], cwd=project_dir,
                   timeout=timeout, abort_event=abort_event)
    override_saw = None
    if _collect_findings is not _DEFAULT_COLLECT_FINDINGS and not res.get('category'):
        import json as _json
        try:
            _findings, saw = _collect_findings(_json.loads(res.get('out') or ''))
            override_saw = bool(saw)
        except Exception:
            pass
    return dict(_rust_call('motion_render_evaluate_gate_output', {
        'subcmd': str(subcmd or ''),
        'rc': res.get('rc'),
        'out': str(res.get('out') or ''),
        'err': str(res.get('err') or ''),
        'elapsed': float(res.get('elapsed') or 0.0),
        'pre_category': str(res.get('category') or ''),
        'override_saw_report': override_saw,
    }))


def lint_project(project_dir: str, *, timeout: int = 180, abort_event=None) -> dict:
    """``hyperframes lint`` — static composition checks."""
    return _gate('lint', project_dir, timeout=timeout, abort_event=abort_event)


def validate_project(project_dir: str, *, timeout: int = 300, abort_event=None) -> dict:
    """``hyperframes validate`` — headless-Chrome runtime errors + contrast."""
    return _gate('validate', project_dir, timeout=timeout, abort_event=abort_event)


def inspect_project(project_dir: str, *, timeout: int = 300, abort_event=None) -> dict:
    """``hyperframes inspect`` — layout overflow across timeline samples."""
    return _gate('inspect', project_dir, timeout=timeout, abort_event=abort_event)


def _with_continuity(result: dict, project_dir: str, abort_event, deadline: float | None) -> dict:
    """Opted-in films add evidence; legacy scenes keep their exact result shape."""
    if not result.get('ok'):
        return result
    from lib.motion_video._continuity import check_continuity_project
    start = time.monotonic()
    continuity = check_continuity_project(
        project_dir, abort_event=abort_event,
        timeout=300 if deadline is None else max(0.0, deadline - time.monotonic()))
    if continuity['status'] == 'not_requested':
        return result
    result['gates']['continuity'] = continuity
    result['elapsed'] = round(result.get('elapsed', 0) + time.monotonic() - start, 2)
    if not continuity['ok']:
        result['ok'] = False
        result['category'] = continuity.get('category', 'continuity_failure')
        result['errors'].extend(continuity['errors'])
    return result


def check_project(project_dir: str, *, timeout: int = 300, abort_event=None) -> dict:
    """Run all three static gates and merge the results."""
    deadline = time.monotonic() + timeout if timeout > 0 else None
    merged = {'ok': True, 'category': '', 'errors': [], 'warnings': [],
              'fix_hints': [], 'gates': {}, 'elapsed': 0.0}

    combined = _gate('check', project_dir, timeout=timeout,
                     abort_event=abort_event)
    if combined.get('category') != 'env_missing' \
            and 'unknown command' not in (combined.get('detail') or '').lower():
        combined['ok'] = bool(combined.get('ok'))
        merged.update({
            'ok': combined['ok'],
            'category': '' if combined['ok'] else (combined.get('category') or 'unknown'),
            'errors': list(combined.get('errors', [])),
            'warnings': list(combined.get('warnings', [])),
            'fix_hints': [h for h in combined.get('fix_hints', []) if h],
            'detail': combined.get('detail') or '',
            'elapsed': round(combined.get('elapsed', 0.0), 2),
        })
        return _with_continuity(merged, project_dir, abort_event, deadline)

    for name, fn in (('lint', lint_project),
                     ('validate', validate_project),
                     ('inspect', inspect_project)):
        r = fn(project_dir, timeout=timeout, abort_event=abort_event)
        merged['gates'][name] = r
        merged['elapsed'] += r.get('elapsed', 0.0)
        merged['errors'].extend(f'[{name}] {e}' for e in r.get('errors', []))
        merged['warnings'].extend(f'[{name}] {w}' for w in r.get('warnings', []))
        merged['fix_hints'].extend(h for h in r.get('fix_hints', []) if h)
        if not r.get('ok'):
            merged['ok'] = False
            if not merged['category']:
                merged['category'] = r.get('category', 'unknown')
            if r.get('category') in ('env_missing', 'aborted', 'timeout'):
                break
    merged['elapsed'] = round(merged['elapsed'], 2)
    return _with_continuity(merged, project_dir, abort_event, deadline)


def render_project(project_dir: str, output: str, *, quality: str = 'standard',
                   fps: int | None = None, timeout: int = 1800,
                   abort_event=None) -> dict:
    """``hyperframes render`` one composition project -> MP4."""
    deadline = time.monotonic() + timeout if timeout > 0 else None
    cli = _cli_or_env_error()
    if not cli:
        return _env_missing_result('render')
    if quality not in ('draft', 'standard', 'high'):
        return {'ok': False, 'category': 'io',
                'detail': f'invalid quality {quality!r} (draft|standard|high)'}
    from lib.motion_video._continuity import check_continuity_project, recheck_continuity_source
    continuity = check_continuity_project(
        project_dir, abort_event=abort_event,
        timeout=300 if deadline is None else max(0.0, deadline - time.monotonic()))
    if not continuity['ok']:
        return {'ok': False, 'category': continuity.get('category', 'continuity_failure'),
                'detail': '; '.join(continuity['errors']), 'output': '',
                'continuity': continuity}
    opted_in = continuity['status'] != 'not_requested'
    if opted_in:
        project_dir = os.path.abspath(project_dir)
    try:
        with ExitStack() as cleanup:
            render_output = output
            if opted_in:
                destination = os.path.abspath(os.path.join(project_dir, output))
                parent = os.path.dirname(destination)
                os.makedirs(parent, exist_ok=True)
                staging = cleanup.enter_context(tempfile.TemporaryDirectory(
                    prefix='.tofu-continuity-render-', dir=parent))
                render_output = os.path.join(staging, 'render.mp4')
            args = [cli, 'render', project_dir, '--quality', quality, '-o', render_output]
            if fps:
                args += ['--fps', str(fps)]
            logger.info('[MotionVideo] render start: %s (quality=%s fps=%s)',
                        project_dir, quality, fps or 'default')
            if opted_in:
                continuity = recheck_continuity_source(project_dir, continuity)
                if not continuity['ok']:
                    return {'ok': False, 'category': continuity['category'], 'output': '',
                            'detail': '; '.join(continuity['errors']), 'continuity': continuity}
                if abort_event is not None and abort_event.is_set():
                    return {'ok': False, 'category': 'aborted', 'detail': 'render aborted',
                            'output': '', 'continuity': continuity}
            remaining = 0 if deadline is None else deadline - time.monotonic()
            if deadline is not None and remaining <= 0:
                return {'ok': False, 'category': 'timeout', 'detail': 'render deadline exhausted', 'output': ''}
            res = _run_cli(args, cwd=project_dir, timeout=remaining, abort_event=abort_event)
            ok = res['rc'] == 0 and not res['category'] \
                and os.path.isfile(render_output) and os.path.getsize(render_output) > 0
            rendered_s = _rust_call('motion_render_parse_elapsed', {'stdout': res.get('out') or ''})
            result = {
                'ok': ok,
                'category': '' if ok else _classify_failure(res),
                'output': output if ok else '',
                'elapsed': round(res['elapsed'], 2),
                'render_time_s': rendered_s,
                'detail': '' if ok else (res['err'] or res['out'])[-_TAIL:],
            }
            if opted_in:
                continuity = recheck_continuity_source(project_dir, continuity)
                result['continuity'] = continuity
                if not continuity['ok']:
                    result.update(ok=False, output='')
                    if result['category'] not in ('aborted', 'timeout'):
                        result.update(category=continuity['category'], detail='; '.join(continuity['errors']))
                if abort_event is not None and abort_event.is_set():
                    result.update(ok=False, category='aborted', detail='render aborted', output='')
                elif deadline is not None and time.monotonic() >= deadline:
                    result.update(ok=False, category='timeout', detail='render deadline exhausted', output='')
                if result['ok']:
                    os.replace(render_output, destination)
            if result['ok']:
                logger.info('[MotionVideo] render done: %s (%.1fs wall)', output, res['elapsed'])
            else:
                logger.warning('[MotionVideo] render failed (%s): %.500s',
                               result['category'], result['detail'])
            return result
    except OSError as exc:
        if not opted_in:
            raise
        return {'ok': False, 'category': 'io', 'detail': f'render output unavailable: {exc}',
                'output': '', 'continuity': continuity}
