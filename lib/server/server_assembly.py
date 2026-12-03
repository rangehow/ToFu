"""App-assembly startup steps (extracted from server.py)."""

import logging
import os
import time

from lib.runtime._rust_bridge import call as _rust_call

_boot = None
_server_log = None
_DEPLOYMENT_CONFIGURATION = None
_PROJECT_ROOT = None
_BOOT_STARTED_AT = None
_tofu_do_mlock = False

_READINESS_STORAGE_RETRY_DEADLINE_S = 240.0
_SIDECAR_START_ATTEMPTS = 6
_SIDECAR_START_BACKOFF_S = (1.0, 2.0, 4.0, 8.0, 15.0)
_BOOT_ORCHESTRATION_CONTINUITY_CANDIDATES = []
_boot_previous_shutdown: dict = {}
_start_log_aggregate_runtime_after_recovery = None


def set_boot_orchestration_continuity_candidates(candidates) -> None:
    global _BOOT_ORCHESTRATION_CONTINUITY_CANDIDATES
    _BOOT_ORCHESTRATION_CONTINUITY_CANDIDATES = list(candidates or [])


def pop_boot_orchestration_continuity_candidates() -> list:
    """Consume the boot continuity handoff; a second call returns empty."""
    global _BOOT_ORCHESTRATION_CONTINUITY_CANDIDATES
    candidates = _BOOT_ORCHESTRATION_CONTINUITY_CANDIDATES
    _BOOT_ORCHESTRATION_CONTINUITY_CANDIDATES = []
    return candidates


def inject_runtime(*, boot, server_log, deployment_configuration,
                   tofu_do_mlock, project_root, boot_started_at,
                   start_log_aggregate_runtime_after_recovery):
    """Bind server-owned globals so the moved steps keep their old behaviour."""
    if not callable(start_log_aggregate_runtime_after_recovery):
        raise TypeError(
            'inject_runtime requires a callable start_log_aggregate_runtime_after_recovery, got %r'
            % (start_log_aggregate_runtime_after_recovery,))
    global _boot, _server_log, _DEPLOYMENT_CONFIGURATION
    global _tofu_do_mlock, _PROJECT_ROOT, _BOOT_STARTED_AT
    global _start_log_aggregate_runtime_after_recovery
    _boot = boot
    _server_log = server_log
    _DEPLOYMENT_CONFIGURATION = deployment_configuration
    _tofu_do_mlock = tofu_do_mlock
    _PROJECT_ROOT = project_root
    _BOOT_STARTED_AT = boot_started_at
    _start_log_aggregate_runtime_after_recovery = start_log_aggregate_runtime_after_recovery


def _phase_plan(cfg=None):
    target = _DEPLOYMENT_CONFIGURATION if cfg is None else cfg
    return _rust_call('server.assembly.plan_boot_phases', {
        'role': target.process_role,
        'mode': getattr(target, 'mode', 'personal'),
        'distributed_preview_read_only': bool(getattr(target, 'distributed_preview_read_only', False)),
    })


