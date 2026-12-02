"""Opt-in continuous-film contracts and sampled handoff evidence (Rust-backed validation/analysis)."""

from __future__ import annotations

import hashlib
import json
import math
import os
import stat
import sys
import time
from contextlib import contextmanager
from pathlib import Path

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

CONTINUITY_VERSION = 'motion-continuity-v1'
MAX_BEATS = 24
MAX_PLAN_BYTES = 64 * 1024

__all__ = ['CONTINUITY_VERSION', 'validate_continuity_plan',
           'check_continuity_project', 'recheck_continuity_source']


def _number(value) -> bool:
    if not isinstance(value, (int, float)) or isinstance(value, bool):
        return False
    try:
        return math.isfinite(value)
    except OverflowError:
        return False


def _sanitize_for_json(val):
    if val is None or isinstance(val, (bool, str)):
        return val
    if isinstance(val, int):
        return val if -10**300 < val < 10**300 else '__non_finite__'
    if isinstance(val, float):
        return val if math.isfinite(val) else '__non_finite__'
    if isinstance(val, list):
        return [_sanitize_for_json(v) for v in val]
    if isinstance(val, dict):
        return {str(k): _sanitize_for_json(v) for k, v in val.items()}
    return None


def validate_continuity_plan(plan: object) -> list[str]:
    """Reject incomplete plans; absence of boundaries can never score a pass."""
    payload_plan = _sanitize_for_json(plan)
    return list(_rust_call('motion_continuity_validate_plan', {'plan': payload_plan}))


def _boundary_errors(samples: list[dict], kind: str) -> list[str]:
    return list(_rust_call('motion_continuity_boundary_errors', {
        'samples': list(samples or []),
        'kind': str(kind or ''),
    }))


def _require_supported_os():
    """Fail closed: there is no safe follow-links or unlocked fallback."""
    import fcntl

    if not (os.O_NONBLOCK and os.O_NOFOLLOW and os.O_DIRECTORY
            and callable(fcntl.flock) and fcntl.LOCK_EX and fcntl.LOCK_NB):
        raise NotImplementedError('continuity requires nonblocking, nofollow and flock primitives')
    if not {os.open, os.unlink, os.rename}.issubset(os.supports_dir_fd):
        raise NotImplementedError('continuity requires dir_fd support for open, unlink and rename')
    return fcntl


def _remove_pending(fd: int):
    """Reclaim only this recipe's bounded reconstructible scratch names."""
    for index in range(1, MAX_BEATS):
        try:
            os.unlink(f'.boundary-{index:03d}.png.pending', dir_fd=fd)
        except FileNotFoundError:
            pass


@contextmanager
def _evidence_directory(project_dir: str):
    """Pin one private directory; concurrent checks cannot mix preview receipts."""
    fcntl = _require_supported_os()

    path = Path(project_dir) / '.tofu-continuity'
    path.mkdir(mode=0o700, exist_ok=True)
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        _remove_pending(fd)
        try:
            yield path, fd
        finally:
            _remove_pending(fd)
    finally:
        os.close(fd)


def _publish_preview(directory: Path, fd: int, name: str, raw: bytes) -> str:
    def check_directory():
        actual, pinned = directory.stat(follow_symlinks=False), os.fstat(fd)
        if (actual.st_dev, actual.st_ino) != (pinned.st_dev, pinned.st_ino):
            raise RuntimeError('continuity evidence directory changed during capture')
    check_directory()
    temporary = '.' + name + '.pending'
    try:
        os.unlink(temporary, dir_fd=fd)
    except FileNotFoundError:
        pass
    out = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                  0o600, dir_fd=fd)
    try:
        with os.fdopen(out, 'wb') as handle:
            handle.write(raw)
        check_directory()
        os.replace(temporary, name, src_dir_fd=fd, dst_dir_fd=fd)
        check_directory()
    finally:
        try:
            os.unlink(temporary, dir_fd=fd)
        except FileNotFoundError:
            pass
    return str(directory / name)


def _check_plan(project_dir: str, plan: dict, abort_event, deadline: float) -> dict:
    with _evidence_directory(project_dir) as (directory, fd):
        return _capture_plan(project_dir, plan, abort_event, deadline, directory, fd)


