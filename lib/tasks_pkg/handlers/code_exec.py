# HOT_PATH
"""Code execution handler: run_command (shell commands in project sandbox)."""

from __future__ import annotations

import re
import threading
import time

from lib.log import get_logger, task_log_tag
from lib.project_mod.config import MAX_COMMAND_OUTPUT
from lib.tasks_pkg.executor import (
    _build_simple_meta,
    _finalize_tool_round,
    tool_registry,
)
from lib.tasks_pkg.manager import append_event
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)

try:
    from lib.qr import LiveQrScanner as _LiveQrScanner
except Exception as _e:  # pragma: no cover - defensive: never break run_command
    _LiveQrScanner = None
    logger.warning('[code_exec] live QR scanning unavailable: %s', _e)


_COALESCE_MS = 200            # max wall-clock between flushes
_COALESCE_BYTES = 4096        # flush as soon as buffered output exceeds this
RUN_COMMAND_LIVE_GRACE_MS = 350
RUN_COMMAND_RECOVERY_OUTPUT_MAX_CHARS = max(1, int(MAX_COMMAND_OUTPUT))


def _command_progress_timing(task, round_entry):
    """Sample one command on the task's live monotonic clock, before observation."""
    from lib.agent_core.execution_clock import ExecutionClock
    clock = task.get('_executionClock')
    start = round_entry.get('execStartTs')
    if not isinstance(clock, ExecutionClock) or not isinstance(start, (int, float)):
        return {}
    timing = dict(
        _rust_bridge.call(
            'handlers.compute_command_progress_timing',
            {
                'start': start,
                'origin': clock.origin_at_ms,
                'now': clock.now_ms(),
                'deadline': round_entry.get('deadlineTs'),
            },
            sanitize=True,
        )
    )
    if timing:
        round_entry.update(timing)
    return timing


class _RunCommandSpawnLifecycle:
    """Delay presentation/durability until a command proves it is long-lived.

    The subprocess callback itself only stamps the authoritative clocks and
    arms a timer. The timer publishes the running frame and checkpoint from a
    background thread, keeping event-store latency out of the subprocess start
    path. ``finish`` cancels that work for commands that settle inside the
    grace window.
    """

    def __init__(self, task, rn, round_entry, grace_ms):
        self._task = task
        self._rn = rn
        self._round_entry = round_entry
        self._grace_s = max(0.0, float(grace_ms) / 1000.0)
        self._condition = threading.Condition()
        self._started = False
        self._finished = False
        self._publishing = False
        self._ready = False
        self._timer = None
        self._exec_start_ms = None
        self._deadline_ms = None
        self._live_callbacks = []

    def __call__(self, exec_start_ms, deadline_ms):
        with self._condition:
            if self._started:
                return
            self._started = True
            from lib.agent_core.execution_clock import ExecutionClock
            execution_clock = self._task.get('_executionClock')
            if isinstance(execution_clock, ExecutionClock):
                budget_ms = None if deadline_ms is None else max(0, deadline_ms - exec_start_ms)
                exec_start_ms = execution_clock.now_ms()
                deadline_ms = None if budget_ms is None else exec_start_ms + budget_ms
            self._exec_start_ms = exec_start_ms
            self._deadline_ms = deadline_ms
            self._round_entry['execStartTs'] = exec_start_ms
            if deadline_ms is not None:
                self._round_entry['deadlineTs'] = deadline_ms
            else:
                self._round_entry.pop('deadlineTs', None)
            if self._finished:
                return
            timer = threading.Timer(self._grace_s, self._start_publish)
            timer.daemon = True
            self._timer = timer
            timer.start()

    def add_live_callback(self, callback):
        call_now = False
        with self._condition:
            if self._ready:
                call_now = True
            elif not self._finished:
                self._live_callbacks.append(callback)
        if call_now:
            callback()

    @property
    def is_live(self):
        with self._condition:
            return self._ready

    def ensure_live(self):
        """Promote a chatty command before the time grace expires."""
        self._start_publish(background=True)

    def _start_publish(self, background=False):
        with self._condition:
            if (not self._started or self._finished or self._publishing
                    or self._ready):
                return
            self._publishing = True
            timer = self._timer
            self._timer = None
            if timer is not None and timer is not threading.current_thread():
                timer.cancel()
        if background:
            worker = threading.Thread(
                target=self._publish,
                name='tofu-run-command-live-start',
                daemon=True,
            )
            worker.start()
        else:
            self._publish()

    def _publish(self):
        ev = {
            'type': 'tool_progress',
            'roundNum': self._rn,
            'toolCallId': self._round_entry.get('toolCallId', ''),
            'toolName': self._round_entry.get('toolName') or 'run_command',
            'stream': 'stdout',
            'chunk': '',
            'execStartTs': self._exec_start_ms,
            **_command_progress_timing(self._task, self._round_entry),
        }
        if self._deadline_ms is not None:
            ev['deadlineTs'] = self._deadline_ms
        try:
            append_event(self._task, ev)
        except Exception as exc:
            logger.warning(
                '[code_exec] live-start event failed (non-fatal) task=%s '
                'round=%s: %s',
                (self._task.get('id') or '?'), self._rn, exc)

        # Output may only overtake the empty live-start frame after that frame
        # has passed through append_event, preserving presentation order.
        with self._condition:
            self._ready = True
            callbacks = self._live_callbacks
            self._live_callbacks = []
        for callback in callbacks:
            try:
                callback()
            except Exception as exc:
                logger.warning(
                    '[code_exec] live-start callback failed (non-fatal): %s',
                    exc)

        if not self._task.get('_suppressCheckpoint'):
            try:
                from lib.tasks_pkg.manager import checkpoint_task_partial
                checkpoint_task_partial(self._task, force=True)
            except Exception as exc:
                logger.warning(
                    '[code_exec] spawn checkpoint failed (non-fatal) '
                    'task=%s round=%s: %s',
                    (self._task.get('id') or '?'), self._rn, exc)
        with self._condition:
            self._publishing = False
            self._condition.notify_all()

    def finish(self):
        """Settle the lifecycle and return whether live state was published."""
        with self._condition:
            self._finished = True
            timer = self._timer
            self._timer = None
            if timer is not None:
                timer.cancel()
            while self._publishing:
                self._condition.wait()
            return self._ready