def _load_or_create_flask_secret_key():
    from lib.config_dir import config_path as _cfg_path
    env_key = os.environ.get('FLASK_SECRET_KEY', '').strip()
    key_file = _cfg_path('flask_secret_key')
    file_key = None
    if not env_key:
        try:
            if os.path.isfile(key_file):
                with open(key_file, 'r', encoding='utf-8') as kf:
                    file_key = kf.read()
        except Exception as exc:
            logging.getLogger('server').debug('[FlaskSecret] existing key read failed: %s', exc)
    resolved = _rust_call('server.assembly.resolve_secret_key', {
        'env_key': env_key, 'file_key': file_key,
    })
    if resolved['persist']:
        try:
            os.makedirs(os.path.dirname(key_file), exist_ok=True)
            try:
                fd = os.open(key_file, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
                try:
                    os.write(fd, resolved['key'].encode('utf-8'))
                finally:
                    os.close(fd)
            except (AttributeError, OSError):
                with open(key_file, 'w', encoding='utf-8') as kf:
                    kf.write(resolved['key'])
        except Exception as exc:
            logging.getLogger('server').warning('[FlaskSecret] Failed to persist: %s', exc)
    return resolved['key']


def _check_frontend_artifact():
    if not _phase_plan()['owns_frontend']:
        _boot('Frontend asset validation skipped for process role %s.',
              _DEPLOYMENT_CONFIGURATION.process_role)
        return
    try:
        from lib.vite_assets import validate_published_vite_artifact
        validate_published_vite_artifact()
    except Exception as artifact_error:
        message = _rust_call('server.assembly.format_frontend_error', {
            'role': _DEPLOYMENT_CONFIGURATION.process_role,
            'error': str(artifact_error),
        })
        _server_log.error(message)
        raise RuntimeError(message) from artifact_error


def _validate_imports():
    """Validate critical imports at startup."""
    manifest = _rust_call('server.assembly.import_manifest', {})
    _boot('Validating critical imports…')
    failures = []
    for mod_name in manifest['critical_imports']:
        _boot('  • importing %s', mod_name)
        try:
            __import__(mod_name)
        except ImportError as ie:
            failures.append([mod_name, str(ie)])
            _server_log.exception('Critical import failed: %s — %s', mod_name, ie)
    if failures:
        raise ImportError(_rust_call('server.assembly.format_import_failures', {'failures': failures}))
    _boot('All critical imports validated.')

    if _tofu_do_mlock:
        _boot('Eager-loading native extensions (FUSE SIGBUS mitigation)…')
        for mod in manifest['native_preloads']:
            try:
                __import__(mod)
            except ImportError as ie:
                _server_log.warning('Native preload failed (required): %s — %s', mod, ie)
        for mod in manifest['native_preloads_optional']:
            try:
                __import__(mod)
            except ImportError as ie:
                _server_log.debug('Optional native preload %s unavailable: %s', mod, ie)
        _boot('Native extensions preloaded.')
    else:
        _boot('Native extension preload skipped (mlock disabled).')


def _run_readiness_critical_storage_step(label, step, *, deadline_s=_READINESS_STORAGE_RETRY_DEADLINE_S):
    """Run one readiness-critical storage step, absorbing transient outages."""
    started = time.monotonic()
    delay = 1.0
    attempt = 0
    while True:
        attempt += 1
        attempt_started = time.monotonic()
        _server_log.info('Recovery step start label=%s attempt=%d', label, attempt)
        try:
            result = step()
            _server_log.info('Recovery step done label=%s attempt=%d elapsed_s=%.3f',
                             label, attempt, time.monotonic() - attempt_started)
            return result
        except Exception as exc:
            decision = _rust_call('server.assembly.decide_readiness_retry', {
                'label': label, 'attempt': attempt,
                'elapsed_s': time.monotonic() - started,
                'deadline_s': float(deadline_s), 'delay_s': delay,
                'retryable': getattr(exc, 'retryable', None) is True,
                'exc_code': str(getattr(exc, 'code', type(exc).__name__)),
                'exc_msg': str(getattr(exc, 'message', str(exc))),
                'exc_str': str(exc),
            })
            if not decision['retry']:
                _server_log.error('%s', decision['log_message'])
                raise
            _server_log.info('%s', decision['log_message'])
            time.sleep(decision['wait_s'])
            delay = decision['next_delay_s']


def _start_storage_authority_sql():
    """Start and verify the required storage authority."""
    from lib.storage import storage_status
    from lib.storage.service import storage_runtime

    if not os.environ.get('TOFU_STORAGE_CONNECTION_FILE'):
        from lib.server.tofu_prepare import prepare_native_engine_artifact
        preparation_error = prepare_native_engine_artifact('storage startup', project=_PROJECT_ROOT)
        if preparation_error:
            raise RuntimeError(preparation_error)
    _boot('Starting storage sidecar…')
    status = None
    runtime = storage_runtime()
    for attempt in range(1, _SIDECAR_START_ATTEMPTS + 1):
        try:
            runtime.start()
            status = storage_status()
            if not status.get('ready'):
                raise RuntimeError('storage sidecar did not report ready')
        except Exception as exc:
            decision = _rust_call('server.assembly.decide_sidecar_start_retry', {
                'attempt': attempt, 'max_attempts': _SIDECAR_START_ATTEMPTS,
                'backoff_s': list(_SIDECAR_START_BACKOFF_S),
                'retryable_false': getattr(exc, 'retryable', None) is False,
                'exc_str': str(exc),
            })
            if not decision['retry']:
                raise
            _server_log.warning('%s', decision['log_message'])
            time.sleep(decision['wait_s'])
        else:
            break
    _server_log.info('[Storage] required sidecar ready backend=%s pid=%s',
                     status.get('backend', 'unknown'), status.get('pid', 'unknown'))
    from lib.storage.service import started_storage_runtime
    runtime = started_storage_runtime()
    if runtime is not None and _DEPLOYMENT_CONFIGURATION is not None:
        from lib.router.watchdog.storage import register_storage_fence_reports
        register_storage_fence_reports(runtime, process_role=_DEPLOYMENT_CONFIGURATION.process_role)
    _boot('Storage sidecar ready.')


def _validate_storage_cutover_boundary():
    """Fail before lease acquisition while any legacy DB owner remains."""
    from pathlib import Path
    from lib.storage.storage_boundary import require_exclusive_sidecar_boundary
    _boot('Validating exclusive storage boundary…')
    require_exclusive_sidecar_boundary(Path(_PROJECT_ROOT))
    _boot('Exclusive storage boundary ready.')


def _run_boot_recovery_step(label, step, *, attempts=4):
    """Run one boot recovery step with bounded backoff, isolated from the rest."""
    delay = 2.0
    for attempt in range(1, attempts + 1):
        attempt_started = time.monotonic()
        _server_log.info('Recovery step start label=%s attempt=%d', label, attempt)
        try:
            result = step()
            _server_log.info('Recovery step done label=%s attempt=%d elapsed_s=%.3f',
                             label, attempt, time.monotonic() - attempt_started)
            return result
        except Exception as exc:
            decision = _rust_call('server.assembly.decide_boot_recovery_retry', {
                'label': label, 'attempt': attempt, 'max_attempts': int(attempts),
                'delay_s': delay, 'retryable': getattr(exc, 'retryable', None) is True,
                'exc_str': str(exc), 'exc_msg': str(getattr(exc, 'message', str(exc))),
            })
            if not decision['retry']:
                _server_log.warning('%s', decision['log_message'])
                return
            _server_log.info('%s', decision['log_message'])
            time.sleep(decision['wait_s'])
            delay = decision['next_delay_s']


def converge_startup_model_routing(deployment):
    """Certify the personal route aggregate before this owner recovers work."""
    if not _phase_plan(deployment)['should_converge_model_routing']:
        return
    from lib.identity import PERSONAL_USER_ID
    from lib.model_routing import ModelRoutingRepository, OwnerBoundary, bootstrap_owner_model_routing
    from lib.model_routing.world_catalog import sync_world_model_catalog
    from lib.oauth.outbound import reconcile_oauth_providers

    boundary = OwnerBoundary.create(PERSONAL_USER_ID)
    repository = ModelRoutingRepository()
    result = bootstrap_owner_model_routing(boundary, repository=repository)
    _rust_call('server.assembly.validate_model_routing_result', {'result': result}, sanitize=True)
    reconcile_oauth_providers(owner_user_id=boundary.owner_user_id, repository=repository, stored_only=True)
    sync_world_model_catalog(boundary=boundary, repository=repository)


def _init_database():
    """Recover all process-local services after sidecar storage is ready."""
    _boot('Storage authority ready; recovering process-local state.')
    plan = _phase_plan()
    if plan['skip_init_for_preview']:
        _server_log.info('[Server] task recovery disabled by distributed read-only preview fence (role=%s)',
                         _DEPLOYMENT_CONFIGURATION.process_role)
        _start_log_aggregate_runtime_after_recovery()
        return

    from lib.conversations.project_brain_startup import ensure_project_brain_cutover
    _run_readiness_critical_storage_step('project-brain cutover', ensure_project_brain_cutover)
    if not plan['owns_task_recovery']:
        _server_log.info('[Server] task recovery is not owned by process role=%s',
                         _DEPLOYMENT_CONFIGURATION.process_role)
        _start_log_aggregate_runtime_after_recovery()
        return

    previous_shutdown = None
    try:
        from lib.shutdown_marker import report_and_arm
        previous_shutdown = report_and_arm()
    except Exception as exc:
        _server_log.warning('Shutdown-marker classification failed: %s', exc)

    from lib.project_mod.foreground_command_records import retire_orphaned_foreground_commands
    _run_boot_recovery_step('orphaned command retirement', retire_orphaned_foreground_commands, attempts=1)
    from lib.project_mod.workspace_lease import start_lock_file_reclamation
    _run_boot_recovery_step('workspace lock-file reclamation', start_lock_file_reclamation, attempts=1)

    from lib.tasks_pkg.manager import record_boot_interrupted_conversations, recover_stale_tasks_on_startup
    restart_scope_ms = int(_BOOT_STARTED_AT * 1000)
    recovery_result = _run_readiness_critical_storage_step(
        'task and turn recovery',
        lambda: recover_stale_tasks_on_startup(prev_shutdown=previous_shutdown, created_before_ms=restart_scope_ms),
    )
    _run_boot_recovery_step(
        'pending-resume record', lambda: record_boot_interrupted_conversations(recovery_result), attempts=2)
    from lib.conversations.restart_resume import set_boot_recovered
    set_boot_recovered(recovery_result, previous_shutdown=previous_shutdown)
    _boot_previous_shutdown.clear()
    _boot_previous_shutdown.update(previous_shutdown or {})

    from lib.tasks_pkg.background_commands import recover_background_commands_on_startup
    _run_boot_recovery_step('background command recovery', lambda: recover_background_commands_on_startup(), attempts=2)
    from lib.conversations.project_brain_startup import recover_active_work_items
    _run_readiness_critical_storage_step('active work-item recovery', recover_active_work_items)

    try:
        from lib.orchestration.startup_recovery import retire_interrupted_orchestration_runs_detailed
        retirement = retire_interrupted_orchestration_runs_detailed(
            error=_rust_call('server.assembly.orchestration_retirement_error', {}),
        )
        set_boot_orchestration_continuity_candidates(retirement.candidates)
        if retirement.retired:
            _server_log.warning('Retired %d interrupted orchestration run(s)', retirement.retired)
    except Exception as exc:
        _server_log.warning('Orchestration run recovery failed: %s', exc)

    _start_log_aggregate_runtime_after_recovery()


def _run_post_ready_deferred():
    """Best-effort recovery that must not hold the readiness gate."""
    plan = _phase_plan()
    if plan['skip_post_ready_for_shard']:
        return
    try:
        from lib.storage.warmup import start_keep_warm
        start_keep_warm(initial_pass=True)
    except Exception as exc:
        _server_log.warning('[Server] storage warm-up aborted: %s', exc)
    from lib.turn_lifecycle import cleanup_superseded_attempts
    _run_boot_recovery_step('superseded-attempt cleanup', cleanup_superseded_attempts)
    if plan['run_post_ready_recovery']:
        from lib.message_queue import drain_idle_background_batches
        _run_boot_recovery_step('background batch wake', drain_idle_background_batches, attempts=2)
        try:
            from lib.identity import PERSONAL_USER_ID
            from lib.storage.mcp_declarations import start_legacy_slot_compaction
            start_legacy_slot_compaction(user_id=int(os.environ.get('TOFUDB_OWNER_ID', str(PERSONAL_USER_ID))))
        except Exception as exc:
            _server_log.warning('[Server] MCP declaration compaction failed to start: %s', exc)
        from lib.swarm.integration import rehydrate_swarms_on_startup
        _run_boot_recovery_step('swarm rehydration', rehydrate_swarms_on_startup)
        from lib.conversations.restart_resume import resume_restart_paused_turns
        from lib.server.restart_notice import deliver_restart_notices
        _run_boot_recovery_step(
            'restart resume', lambda: resume_restart_paused_turns(
                previous_shutdown=dict(_boot_previous_shutdown) or None), attempts=2)
        _run_boot_recovery_step('restart notices', deliver_restart_notices, attempts=1)
    try:
        from lib.swarm.integration import start_swarm_output_cleanup
        start_swarm_output_cleanup()
    except Exception as exc:
        _server_log.warning('Swarm output cleanup failed to start: %s', exc)