def _capture_plan(project_dir: str, plan: dict, abort_event, deadline: float,
                  evidence_dir: Path, evidence_fd: int) -> dict:
    from lib.design_sys.temporal_qa import screenshot_timeline_contact_sheet

    probe_js = str(_rust_call('motion_continuity_probe_js', {}))
    boundaries = []
    duration = float(plan['duration_s'])
    beats = plan['beats']
    for index, beat in enumerate(beats[1:], 1):
        if abort_event is not None and abort_event.is_set():
            raise InterruptedError('continuity check aborted')

        if time.monotonic() >= deadline:
            raise TimeoutError('continuity check deadline exhausted')
        handoff = beat['handoff']
        kind = handoff['kind']
        boundary = {'beat_id': beat['id'], 'at_s': beat['start_s'],
                    'kind': kind, 'reason': handoff['reason']}
        if kind == 'cut':
            boundaries.append(dict(boundary, status='declared_cut', errors=[]))
            continue
        at = float(beat['start_s'])
        seconds = list(_rust_call('motion_continuity_sample_times', {
            'prev_start': float(beats[index - 1]['start_s']),
            'at': at,
            'beat_end': float(beat['end_s']),
        }))
        samples = []
        state = None

        def observe(page, sample_time, raw):
            nonlocal state
            if state is None:
                state = page.evaluate_handle('({identities: new WeakMap(), next: 1})')
            sample = page.evaluate(probe_js, {'id': handoff['carrier_id'], 'state': state})
            sample['time_s'] = sample_time
            sample['pixel_digest'] = hashlib.sha256(raw).hexdigest()
            samples.append(sample)

        image = screenshot_timeline_contact_sheet(
            project_dir, None, progresses=[t / duration for t in seconds],
            duration_s=duration, settle_ms=0,
            abort_check=abort_event.is_set if abort_event is not None else None,
            sample_observer=observe, deadline=deadline)
        output = _publish_preview(evidence_dir, evidence_fd, f'boundary-{index:03d}.png', image)
        errors = _boundary_errors(samples, kind)
        boundaries.append(dict(boundary, carrier_id=handoff['carrier_id'],
                               status='failed' if errors else 'sampled_pass',
                               errors=errors, contact_sheet=output,
                               contact_sheet_sha256=hashlib.sha256(image).hexdigest(),
                               sample_times_s=seconds))
    return dict(_rust_call('motion_continuity_assemble_report', {'boundaries': boundaries}))


def _unavailable(detail: str, category: str = 'infra') -> dict:
    return {'ok': False, 'status': 'aborted' if category == 'aborted' else 'unavailable',
            'category': category, 'errors': [detail[:500]]}


def _read_regular(path: Path, limit: int) -> bytes:
    fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise ValueError(f'{path.name} must be a regular file')
        with os.fdopen(fd, 'rb', closefd=False) as handle:
            raw = handle.read(limit + 1)
    finally:
        os.close(fd)
    if len(raw) > limit:
        raise ValueError(f'{path.name} exceeds continuity byte limit ({limit} bytes)')
    return raw


def _load_contract(project_dir: str) -> tuple[dict | None, dict | None]:
    path = Path(project_dir) / 'continuity.json'
    if not os.path.lexists(path):
        return None, {'ok': True, 'status': 'not_requested'}
    try:
        _require_supported_os()
        raw = _read_regular(path, MAX_PLAN_BYTES)
        plan = json.loads(raw)
        errors = validate_continuity_plan(plan)
    except (ValueError, UnicodeError, RecursionError) as exc:
        errors = [str(exc)[:500]]
    except (OSError, AttributeError, ImportError, NotImplementedError) as exc:
        return None, _unavailable(f'continuity contract unavailable: {exc}')
    if errors:
        return None, {'ok': False, 'status': 'invalid_contract',
                      'category': 'continuity_failure', 'errors': errors}
    return plan, None


def _source_digest(project_dir: str) -> str:
    digest = hashlib.sha256()
    for name, limit in (('index.html', 1024 * 1024), ('continuity.json', MAX_PLAN_BYTES)):
        raw = _read_regular(Path(project_dir) / name, limit)
        digest.update(name.encode() + b'\x00' + raw)
    return digest.hexdigest()


def recheck_continuity_source(project_dir: str, receipt: dict) -> dict:
    """Revalidate a sampled receipt without another worker or browser capture."""
    expected = receipt.get('source_sha256')
    if not isinstance(expected, str) or not expected:
        return _unavailable('continuity receipt is missing the checked source digest')
    try:
        if _source_digest(project_dir) != expected:
            return _unavailable('composition changed since continuity capture; check the current source again')
    except (OSError, ValueError, AttributeError, NotImplementedError) as exc:
        return _unavailable(f'continuity source unavailable: {exc}')
    return receipt


