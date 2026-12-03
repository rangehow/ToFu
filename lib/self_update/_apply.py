"""lib/self_update/_apply.py — git-pull and tarball-overlay update strategies."""

from __future__ import annotations

import itertools
import os
import shutil
import subprocess
import tarfile
import tempfile
import time

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.http_transport.client import http_stream
from lib.log import audit_log, get_logger, log_context
from lib.runtime.runtime_layout import (
    OVERLAY_SKIP_PREFIXES as _OVERLAY_SKIP_PREFIXES,
    is_overlay_skipped as _rl_is_overlay_skipped,
)
from lib.self_update._config import (
    _DOWNLOAD_TIMEOUT, _GIT_TIMEOUT, _ROOT, _TARBALL_URL, _UPDATE_BACKUP_DIR,
)
from lib.self_update._git import (
    _head_sha, _run_git, _run_git_streaming, git_available, resolve_update_upstream,
)
from lib.self_update._requirements import _install_requirements, _requirements_changed
from lib.self_update._status import working_tree_status
from lib.self_update._version import current_version, fetch_latest_release

logger = get_logger(__name__)
_MAX_TARBALL_DOWNLOAD_BYTES = 512 * 1024 * 1024
_MAX_TARBALL_MEMBERS = 50_000
_MAX_TARBALL_EXTRACT_BYTES = 2 * 1024 * 1024 * 1024


def _validated_tar_members(tf):
    members = list(itertools.islice(tf, _MAX_TARBALL_MEMBERS + 1))
    _rust_call('su_validate_tar_members', {
        'members': [{'name': m.name, 'is_file': m.isfile(), 'is_dir': m.isdir(), 'size': m.size} for m in members],
        'max_members': _MAX_TARBALL_MEMBERS, 'max_extract_bytes': _MAX_TARBALL_EXTRACT_BYTES,
    })
    return members


def _facade(name, default):
    import lib.self_update as _pkg
    return getattr(_pkg, name, default)


def _emit_progress(progress, stage: str, status: str, detail: str = '', meta=None) -> None:
    if not progress:
        return
    try:
        progress(stage, status, detail, meta)
    except TypeError:
        try:
            progress(stage, status, detail)
        except Exception as e:
            logger.debug('[Update] progress callback failed: %s', e)
    except Exception as e:
        logger.debug('[Update] progress callback failed: %s', e)


def _emit_events(progress, events) -> None:
    for event in events:
        _emit_progress(progress, *event)


def _run_deps_stage(result: dict, method: str, deps_changed: bool, install_fn, progress) -> dict:
    dep = None
    if deps_changed:
        _emit_progress(progress, 'deps', 'active')
        dep = install_fn(on_line=lambda ln: _emit_progress(progress, 'deps', 'active', ln[:120]))
    ev = _rust_call('su_eval_deps_result', {'result': result, 'method': method, 'deps_changed': deps_changed, 'dep': dep})
    _emit_progress(progress, *ev['event'])
    return ev['result']


def _apply_via_git(progress=None) -> dict:
    old = current_version()
    init = _rust_call('su_git_apply_init', {'old_version': old, 'tree_status': working_tree_status()}, sanitize=True)
    result = init['result']
    if not init['clean']:
        logger.warning('[Update] apply refused: dirty tree (%d blocking) — %s', init['blocking_count'], init['sample'])
        _emit_progress(progress, 'fetch', 'error', result['detail'])
        return result

    upstream, before_sha, git_ui = resolve_update_upstream(), _head_sha(), {'flipped': False}

    def _git_progress(phase: str, pct: int, _line: str):
        step = _rust_call('su_git_progress_step', {'phase': phase, 'pct': pct, 'flipped': git_ui['flipped']})
        git_ui['flipped'] = step['flipped']
        _emit_events(progress, step['events'])

    with log_context('self_update.git_pull', logger=logger):
        _emit_progress(progress, 'fetch', 'active')
        try:
            pull_cp = _run_git_streaming(['pull', '--ff-only', upstream.remote, upstream.branch], timeout=_GIT_TIMEOUT, on_progress=_git_progress)
            ev = _rust_call('su_git_eval_pull', {
                'result': result, 'returncode': pull_cp.returncode,
                'stdout': pull_cp.stdout or '', 'stderr': pull_cp.stderr or '', 'flipped': git_ui['flipped'],
            })
        except (FileNotFoundError, subprocess.TimeoutExpired, subprocess.SubprocessError) as e:
            ev = _rust_call('su_git_eval_pull', {'result': result, 'exc_text': str(e), 'flipped': git_ui['flipped']})
            logger.error('[Update] git pull errored: %s', e, exc_info=True)
            _emit_events(progress, ev['events'])
            return ev['result']
        result = ev['result']
        _emit_events(progress, ev['events'])
        if not ev['ok']:
            logger.error('[Update] git pull %s %s failed: %s', upstream.remote, upstream.branch, result['detail'])
            return result

    fsck_cp = None
    if result['changed']:
        try:
            fsck_cp = _run_git(['fsck', '--no-dangling'], timeout=30)
        except Exception as e:
            logger.warning('[Update] post-pull git fsck errored (skipping): %s', e)
    post = _rust_call('su_git_eval_post_pull', {
        'result': result, 'root': _ROOT, 'old_version': old,
        'fsck_rc': fsck_cp.returncode if fsck_cp is not None else None,
        'fsck_stdout': (fsck_cp.stdout or '') if fsck_cp is not None else '',
        'fsck_stderr': (fsck_cp.stderr or '') if fsck_cp is not None else '',
    })
    if post['version_warning']:
        logger.warning('[Update] Could not re-read VERSION post-pull: %s', post['version_warning'])
    result = post['result']
    if not post['ok']:
        logger.error('[Update] post-pull git fsck failed: %s', post['fsck_blob'])
        _emit_progress(progress, 'pull', 'error', result['detail'])
        return result

    deps_changed = bool(result['changed'] and _requirements_changed(before_sha, _head_sha()))
    result = _run_deps_stage(result, 'git', deps_changed, _install_requirements, progress)
    audit_log('self_update', old_version=old, new_version=result['new_version'], changed=result['changed'],
              remote=upstream.remote, branch=upstream.branch, method='git',
              deps_changed=result['deps_changed'], deps_installed=result['deps_installed'])
    logger.info('[Update] applied via git: %s → %s (changed=%s deps_changed=%s deps_installed=%s)',
                old, result['new_version'], result['changed'], result['deps_changed'], result['deps_installed'])
    return result