def _defer_run_command_progress(callback, lifecycle):
    """Buffer small early output until the command enters its live phase."""
    if lifecycle is None:
        return callback

    state = {
        'lock': threading.Lock(),
        'active': False,
        'detached': False,
        'buffer': [],
        'bytes': 0,
    }

    def _activate():
        with state['lock']:
            if state['detached']:
                state['buffer'] = []
                state['bytes'] = 0
                return
            state['active'] = True
            buffered = state['buffer']
            state['buffer'] = []
            state['bytes'] = 0
        for stream, text in buffered:
            callback(stream, text)

    lifecycle.add_live_callback(_activate)

    def _on_chunk(stream, text):
        if not text:
            return
        activate = False
        with state['lock']:
            if state['detached']:
                return
            if state['active']:
                direct = True
            else:
                direct = False
                state['buffer'].append((stream, text))
                state['bytes'] += len(text.encode('utf-8'))
                activate = state['bytes'] >= _COALESCE_BYTES
        if direct:
            callback(stream, text)
        elif activate:
            lifecycle.ensure_live()

    def _flush():
        with state['lock']:
            active = state['active']
            if not active or state['detached']:
                # The final authoritative tool result already contains this
                # small output; an intermediate progress write adds no value.
                state['buffer'] = []
                state['bytes'] = 0
        if active and not state['detached']:
            callback.flush()

    _on_chunk.flush = _flush

    close = getattr(callback, 'close', None)
    if callable(close):
        def _close(terminal_reason=None):
            with state['lock']:
                active = state['active']
                if not active:
                    state['buffer'] = []
                    state['bytes'] = 0
            return close(terminal_reason if active else None)
        _on_chunk.close = _close

    finalize_output = getattr(callback, 'finalize_output', None)
    if callable(finalize_output):
        def _finalize(*, complete=True):
            with state['lock']:
                active = state['active']
                if not active:
                    state['buffer'] = []
                    state['bytes'] = 0
            if active:
                return finalize_output(complete=complete)
            if callable(close):
                close()
            return callback.output_writer.finalize(complete=complete)
        _on_chunk.finalize_output = _finalize

    if hasattr(callback, 'output_writer'):
        _on_chunk.output_writer = callback.output_writer

    def _detach():
        """Stop foreground presentation while the subprocess keeps draining."""
        with state['lock']:
            state['detached'] = True
            state['buffer'] = []
            state['bytes'] = 0

    _on_chunk.detach = _detach
    return _on_chunk