_WORKER_RECEIPT = 'TOFU_CONTINUITY_RESULT='


def _worker_check(project_dir: str, timeout: float, expected_digest: str) -> dict:
    """Called only in the render owner's killable process group, never a pool."""
    plan, early = _load_contract(project_dir)
    if early is not None:
        return early if not early['ok'] else _unavailable('continuity contract disappeared')
    try:
        if _source_digest(project_dir) != expected_digest:
            return _unavailable('composition changed before continuity capture')
        result = _check_plan(project_dir, plan, None, time.monotonic() + timeout)
        if _source_digest(project_dir) != expected_digest:
            return _unavailable('composition changed during continuity capture')
        result['source_sha256'] = expected_digest
        if not result['ok']:
            result['category'] = 'continuity_failure'
        return result
    except TimeoutError:
        return _unavailable('continuity check deadline exhausted', 'timeout')
    except Exception as exc:
        logger.debug('continuity evidence unavailable: %s', exc)
        return _unavailable(f'continuity evidence unavailable: {exc}')


def check_continuity_project(project_dir: str, *, abort_event=None,
                             timeout: float = 300) -> dict:
    """Check an opted-in film; ordinary scene projects remain unchanged."""
    start = time.monotonic()
    project_dir = os.path.abspath(project_dir)
    plan, early = _load_contract(project_dir)
    if early is not None:
        return early
    if abort_event is not None and abort_event.is_set():
        return _unavailable('continuity check aborted', 'aborted')
    if not _number(timeout) or timeout <= 0:
        return _unavailable('continuity check deadline exhausted', 'timeout')
    if (Path(project_dir) / '.tofu-continuity').is_symlink():
        return _unavailable('continuity evidence directory must not be a symlink')
    if all(beat['handoff']['kind'] == 'cut' for beat in plan['beats'][1:]):
        return {'ok': False, 'status': 'failed', 'category': 'continuity_failure',
                'checked_boundaries': 0, 'declared_cuts': len(plan['beats']) - 1,
                'boundaries': [dict(beat_id=b['id'], at_s=b['start_s'], kind='cut',
                                    reason=b['handoff']['reason'], status='declared_cut', errors=[])
                               for b in plan['beats'][1:]],
                'errors': ['no carried boundaries were declared; cuts alone do not demonstrate continuity']}
    try:
        digest = _source_digest(project_dir)
    except (OSError, ValueError, AttributeError, NotImplementedError) as exc:
        return _unavailable(f'continuity evidence unavailable: {exc}')
    remaining = timeout - (time.monotonic() - start)
    if remaining <= 0:
        return _unavailable('continuity check deadline exhausted', 'timeout')
    from lib.motion_video._render import _run_cli
    run = _run_cli([sys.executable, '-m', 'lib.motion_video._continuity', project_dir,
                    str(remaining), digest], cwd=str(Path(__file__).resolve().parents[2]),
                   timeout=remaining, abort_event=abort_event)
    cleanup_unavailable = ''
    try:
        with _evidence_directory(project_dir):
            pass
    except (AttributeError, ImportError, NotImplementedError) as exc:
        cleanup_unavailable = f'continuity evidence primitives unavailable: {exc}'
    except OSError:
        pass
    if run['category']:
        return _unavailable(f"continuity worker {run['category']}", run['category'])
    if cleanup_unavailable:
        return _unavailable(cleanup_unavailable)
    if run['rc'] != 0 or len(run['out']) > 256 * 1024:
        return _unavailable('continuity worker failed without bounded evidence')
    try:
        line = next(line for line in reversed(run['out'].splitlines())
                    if line.startswith(_WORKER_RECEIPT))
        result = json.loads(line[len(_WORKER_RECEIPT):])
        if not isinstance(result, dict) or not isinstance(result.get('ok'), bool):
            raise ValueError('invalid worker receipt')
        if result['ok'] and result.get('source_sha256') != digest:
            raise ValueError('worker receipt does not match the checked source')
        return result
    except (StopIteration, ValueError) as exc:
        return _unavailable(f'continuity worker receipt unavailable: {exc}')


if __name__ == '__main__':
    print(_WORKER_RECEIPT + json.dumps(_worker_check(sys.argv[1], float(sys.argv[2]), sys.argv[3])))