def _overlay_skip(rel: str) -> bool:
    return _rl_is_overlay_skipped(rel)


def _verify_landed_py_integrity(src_root, dest_root, backup_dir=None):
    res = _rust_call('su_verify_landed_py_integrity', {
        'src_root': os.fspath(src_root), 'dest_root': os.fspath(dest_root),
        'backup_dir': os.fspath(backup_dir) if backup_dir else None,
        'overlay_skip_prefixes': list(_OVERLAY_SKIP_PREFIXES),
    })
    for warn in res['warnings']:
        logger.warning('[Update] verify: %s', warn)
    return {'ok': res['ok'], 'bad': [tuple(item) for item in res['bad']]}


def _tarball_stage_fail(result: dict, stage: str, exc: BaseException, progress, **extra) -> dict:
    ev = _rust_call('su_tarball_overlay_error', {'result': result, 'stage': stage, 'exc_text': str(exc), **extra})
    _emit_progress(progress, *ev['event'])
    return ev['result']


def _apply_via_tarball(tag: str, progress=None) -> dict:
    old = current_version()
    init = _rust_call('su_tarball_init', {'old_version': old, 'tarball_url_template': _TARBALL_URL, 'tag': tag})
    result, url = init['result'], init['url']
    root, stream_fn = _facade('_ROOT', _ROOT), _facade('http_stream', http_stream)
    tmp_root = tempfile.mkdtemp(prefix='tofu-update-')
    tar_path = os.path.join(tmp_root, 'release.tar.gz')
    try:
        _emit_progress(progress, 'fetch', 'active')
        with log_context('self_update.tarball_download', logger=logger):
            try:
                with stream_fn('GET', url, timeout=_DOWNLOAD_TIMEOUT, headers={'Accept': 'application/vnd.github+json'}) as resp:
                    chk = _rust_call('su_tarball_check_response', {
                        'status_code': resp.status_code, 'content_length': resp.headers.get('Content-Length'),
                        'url': url, 'max_download_bytes': _MAX_TARBALL_DOWNLOAD_BYTES,
                    })
                    if not chk['ok']:
                        result['error'], result['detail'] = chk['error'], chk['detail']
                        logger.error('[Update] tarball download HTTP %s for %s', resp.status_code, url)
                        _emit_progress(progress, 'fetch', 'error', result['detail'])
                        return result
                    content_len, total, t0, last_emit = chk['content_len'], 0, time.monotonic(), 0.0
                    with open(tar_path, 'wb') as fh:
                        for chunk in resp.iter_content(64 * 1024):
                            if not chunk:
                                continue
                            total += len(chunk)
                            if total > _MAX_TARBALL_DOWNLOAD_BYTES:
                                raise ValueError('release archive exceeds the 512 MiB download limit')
                            fh.write(chunk)
                            now = time.monotonic()
                            if now - last_emit < 0.25:
                                continue
                            last_emit = now
                            frame = _rust_call('su_tarball_format_progress', {'loaded': total, 'content_len': content_len, 'elapsed': now - t0})
                            _emit_progress(progress, 'fetch', 'active', frame['detail'], frame['meta'])
            except Exception as e:
                logger.error('[Update] tarball download failed: %s', e, exc_info=True)
                return _tarball_stage_fail(result, 'download', e, progress)

        dl_chk = _rust_call('su_tarball_eval_download', {'total': total})
        if not dl_chk['ok']:
            result['error'], result['detail'] = dl_chk['error'], dl_chk['detail']
            logger.error('[Update] tarball too small (%d bytes) — aborting', total)
            _emit_progress(progress, 'fetch', 'error', result['detail'])
            return result
        logger.info('[Update] tarball downloaded: %d bytes', total)
        _emit_progress(progress, 'fetch', 'done')

        _emit_progress(progress, 'pull', 'active')
        extract_dir = os.path.join(tmp_root, 'extract')
        os.makedirs(extract_dir, exist_ok=True)
        try:
            with tarfile.open(tar_path, 'r:gz') as tf:
                tf.extractall(extract_dir, members=_validated_tar_members(tf))
        except Exception as e:
            logger.error('[Update] tarball extract failed: %s', e, exc_info=True)
            return _tarball_stage_fail(result, 'extract', e, progress)

        plan = _rust_call('su_prepare_tarball_overlay', {
            'extract_dir': extract_dir, 'dest_root': root, 'backup_dir_name': _UPDATE_BACKUP_DIR,
            'old_version': old, 'overlay_skip_prefixes': list(_OVERLAY_SKIP_PREFIXES),
        })
        if not plan['ok']:
            result['error'], result['detail'] = plan['error'], plan['detail']
            logger.error('[Update] tarball validation failed: missing %s', plan['missing_sentinel'])
            _emit_progress(progress, 'pull', 'error', result['detail'])
            return result
        for warn in plan['warnings']:
            logger.warning('[Update] %s', warn)

        skip_fn, backup_dir = _facade('_overlay_skip', _overlay_skip), plan['backup_dir']
        copied, backed_up, skipped = 0, 0, plan['skipped']
        try:
            for item in plan['files']:
                if skip_fn is not _overlay_skip and skip_fn(item['rel']):
                    skipped += 1
                    continue
                if item['backup']:
                    os.makedirs(os.path.dirname(item['backup']), exist_ok=True)
                    shutil.copy2(item['dest'], item['backup'])
                    backed_up += 1
                os.makedirs(os.path.dirname(item['dest']), exist_ok=True)
                shutil.copy2(item['src'], item['dest'])
                copied += 1
        except Exception as e:
            logger.error('[Update] tarball overlay failed after %d file(s): %s', copied, e, exc_info=True)
            return _tarball_stage_fail(result, 'overlay', e, progress, backup_dir=backup_dir, dest_root=root)

        logger.info('[Update] tarball overlay: copied=%d backed_up=%d skipped=%d backup=%s', copied, backed_up, skipped, backup_dir)
        integ = _verify_landed_py_integrity(plan['src_root'], root, backup_dir)
        fin = _rust_call('su_tarball_finalize_overlay', {
            'result': result, 'copied': copied, 'backed_up': backed_up, 'skipped': skipped,
            'new_version': plan['new_version'], 'integ': {'ok': integ['ok'], 'bad': [list(x) for x in integ['bad']]},
            'backup_dir': backup_dir, 'dest_root': root,
        })
        result = fin['result']
        if not fin['ok']:
            logger.error('[Update] landing verification failed: %d bad file(s): %s', fin['bad_count'], fin['bad_sample'])
            _emit_progress(progress, 'pull', 'error', result['detail'])
            return result
        _emit_progress(progress, 'pull', 'done')

        result = _run_deps_stage(result, 'tarball', bool(result['changed'] and plan['deps_changed']),
                                 _facade('_install_requirements', _install_requirements), progress)
        audit_log('self_update', old_version=old, new_version=result['new_version'], changed=result['changed'],
                  method='tarball', tag=tag, deps_changed=result['deps_changed'], deps_installed=result['deps_installed'])
        logger.info('[Update] applied via tarball: %s → %s (changed=%s)', old, result['new_version'], result['changed'])
        return result
    finally:
        try:
            shutil.rmtree(tmp_root, ignore_errors=True)
        except Exception as e:
            logger.debug('[Update] temp cleanup failed: %s', e)


def _prepare_updated_engine(result: dict, progress) -> dict:
    if not result.get('ok'):
        return result
    from lib.server.tofu_prepare import prepare_native_engine_artifact
    from lib.self_update._config import _ROOT as default_root

    def _emit(status: str, detail: str):
        if progress:
            try:
                progress('deps', status, detail)
            except Exception as exc:
                logger.debug('[Update] engine progress callback failed: %s', exc)

    _emit('active', 'Preparing matching storage engine')
    error = prepare_native_engine_artifact('application update', project=str(_facade('_ROOT', default_root)))
    ev = _rust_call('su_eval_engine_prep', {'result': result, 'error': error}, sanitize=True)
    result.update(ev['result'])
    _emit(*ev['event'])
    return result


def apply_update(progress=None) -> dict:
    if _facade('git_available', git_available)():
        return _prepare_updated_engine(_apply_via_git(progress=progress), progress)
    logger.info('[Update] no git checkout — using tarball-overlay fallback')
    latest = _facade('fetch_latest_release', fetch_latest_release)()
    if not latest or not latest.get('tag'):
        return _rust_call('su_apply_no_release_result', {'old_version': current_version()})
    return _prepare_updated_engine(_apply_via_tarball(latest['tag'], progress=progress), progress)