def _remember_bounded_partial_output(state, text):
    """Retain one command-output prefix/tail inside the recovery budget."""
    if not text:
        return
    state['partial_total_chars'] += len(text)
    prefix = state['partial_prefix']
    prefix_room = state['partial_prefix_limit'] - len(prefix)
    if prefix_room > 0:
        prefix += text[:prefix_room]
        text = text[prefix_room:]
        state['partial_prefix'] = prefix
    if text:
        tail = state['partial_suffix'] + text
        state['partial_suffix'] = tail[-state['partial_suffix_limit']:]


def _render_bounded_partial_output(state):
    """Render exact output below the cap, otherwise a bounded prefix/tail."""
    return str(
        _rust_bridge.call(
            'handlers.render_bounded_partial_output',
            {
                'total': int(state['partial_total_chars']),
                'prefix': state['partial_prefix'],
                'suffix': state['partial_suffix'],
                'limit': int(RUN_COMMAND_RECOVERY_OUTPUT_MAX_CHARS),
            },
            sanitize=True,
        )
    )


def _make_run_command_progress_cb(
        task, rn, round_entry, command, runtime_context=None, lifecycle=None):
    """Build an ``on_chunk(stream, text)`` callback for tool_run_command.

    Each call appends the chunk to ``round_entry['_partialOutput']`` for
    state-snapshot recovery, and emits a coalesced ``tool_progress`` SSE
    event so the frontend can render output as it arrives.

    Coalescing: chunks are buffered for up to ``_COALESCE_MS`` or
    ``_COALESCE_BYTES`` (whichever comes first) before being flushed as a
    single SSE event.  This avoids flooding the event queue when a command
    produces tight-loop output (e.g. ``yes``, build logs).
    """
    if runtime_context is not None:
        from lib.tasks_pkg.tool_runtime import bind_tool_progress_sink

        sink = bind_tool_progress_sink(runtime_context)
        writer = runtime_context.open_output_writer()
        scanner = _LiveQrScanner() if _LiveQrScanner is not None else None

        def _publish(stream, text):
            if not text:
                return
            writer.write(text)
            sink.publish(stream, text, **_command_progress_timing(task, round_entry))

        def _flush():
            sink.flush()
            if scanner is None:
                return
            try:
                fresh = scanner.scan(sink.snapshot)
            except Exception as exc:
                logger.warning(
                    '[code_exec] live QR scan failed (non-fatal): %s', exc)
                return
            if not fresh:
                return
            acc = list(round_entry.get('qrImages') or [])
            acc.extend(fresh)
            round_entry['qrImages'] = acc
            sink.publish('stdout', '', qrImages=acc)
            sink.flush()

        def _finalize(*, complete=True):
            _flush()
            sink.close('completed' if complete else 'cancelled')
            return writer.finalize(complete=complete)

        _publish.flush = _flush
        _publish.close = sink.close
        _publish.finalize_output = _finalize
        _publish.output_writer = writer
        return _defer_run_command_progress(_publish, lifecycle)

    state = {
        'buf': [],            # list[(stream, text)]
        'bytes': 0,
        'last_flush': time.monotonic(),
        'lock': threading.Lock(),
        'timer': None,
        'partial_prefix': '',
        'partial_suffix': '',
        'partial_total_chars': 0,
        'partial_prefix_limit': (
            RUN_COMMAND_RECOVERY_OUTPUT_MAX_CHARS * 3 // 4),
        'partial_suffix_limit': max(
            1, RUN_COMMAND_RECOVERY_OUTPUT_MAX_CHARS
            - RUN_COMMAND_RECOVERY_OUTPUT_MAX_CHARS * 3 // 4),
        'qr': _LiveQrScanner() if _LiveQrScanner is not None else None,
    }

    def _flush_locked():
        if not state['buf']:
            return
        merged = [
            (item[0], item[1])
            for item in _rust_bridge.call(
                'handlers.merge_progress_chunks',
                {'chunks': [[s, t] for s, t in state['buf']]},
                sanitize=True,
            )
        ]

        state['buf'] = []
        state['bytes'] = 0
        state['last_flush'] = time.monotonic()
        if state['timer'] is not None:
            try:
                state['timer'].cancel()
            except Exception as e:
                logger.debug('[run_command progress] timer cancel failed: %s', e)
            state['timer'] = None

        # Mirror partial output onto the round_entry so a
        # state-snapshot reconnect can replay it (see manager.append_event).
        for s, t in merged:
            _remember_bounded_partial_output(state, t)
            partial = _render_bounded_partial_output(state)
            round_entry['_partialOutput'] = partial
            round_entry['_partialOutputTotalChars'] = state[
                'partial_total_chars']
            if state['partial_total_chars'] > RUN_COMMAND_RECOVERY_OUTPUT_MAX_CHARS:
                round_entry['_partialOutputTruncated'] = True
            else:
                round_entry.pop('_partialOutputTruncated', None)
            append_event(task, {
                'type': 'tool_progress',
                'roundNum': rn,
                'toolCallId': round_entry.get('toolCallId', ''),
                'stream': s,
                'chunk': t,
                **_command_progress_timing(task, round_entry),
                'toolName': round_entry.get('toolName') or 'run_command',
            })

        scanner = state.get('qr')
        if scanner is not None:
            try:
                fresh = scanner.scan(partial)
            except Exception as e:
                logger.warning('[code_exec] live QR scan failed (non-fatal): %s', e)
                fresh = []
            if fresh:
                acc = list(round_entry.get('qrImages') or [])
                acc.extend(fresh)
                round_entry['qrImages'] = acc
                append_event(task, {
                    'type': 'tool_progress',
                    'roundNum': rn,
                    'toolCallId': round_entry.get('toolCallId', ''),
                    'stream': 'stdout',
                    'chunk': '',
                    'toolName': round_entry.get('toolName') or 'run_command',
                    'qrImages': acc,
                })
                logger.info('[code_exec] surfaced %d live QR code(s) for a '
                            'still-running command (task=%s)',
                            len(fresh), task_log_tag(task.get('id', '?')))

    def _delayed_flush():
        with state['lock']:
            _flush_locked()

    def _on_chunk(stream, text):
        if not text:
            return
        with state['lock']:
            state['buf'].append((stream, text))
            state['bytes'] += len(text)
            now = time.monotonic()
            if (state['bytes'] >= _COALESCE_BYTES
                    or (now - state['last_flush']) * 1000 >= _COALESCE_MS):
                _flush_locked()
            elif state['timer'] is None:
                # Schedule a deferred flush so the last partial chunk
                # doesn't sit forever waiting for a follow-up.
                t = threading.Timer(_COALESCE_MS / 1000.0, _delayed_flush)
                t.daemon = True
                state['timer'] = t
                t.start()

    # Expose a final-flush hook so the handler can drain after the command
    # exits (in case the last chunk fell below the threshold).
    def _final_flush():
        with state['lock']:
            _flush_locked()
    _on_chunk.flush = _final_flush  # attribute on closure for the handler
    return _defer_run_command_progress(_on_chunk, lifecycle)


def _make_run_command_spawn_cb(task, rn, round_entry):
    """Build an ``on_spawn(exec_start_ms, deadline_ms)`` callback.

    Fires ONCE when the subprocess is spawned. The authoritative clocks are
    stamped immediately, while their presentation event and running-round
    checkpoint are delayed briefly so short commands only pay for their final
    result.

    1. **Publishes the deadline.** The countdown cannot be derived on the
       client: the effective budget is the requested ``timeout`` AFTER the
       cross-DC multiplier and the ``MAX_COMMAND_TIMEOUT`` clamp, and the
       round's ``tStart`` is the ANNOUNCE time, not the spawn time (a write
       approval can sit minutes in between). Both clocks are therefore
       stamped by the backend and shipped verbatim.

    2. **Forces a checkpoint.** ``deadlineTs`` only exists AFTER the round was
       announced, so it can never ride the ``tool_start`` frame. And during a
       long command NEITHER periodic checkpoint fires — the orchestrator's runs
       after a round completes, the stream's on a content delta — so whether a
       running round reached the DB was a race. Without this write, switching
       conversations mid-command would find no round to project and the
       countdown would restart from nothing, which is exactly the failure this
       feature exists to prevent.

    Best-effort throughout: telemetry must never abort a running command.
    """
    return _RunCommandSpawnLifecycle(
        task, rn, round_entry, RUN_COMMAND_LIVE_GRACE_MS)


def _make_grep_intercept_cb(task, rn, round_entry):
    """Publish display-only metadata when run_command delegates a file grep.

    The empty progress frame updates the running card immediately. No marker is
    appended to ``toolContent`` or subprocess output, so the model protocol and
    restored command transcript remain a normal ``run_command`` invocation.
    """
    fired = {'done': False}

    def _on_intercept(_count=1):
        if fired['done']:
            return
        fired['done'] = True
        round_entry['grepSearchIntercepted'] = True
        append_event(task, {
            'type': 'tool_progress',
            'roundNum': rn,
            'toolCallId': round_entry.get('toolCallId', ''),
            'toolName': round_entry.get('toolName') or 'run_command',
            'stream': 'stdout',
            'chunk': '',
            'grepSearchIntercepted': True,
        })

    return _on_intercept


def _make_stdin_callback(task, rn, round_entry, command):
    """Create a callback that pauses execution and asks the user for stdin input.

    When the subprocess appears to be waiting for stdin (no output for N seconds),
    this callback:
    1. Emits a ``stdin_request`` SSE event with the prompt context
    2. Blocks until the user submits input via ``/api/chat/stdin_response``
    3. Returns the user's input string (or None if aborted)
    """
    from lib.ids import short_id
    from lib.tasks_pkg.stdin_handler import request_stdin

    def _stdin_cb(prompt_hint):
        from lib.project_mod.command_log import command_log_fields
        stdin_id = short_id('stdin_', 12)
        logger.info('[Executor] stdin wait detected %s stdin_id=%s prompt_hint=%.200s',
                    command_log_fields(command, task=task,
                                       tool_call_id=round_entry.get('toolCallId', '')),
                    stdin_id, prompt_hint)

        round_entry['status'] = 'awaiting_stdin'
        round_entry['stdinId'] = stdin_id
        round_entry['stdinPrompt'] = prompt_hint
        append_event(task, {
            'type': 'stdin_request',
            'roundNum': rn,
            'toolCallId': round_entry.get('toolCallId', ''),
            'stdinId': stdin_id,
            'prompt': prompt_hint,
            'command': command[:200],
        })

        try:
            return request_stdin(stdin_id, task=task)
        finally:
            # EOF, timeout and wait failure retire the same visible prompt.
            # Preserve a terminal status installed concurrently by cancellation.
            if round_entry.get('status') == 'awaiting_stdin':
                round_entry['status'] = 'searching'
            round_entry.pop('stdinId', None)
            round_entry.pop('stdinPrompt', None)
            append_event(task, {
                'type': 'stdin_resolved',
                'roundNum': rn,
                'toolCallId': round_entry.get('toolCallId', ''),
                'stdinId': stdin_id,
            })

    return _stdin_cb


# code_exec is registered as a special handler (matched via round_entry, not fn_name)
def _project_output_artifact(tool_content, artifact):
    """Use the writer preview while preserving command terminal markers."""
    if artifact is None or (not artifact.spilled and not artifact.degraded):
        return tool_content

    from lib.tools.result_value import (
        CapturedToolResult, ResultPart, TrustedResultText,
    )

    spec = _rust_bridge.call(
        'handlers.project_output_artifact_spec',
        {
            'tool_content': tool_content,
            'artifact_text': artifact.text,
            'artifact_ref': artifact.artifact_ref,
            'size_bytes': int(artifact.size_bytes),
            'complete': bool(artifact.complete),
            'degraded': bool(artifact.degraded),
            'degraded_reason': artifact.degraded_reason,
        },
        sanitize=True,
    )
    parts = [ResultPart('text', spec['prefix'])]
    if artifact.artifact_ref and not artifact.degraded:
        parts.append(ResultPart('artifact', reference=artifact.artifact_ref))
    else:
        parts.append(ResultPart('text', artifact.text))
    parts.append(ResultPart('text', spec['terminal']))
    result = CapturedToolResult(
        tuple(parts),
        execution_status='ok',
        source_coverage=spec['sourceCoverage'],
        retention_coverage=spec['retentionCoverage'],
    )
    return TrustedResultText(
        spec['visibleText'],
        canonical=result,
        source_omitted=bool(spec['sourceOmitted']),
    )


def _register_output_artifact_origin(task, round_entry, artifact, *,
                                     tool_name, display, tool_call_id):
    """Register owner-local provenance for continuation-tool presentation."""
    if artifact is None or not artifact.artifact_ref:
        return
    from lib.tool_results.tool_result_artifacts import register_artifact_provenance

    register_artifact_provenance(
        task,
        artifact.artifact_ref,
        tool_name=tool_name,
        display=display,
        llm_round=round_entry.get('llmRound'),
        tool_call_id=tool_call_id,
    )


def finalize_command_output(task, round_entry, progress, tool_content, *,
                            runtime_context, command, tool_call_id,
                            command_failed=False):
    """Close captured output for both command surfaces, retaining failure evidence.

    Call from the execution ``finally`` after retiring progress callbacks.
    A failed command owns its original exception; secondary storage/projection
    errors are logged rather than replacing it. Successful execution still
    reports output-finalization errors through normal tool settlement.
    """
    finalize_output = getattr(progress, 'finalize_output', None)
    if not callable(finalize_output):
        return tool_content
    from lib.tasks_pkg.handlers._background_command import is_background_command_result

    incomplete = command_failed or (
        runtime_context is not None and runtime_context.cancellation_requested
    ) or '[Command timed out]' in tool_content or (
        '[Command interrupted by' in tool_content
    ) or is_background_command_result(tool_content)
    try:
        artifact = finalize_output(complete=not incomplete)
        tool_content = _project_output_artifact(tool_content, artifact)
        _register_output_artifact_origin(
            task, round_entry, artifact,
            tool_name='run_command', display=command, tool_call_id=tool_call_id)
        if artifact.spilled:
            round_entry['outputArtifact'] = {
                'artifactRef': artifact.artifact_ref,
                'sizeBytes': artifact.size_bytes,
                'complete': artifact.complete,
                'degraded': artifact.degraded,
                'degradedReason': artifact.degraded_reason,
            }
    except Exception:
        if not command_failed:
            raise
        logger.warning('Command output finalization failed after execution failure',
                       exc_info=True)
    return tool_content


@tool_registry.special('__code_exec__', category='code',
                       description='Execute a shell command in the project sandbox')
def _handle_code_exec(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path, project_enabled, all_tools=None):
    from lib.project_mod import execute_standalone_command
    cmd = fn_args.get('command', '')
    from lib.tasks_pkg.handlers.authenticated_download import (
        maybe_redirect_authenticated_download,
    )
    redirected = maybe_redirect_authenticated_download(
        task=task, cfg=cfg, command=cmd)
    if redirected is not None:
        round_entry['authenticatedDownloadRedirected'] = True
        meta = {
            'toolName': 'code_exec',
            'command': redirected.display_command,
            'output': redirected.tool_content,
            'exitCode': '0' if redirected.ok else 'not-run',
            'timedOut': False,
            'badge': redirected.badge,
            'authenticatedDownloadRedirected': True,
        }
        if redirected.receipt:
            meta['serverStagingReceipt'] = redirected.receipt
        _finalize_tool_round(
            task, rn, round_entry, [meta],
            status='done' if redirected.ok else 'error')
        return tc_id, redirected.tool_content, False
    # Explicit mode uses the same durable completion lane as steer handoff.
    if fn_args.get('background'):
        from lib.tasks_pkg.conversation_delivery import deferred_completion_refusal
        refusal = deferred_completion_refusal(task, fn_name, fn_args)
        if refusal:
            meta = {'toolName': 'code_exec', 'command': cmd, 'output': refusal,
                    'exitCode': 'not-run', 'notRun': True, 'timedOut': False,
                    'badge': 'unsupported'}
            _finalize_tool_round(task, rn, round_entry, [meta], status='error')
            return tc_id, refusal, False
        from lib.tasks_pkg.background_commands import (
            background_command_result, start_background_command,
        )
        from lib.project_mod.run_command import command_execution_source
        from lib.project_mod.tool_admission import RecordedCommandSource, tool_admission_scope
        background_command = command_execution_source(cmd)
        background_args = dict(fn_args)

        def _execute_explicit_background(bg_task, exec_ctx):
            wrapped = exec_ctx.get('wrapped_command')
            if not wrapped:
                return execute_standalone_command(
                    fn_name, background_args, stdin_callback=None, on_chunk=None,
                    on_spawn=None, on_grep_intercept=None, runtime_context=None,
                    task=bg_task)
            spawned = False

            def _note_spawn(*_spawn_args):
                nonlocal spawned
                spawned = bool(bg_task.get('_subprocess_pid'))
                exec_ctx['note_spawn'](bg_task.get('_subprocess_pid'),
                                       bg_task.get('_subprocess_pgid'))

            with tool_admission_scope(tool_name='run_command', command_source=RecordedCommandSource(
                    background_command, wrapped)):
                result = execute_standalone_command(
                    fn_name, dict(background_args, command=wrapped), stdin_callback=None,
                    on_chunk=None, on_spawn=_note_spawn, on_grep_intercept=None,
                    runtime_context=None, task=bg_task)
            if spawned:
                return exec_ctx['build_result'](aborted=bool(bg_task.get('aborted')),
                                                runner_result=str(result or ''))
            return result

        bg_cmd_id = start_background_command(
            task=task,
            config=cfg,
            command=background_command,
            execute=_execute_explicit_background,
            credentials=fn_args.get('credentials'),
            tool_call_id=tc_id,
            cwd=str(fn_args.get('working_dir') or project_path or ''),
        )
        tool_content = background_command_result(cmd, bg_cmd_id, task=task)
        meta = {
            'toolName': 'code_exec', 'command': cmd,
            'output': tool_content, 'exitCode': 'background',
            'timedOut': False, 'backgrounded': True,
            'backgroundCommandId': bg_cmd_id,
            'badge': 'background',
        }
        _finalize_tool_round(task, rn, round_entry, [meta])
        return tc_id, tool_content, False
    cb = (None if task.get('_unattended')
          else _make_stdin_callback(task, rn, round_entry, cmd))
    from lib.tasks_pkg.tool_runtime import active_context_for_call
    runtime_context = active_context_for_call(
        task, round_num=rn, tool_call_id=tc_id, round_entry=round_entry)
    spawn_cb = _make_run_command_spawn_cb(task, rn, round_entry)
    progress_cb = _make_run_command_progress_cb(
        task, rn, round_entry, cmd, runtime_context=runtime_context,
        lifecycle=spawn_cb)
    grep_intercept_cb = _make_grep_intercept_cb(task, rn, round_entry)
    from lib.tasks_pkg.handlers._background_command import (
        is_background_command_result,
        run_with_steer_handoff,
    )

    def _detach_progress():
        detach = getattr(progress_cb, 'detach', None)
        if callable(detach):
            detach()

    tool_content = ''
    command_failed = True
    try:
        tool_content = run_with_steer_handoff(
            task=task,
            config=cfg,
            command=cmd,
            on_detach=_detach_progress,

            on_handoff=lambda command_id: round_entry.update(backgroundCommandId=command_id),
            round_num=rn,
            tool_call_id=tc_id,
            execute=lambda command_task: execute_standalone_command(
                fn_name, fn_args,
                stdin_callback=cb,
                on_chunk=progress_cb,
                on_spawn=spawn_cb,
                on_grep_intercept=grep_intercept_cb,
                runtime_context=runtime_context,
                task=command_task,
            ),
        )
        command_failed = False
    finally:
        # Cancel the live-start timer for short commands, or join an in-flight
        # running checkpoint before the terminal round is emitted.
        spawn_cb.finish()
        # Flush any buffered tail that didn't reach the coalescing threshold.
        try:
            progress_cb.flush()
        except Exception as e:
            logger.debug('[code_exec] progress flush failed: %s', e)
        tool_content = finalize_command_output(
            task, round_entry, progress_cb, tool_content,
            runtime_context=runtime_context, command=cmd,
            tool_call_id=tc_id, command_failed=command_failed)
    backgrounded = is_background_command_result(tool_content)
    parsed_term = _rust_bridge.call(
        'handlers.parse_code_exec_terminal',
        {
            'cmd': cmd,
            'tool_content': str(tool_content or ''),
            'backgrounded': bool(backgrounded),
        },
        sanitize=True,
    )
    exit_code = parsed_term['exitCode']
    timed_out = bool(parsed_term['timedOut'])
    interrupted = bool(parsed_term['interrupted'])
    not_run = bool(parsed_term['notRun'])
    output_text = parsed_term['outputText']
    if not_run:
        from lib.project_mod.command_log import command_log_fields
        from lib.tools.meta import _classify_not_run_badge
        reason = (tool_content or '').strip()
        # The reason is the tool result, which opens with the command's echo.
        logger.warning('[code_exec] command not run (refused/blocked/error) badge=%s %s',
                       _classify_not_run_badge(reason),
                       command_log_fields(cmd, task=task, tool_call_id=tc_id))
        meta = {
            'toolName': 'code_exec', 'command': cmd,
            'output': reason, 'reason': reason,
            'exitCode': 'not-run', 'notRun': True, 'timedOut': False,
            'badge': _classify_not_run_badge(reason),
        }
    elif backgrounded:
        meta = {
            'toolName': 'code_exec', 'command': cmd,
            'output': output_text, 'exitCode': 'background',
            'timedOut': False, 'backgrounded': True,
            'badge': 'background',
        }
    else:
        meta = {
            'toolName': 'code_exec', 'command': cmd, 'output': output_text,
            'exitCode': 'timeout' if timed_out else exit_code, 'timedOut': timed_out,
        }
        if interrupted:
            meta['interrupted'] = True
            meta['badge'] = 'interrupted'
    if round_entry.get('backgroundCommandId'):
        meta['backgroundCommandId'] = round_entry['backgroundCommandId']
    if round_entry.get('grepSearchIntercepted'):
        meta['grepSearchIntercepted'] = True
    _finalize_tool_round(task, rn, round_entry, [meta])
    return tc_id, tool_content, False


@tool_registry.handler('check_background_command', category='code',
                       description='Read background command status; wait_s blocks until completion')
def _handle_check_background(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path, project_enabled, all_tools=None):
    """Read status/result of a background command, optionally blocking."""
    from lib.tasks_pkg.background_commands import (
        WAIT_BACKGROUND_COMMAND_MAX_S, check_background_command,
        list_background_commands)
    command_id = fn_args.get('command_id', '')
    if not command_id:
        tool_content = 'Error: command_id is required.'
        meta = _build_simple_meta(
            fn_name, tool_content, source='BackgroundCommand',
            title='Missing command_id', snippet='No command_id provided',
            badge='error',
        )
        _finalize_tool_round(task, rn, round_entry, [meta])
        return tc_id, tool_content, False

    try:
        wait_s = max(0.0, float(fn_args.get('wait_s') or 0))
    except (TypeError, ValueError):
        wait_s = 0.0
    info = check_background_command(
        command_id, user_id=task.get('_userId'), wait_s=wait_s)
    live = list_background_commands(user_id=task.get('_userId')) if info is None else []
    cap_advice = ''
    if info is not None and info.get('status') == 'completed':
        from lib.tasks_pkg.background_commands import note_run_result_seen
        note_run_result_seen(command_id, task_id=str(task.get('id') or ''))
    elif info is not None and wait_s:
        from lib.tasks_pkg.conversation_delivery import polled_command_delivery
        from lib.tools.background_guidance import background_wait_cap_advice
        cap_advice = background_wait_cap_advice(
            command_id, delivery=polled_command_delivery(task, info))
    res = _rust_bridge.call(
        'handlers.format_check_background_result',
        {'command_id': command_id, 'info': info, 'live_commands': live,
         'wait_s': wait_s, 'wait_cap_s': float(WAIT_BACKGROUND_COMMAND_MAX_S),
         'cap_advice': cap_advice},
        sanitize=True)
    meta = _build_simple_meta(
        fn_name, res['tool_content'], source='BackgroundCommand',
        title=res['title'], snippet=res['snippet'], badge=res['badge'],
        extra=res.get('extra'))
    _finalize_tool_round(task, rn, round_entry, [meta])
    return tc_id, res['tool_content'], False


@tool_registry.handler('kill_background_command', category='code',
                       description='Kill a running background command')
def _handle_kill_background(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path, project_enabled, all_tools=None):
    """Kill a running background command."""
    from lib.tasks_pkg.background_commands import kill_background_command
    command_id = fn_args.get('command_id', '')
    if not command_id:
        tool_content = 'Error: command_id is required.'
        meta = _build_simple_meta(
            fn_name, tool_content, source='BackgroundCommand',
            title='Missing command_id', snippet='No command_id provided',
            badge='error',
        )
        _finalize_tool_round(task, rn, round_entry, [meta])
        return tc_id, tool_content, False

    killed = kill_background_command(command_id, user_id=task.get('_userId'))
    if killed:
        tool_content = f'Background command {command_id} kill signalled.'
        badge = 'killed'
    else:
        tool_content = (
            f'Background command {command_id} not found or already finished.'
        )
        badge = 'error'

    meta = _build_simple_meta(
        fn_name, tool_content, source='BackgroundCommand',
        title=command_id,
        snippet=tool_content[:200],
        badge=badge,
    )
    _finalize_tool_round(task, rn, round_entry, [meta])
    return tc_id, tool_content, False
