"""Thin Python boundary glue to the Rust ``tofu-agent-runtime`` stdio service.

Ownership boundary (owner decision 2026-11-30, ``docs/AGENT_RUNTIME_UNIFICATION.md``):
- Rust (``packages/tofu-agent-runtime``) owns the runtime contracts, ACP/Codex
  protocol adapters, capability/purpose enforcement, context handoff projection,
  model selection, and live turn cancellation.
- This module is strictly thin glue at the already-declared ``lib/tasks_pkg/``
  task-execution boundary: it frames JSON-line requests to the compiled Rust
  ``tofu-agent-runtime`` binary and projects streamed ``RuntimeEvent`` frames
  into Tofu's existing task event stream and Turn settlement path.
"""

from __future__ import annotations

import atexit
from collections.abc import Mapping
from contextlib import nullcontext
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import threading
import time
from typing import Any

from lib.agent_core.events import EventType, Phase, build_event, emit_phase
from lib.error_envelope import make_envelope
from lib.log import get_logger, task_log_tag
from lib.project_mod.process_group import escaped_descendant_groups, retire_process_group
from lib.tasks_pkg.manager import append_event

logger = get_logger(__name__)

_ALLOWED_RUNTIMES = frozenset({
    ('acp', 'antigravity'),
})
_HANDOFF_MAX_PRIOR_TURNS = 12
_HANDOFF_MAX_TURN_CHARS = 2000
_HANDOFF_MAX_TOTAL_CHARS = 12000


_ENVELOPE_KIND_MAP: dict[str, tuple[str, str, bool]] = {
    'antigravity_login_required': ('oauth_reauth', 'warning', False),
    'external_runtime_unavailable': ('upstream_error', 'warning', True),
    'external_runtime_protocol_error': ('upstream_error', 'warning', True),
    'external_runtime_turn_failed': ('upstream_error', 'warning', True),
    'external_runtime_interactive_only': ('task_start_failed', 'warning', False),
    'external_runtime_not_connected': ('task_start_failed', 'warning', False),
    'antigravity_cli_missing': ('task_start_failed', 'warning', False),
    'external_runtime_model_required': ('task_start_failed', 'warning', False),
    'external_runtime_empty_prompt': ('task_start_failed', 'warning', False),
    'external_runtime_unsupported': ('task_start_failed', 'error', False),
    'external_runtime_invalid': ('task_start_failed', 'error', False),
    'external_runtime_binary_missing': ('task_start_failed', 'error', False),
}


class ExternalRuntimeError(RuntimeError):
    """Typed failure at the external-runtime boundary with actionable user copy."""

    def __init__(self, kind: str, detail: str, *, hint: str = ''):
        super().__init__(detail)
        self.kind = kind
        self.detail = detail
        self.hint = hint

    def to_envelope(self, *, model: str = '', context: str = 'external-runtime') -> dict[str, Any]:
        envelope_kind, severity, retryable = _ENVELOPE_KIND_MAP.get(
            self.kind, ('task_start_failed', 'error', False),
        )
        return make_envelope(
            envelope_kind,
            detail=self.detail,
            model=model,
            context=context,
            source='tofu-agent-runtime',
            severity=severity,
            retryable=retryable,
            hint=self.hint,
            extensions={'externalRuntimeErrorKind': self.kind},
        )


def parse_external_runtime(config: Mapping[str, Any] | None) -> dict[str, str] | None:
    """Return normalized ``{runtime, subscription}`` when config selects an external CLI runtime."""
    if not isinstance(config, Mapping):
        return None
    raw = config.get('externalRuntime')
    if not isinstance(raw, Mapping):
        return None
    runtime = str(raw.get('runtime') or '').strip()
    subscription = str(raw.get('subscription') or '').strip()
    if (runtime, subscription) not in _ALLOWED_RUNTIMES:
        return None
    return {'runtime': runtime, 'subscription': subscription}


def validate_external_runtime_task(
    config: Mapping[str, Any],
    *,
    principal,
    conv_id: str = '',
    model_routing_repository=None,
    is_child: bool = False,
    transient: bool = False,
) -> dict[str, str]:
    """Fail closed before creating or launching an external-runtime task."""
    spec = parse_external_runtime(config)
    if spec is None:
        raise ExternalRuntimeError(
            'external_runtime_invalid',
            'Unsupported external runtime selection.',
        )
    if (
        is_child
        or transient
        or config.get('autopilot')
        or config.get('flowDefinition')
        or config.get('flowBuiltin')
        or config.get('flowId')
        or config.get('activeFlow')
        or config.get('_coordinatorSource')
        or config.get('_projectDispatchAdmission')
        or config.get('_scheduledJob')
    ):
        raise ExternalRuntimeError(
            'external_runtime_interactive_only',
            'Antigravity (本机 CLI) 仅支持交互式普通对话，不支持后台任务、工作流、Goal Mode 或子代理。',
            hint=(
                '请切换为标准对话模式，或改选模型路由中的 API 模型以运行 Goal Mode / 工作流。\n'
                'Antigravity local CLI supports interactive standard chat turns only. '
                'Switch to Standard mode or choose an API-routed model for Goal Mode, flows, or workers.'
            ),
        )
    from lib.conversation_sync.execution_identity import (
        has_external_runtime_antigravity_admission,
    )
    from lib.oauth.antigravity import (
        antigravity_host_owner_supported,
        antigravity_owner_supported,
        has_verified_antigravity_binding,
    )

    # Durable conversation attempts deliberately strip raw HTTP API scopes
    # (executionScopes = []). Accept either a live admin principal (direct
    # callers) or a personal-host principal carrying the attempt-bound
    # `external_runtime.local_cli.antigravity` capability minted when an
    # admin request was accepted.
    live_admin = principal is not None and antigravity_owner_supported(principal)
    durable_grant = (
        not live_admin
        and principal is not None
        and antigravity_host_owner_supported(principal)
        and has_external_runtime_antigravity_admission(config, principal, conv_id)
    )
    if not (live_admin or durable_grant):
        raise ExternalRuntimeError(
            'external_runtime_unsupported',
            '当前部署或账号不支持本机 Antigravity CLI 运行时。',
            hint=(
                '本机 Antigravity CLI 仅对私有个人部署的主账号开放。\n'
                'Local Antigravity CLI runtime is available only to the personal owner on a private host.'
            ),
        )
    if not has_verified_antigravity_binding(
        principal,
        repository=model_routing_repository,
        require_admin_scope=live_admin,
    ):
        raise ExternalRuntimeError(
            'external_runtime_not_connected',
            'Antigravity 订阅尚未连接或已断开，无法发送对话。',
            hint=(
                '请前往「设置 → 订阅登录 → Antigravity」完成连接与验证后重试。\n'
                'Open Settings → Subscription Login → Antigravity to connect and verify your local CLI.'
            ),
        )
    model = str(config.get('model') or '').strip()
    if not model:
        raise ExternalRuntimeError(
            'external_runtime_model_required',
            '未指定 Antigravity 模型 ID。',
            hint='请在输入框下方的模型选择器中重新选择一个 Antigravity 模型。',
        )
    return {
        'runtime': spec['runtime'],
        'subscription': spec['subscription'],
        'model': model,
    }


def resolve_agent_runtime_binary() -> Path:
    """Locate the compiled Rust ``tofu-agent-runtime`` binary."""
    override = (os.environ.get('TOFU_AGENT_RUNTIME_BIN') or '').strip()
    if override:
        candidate = Path(override)
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
        raise ExternalRuntimeError(
            'external_runtime_binary_missing',
            f'Configured TOFU_AGENT_RUNTIME_BIN is not executable: {override}',
        )
    repo_root = Path(__file__).resolve().parents[2]
    candidates = (
        repo_root / 'target' / 'release' / 'tofu-agent-runtime',
        repo_root / 'target' / 'debug' / 'tofu-agent-runtime',
        repo_root / 'packages' / 'tofu-agent-runtime' / 'target' / 'release' / 'tofu-agent-runtime',
        repo_root / 'packages' / 'tofu-agent-runtime' / 'target' / 'debug' / 'tofu-agent-runtime',
    )
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    raise ExternalRuntimeError(
        'external_runtime_binary_missing',
        '未找到已编译的 Rust 运行时程序 tofu-agent-runtime。',
        hint=(
            '请在仓库根目录执行 `cargo build --release -p tofu-agent-runtime` 后重试。\n'
            'Build the Rust runtime binary with `cargo build --release -p tofu-agent-runtime` and retry.'
        ),
    )


def _message_text(content: Any) -> str:
    if isinstance(content, str):
        return content.strip()
    if isinstance(content, list):
        parts: list[str] = []
        for block in content:
            if isinstance(block, dict) and block.get('type') == 'text':
                text = block.get('text')
                if isinstance(text, str) and text.strip():
                    parts.append(text.strip())
        return '\n'.join(parts).strip()
    return ''


def extract_turn_prompt_and_handoff(
    messages: list[dict[str, Any]],
) -> tuple[str, dict[str, Any] | None]:
    """Split Tofu messages into the current user prompt and a bounded prior-turn handoff."""
    last_user_idx = None
    for idx in range(len(messages) - 1, -1, -1):
        msg = messages[idx]
        if isinstance(msg, dict) and msg.get('role') == 'user':
            last_user_idx = idx
            break
    if last_user_idx is None:
        raise ExternalRuntimeError(
            'external_runtime_empty_prompt',
            '没有找到可发送给 Antigravity 的用户消息。',
        )
    prompt_text = _message_text(messages[last_user_idx].get('content'))
    if not prompt_text:
        raise ExternalRuntimeError(
            'external_runtime_empty_prompt',
            'Antigravity 当前仅支持发送非空文本消息。',
            hint='请输入文字说明后再发送。',
        )

    prior_lines: list[str] = []
    covered_ids: list[str] = []
    prior_messages = [
        msg for msg in messages[:last_user_idx]
        if isinstance(msg, dict) and msg.get('role') in {'user', 'assistant'}
    ]
    total_chars = 0
    for index, msg in enumerate(prior_messages[-_HANDOFF_MAX_PRIOR_TURNS:]):
        text = _message_text(msg.get('content'))
        if not text:
            continue
        if len(text) > _HANDOFF_MAX_TURN_CHARS:
            text = text[:_HANDOFF_MAX_TURN_CHARS] + '…'
        role = 'User' if msg.get('role') == 'user' else 'Assistant'
        line = f'{role}: {text}'
        if total_chars + len(line) > _HANDOFF_MAX_TOTAL_CHARS:
            break
        prior_lines.append(line)
        total_chars += len(line)
        turn_id = str(msg.get('_msgId') or f'msg-{index}')
        covered_ids.append(turn_id)

    if not prior_lines:
        return prompt_text, None
    handoff = {
        'objective': 'Continue the existing conversation using the prior turns below.',
        'completed': prior_lines,
        'covered_turn_ids': covered_ids,
    }
    return prompt_text, handoff


def _map_runtime_error(kind: str, message: str) -> ExternalRuntimeError:
    if kind in {'runtime_auth_required', 'antigravity_login_required', 'login_required'}:
        return ExternalRuntimeError(
            'antigravity_login_required',
            'Antigravity 本机登录已失效或未完成认证。',
            hint=(
                '请前往「设置 → 订阅登录 → Antigravity」重新连接，或在宿主机运行 `agy acp --login` 后重试。\n'
                'Reconnect Antigravity in Settings → Subscription Login, or run `agy acp --login` on the host.'
            ),
        )
    if kind in {'antigravity_cli_missing', 'missing_cli'}:
        return ExternalRuntimeError(
            'antigravity_cli_missing',
            '宿主机未检测到 Antigravity CLI (`agy`)。',
            hint=(
                '请前往「设置 → 订阅登录 → Antigravity」安装官方 CLI 后重试。\n'
                'Install the official Antigravity CLI in Settings → Subscription Login and retry.'
            ),
        )
    if kind == 'runtime_unsupported':
        return ExternalRuntimeError(
            'external_runtime_unsupported',
            f'Antigravity 运行时不支持当前操作：{message or kind}',
        )
    return ExternalRuntimeError(
        'external_runtime_unavailable',
        f'Antigravity 运行时调用失败（{kind or "unavailable"}）'
        + (f'：{message}' if message else ''),
        hint=(
            '请检查本机 `agy` 状态或稍后重试。\n'
            'Check local `agy` CLI health in Settings → Subscription Login and retry.'
        ),
    )


class _LiveRuntimeSession:
    """Per-conversation handle owning one Rust ``tofu-agent-runtime`` child."""

    def __init__(self, key: tuple[int, str]):
        self.key = key
        self.lock = threading.Lock()
        self._write_lock = threading.Lock()
        self._process: subprocess.Popen[str] | None = None
        self._temp_dir: TemporaryDirectory[str] | None = None
        self._workspace_key: str | None = None
        self._effective_workspace: str = ''
        self._runtime_instance_id: str = f'antigravity-{key[0]}-{key[1][:16] or "conv"}'
        self._session: dict[str, Any] | None = None
        self._req_id = 0

    def _next_id(self) -> int:
        self._req_id += 1
        return self._req_id

    def _write_json(self, payload: dict[str, Any]) -> None:
        proc = self._process
        if proc is None or proc.stdin is None or proc.poll() is not None:
            raise ExternalRuntimeError(
                'external_runtime_unavailable',
                'Antigravity 运行时进程已提前退出。',
            )
        line = json.dumps(payload, ensure_ascii=False) + '\n'
        with self._write_lock:
            proc.stdin.write(line)
            proc.stdin.flush()

    def _read_response(self, expected_id: int) -> dict[str, Any]:
        proc = self._process
        if proc is None or proc.stdout is None:
            raise ExternalRuntimeError(
                'external_runtime_unavailable',
                'Antigravity 运行时连接不可用。',
            )
        while True:
            line = proc.stdout.readline()
            if not line:
                raise ExternalRuntimeError(
                    'external_runtime_unavailable',
                    'Antigravity 运行时在返回结果前关闭了连接。',
                )
            line = line.strip()
            if not line:
                continue
            try:
                frame = json.loads(line)
            except ValueError as exc:
                raise ExternalRuntimeError(
                    'external_runtime_protocol_error',
                    'Antigravity 运行时返回了无效的 JSON 帧。',
                ) from exc
            if not isinstance(frame, dict):
                continue
            if frame.get('id') == expected_id:
                return frame

    def close(self) -> None:
        proc = self._process
        self._process = None
        if proc is not None:
            try:
                if proc.poll() is None and proc.stdin is not None:
                    with self._write_lock:
                        proc.stdin.write(json.dumps({
                            'id': self._next_id(),
                            'method': 'shutdown',
                            'params': {},
                        }) + '\n')
                        proc.stdin.flush()
                    try:
                        proc.wait(timeout=2.0)
                    except subprocess.TimeoutExpired:
                        pass
            except OSError:
                pass
            try:
                if proc.poll() is None:
                    retire_process_group(
                        proc.pid,
                        leader_alive=lambda: proc.poll() is None,
                        escaped_groups=escaped_descendant_groups(proc.pid, proc.pid),
                    )
            except Exception:
                try:
                    proc.kill()
                except OSError:
                    pass
            for pipe in (proc.stdin, proc.stdout):
                if pipe is not None:
                    try:
                        pipe.close()
                    except OSError:
                        pass
            try:
                proc.wait(timeout=1.0)
            except Exception:
                pass
        if self._temp_dir is not None:
            try:
                self._temp_dir.cleanup()
            except OSError:
                pass
            self._temp_dir = None

    def ensure_ready(
        self,
        *,
        owner_user_id: int,
        conv_id: str,
        workspace_path: str,
        system_prompt: str,
        handoff: dict[str, Any] | None,
        binary: Path,
        executable: str = '',
        binding_options: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        resolved_project = (
            os.path.realpath(workspace_path)
            if workspace_path and os.path.isdir(workspace_path)
            else ''
        )
        desired_key = f'dir:{resolved_project}' if resolved_project else 'scratch'
        if (
            self._process is not None
            and self._process.poll() is None
            and self._session is not None
            and self._workspace_key == desired_key
        ):
            return self._session

        previous_session = (
            self._session
            if (self._workspace_key == desired_key and resolved_project)
            else None
        )
        self.close()

        if resolved_project:
            effective_workspace = resolved_project
        else:
            self._temp_dir = TemporaryDirectory(prefix='tofu-acp-workspace-')
            effective_workspace = self._temp_dir.name
        self._workspace_key = desired_key
        self._effective_workspace = effective_workspace

        try:
            self._process = subprocess.Popen(
                [str(binary)],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
                encoding='utf-8',
                bufsize=1,
                start_new_session=True,
            )
        except OSError as exc:
            self.close()
            raise ExternalRuntimeError(
                'external_runtime_unavailable',
                f'无法启动 tofu-agent-runtime：{exc}',
            ) from exc

        binding = {
            'runtime_instance_id': self._runtime_instance_id,
            'driver': 'acp',
            'environment_id': 'local',
            'executable': executable,
            'cwd': effective_workspace,
            'options': dict(binding_options or {}),
        }
        try:
            probe_id = self._next_id()
            self._write_json({
                'id': probe_id,
                'method': 'probe',
                'params': {'binding': binding},
            })
            probe_resp = self._read_response(probe_id)
            if 'error' in probe_resp:
                err = probe_resp['error'] or {}
                raise _map_runtime_error(
                    str(err.get('kind') or ''),
                    str(err.get('message') or ''),
                )
            probe = probe_resp.get('result') or {}
            state = str(probe.get('state') or '')
            if state != 'ready':
                raise _map_runtime_error(
                    str(probe.get('issue') or state),
                    '',
                )

            if previous_session is not None:
                resume_id = self._next_id()
                self._write_json({
                    'id': resume_id,
                    'method': 'resume',
                    'params': {
                        'runtime_instance_id': self._runtime_instance_id,
                        'session': previous_session,
                    },
                })
                resume_resp = self._read_response(resume_id)
                resumed = (resume_resp.get('result') or {}).get('session')
                if 'error' not in resume_resp and isinstance(resumed, dict):
                    self._session = resumed
                    return self._session

            open_params: dict[str, Any] = {
                'runtime_instance_id': self._runtime_instance_id,
                'conversation_id': conv_id or 'chat',
                'owner_id': str(owner_user_id),
                'workspace': effective_workspace,
            }
            if system_prompt.strip():
                open_params['system_prompt'] = system_prompt.strip()
            if handoff is not None:
                open_params['handoff'] = handoff
            open_id = self._next_id()
            self._write_json({
                'id': open_id,
                'method': 'open',
                'params': open_params,
            })
            open_resp = self._read_response(open_id)
            if 'error' in open_resp:
                err = open_resp['error'] or {}
                raise _map_runtime_error(
                    str(err.get('kind') or ''),
                    str(err.get('message') or ''),
                )
            opened = (open_resp.get('result') or {}).get('session')
            if not isinstance(opened, dict):
                raise ExternalRuntimeError(
                    'external_runtime_protocol_error',
                    'Antigravity 运行时未能创建会话。',
                )
            self._session = opened
            return self._session
        except Exception:
            self.close()
            raise

    def run_turn(
        self,
        *,
        task: dict[str, Any],
        prompt_text: str,
        model: str,
        on_delta,
        on_reasoning,
        on_tool_call,
    ) -> dict[str, Any]:
        assert self._session is not None
        req_id = self._next_id()
        self._write_json({
            'id': req_id,
            'method': 'run_turn',
            'params': {
                'runtime_instance_id': self._runtime_instance_id,
                'session': self._session,
                'purpose': 'agent_turn',
                'owner_id': str(task.get('_userId') or 'local'),
                'conversation_id': str(task.get('convId') or 'chat'),
                'request': {
                    'text': prompt_text,
                    'model': model,
                    'approval_policy': 'never',
                },
            },
        })

        stop_watch = threading.Event()
        cancel_sent = threading.Event()

        def _is_aborted() -> bool:
            if task.get('aborted'):
                return True
            abort_ev = task.get('abort_event')
            if abort_ev is not None and abort_ev.is_set():
                return True
            check = task.get('_invocationAbortCheck')
            if callable(check) and check():
                return True
            return False

        def _watch_cancel() -> None:
            while not stop_watch.is_set():
                if _is_aborted():
                    cancel_sent.set()
                    try:
                        self._write_json({
                            'id': self._next_id(),
                            'method': 'request_cancel',
                            'params': {
                                'runtime_instance_id': self._runtime_instance_id,
                            },
                        })
                    except Exception:
                        pass
                    return
                stop_watch.wait(0.05)

        watcher = threading.Thread(
            target=_watch_cancel,
            name=f'acp-cancel-{task_log_tag(task.get("id", ""))}',
            daemon=True,
        )
        watcher.start()
        try:
            proc = self._process
            assert proc is not None and proc.stdout is not None
            while True:
                line = proc.stdout.readline()
                if not line:
                    self.close()
                    raise ExternalRuntimeError(
                        'external_runtime_unavailable',
                        'Antigravity 运行时在生成回复期间断开连接。',
                    )
                line = line.strip()
                if not line:
                    continue
                try:
                    frame = json.loads(line)
                except ValueError as exc:
                    self.close()
                    raise ExternalRuntimeError(
                        'external_runtime_protocol_error',
                        'Antigravity 运行时输出了无效的事件帧。',
                    ) from exc
                if not isinstance(frame, dict):
                    continue
                if 'event' in frame:
                    event = frame.get('event')
                    if not isinstance(event, dict):
                        continue
                    kind = event.get('kind')
                    payload = event.get('payload') or {}
                    if kind == 'item.agent_message.delta':
                        chunk = payload.get('text')
                        if isinstance(chunk, str) and chunk:
                            on_delta(chunk)
                    elif kind == 'item.reasoning':
                        chunk = payload.get('text')
                        if isinstance(chunk, str) and chunk:
                            on_reasoning(chunk)
                    elif kind == 'item.tool_call':
                        on_tool_call(payload)
                    continue
                if frame.get('id') == req_id:
                    if 'error' in frame:
                        err = frame['error'] or {}
                        kind = str(err.get('kind') or '')
                        if kind in {'runtime_auth_required', 'runtime_unavailable', 'runtime_protocol_error'}:
                            self.close()
                        raise _map_runtime_error(kind, str(err.get('message') or ''))
                    result = frame.get('result')
                    if not isinstance(result, dict):
                        raise ExternalRuntimeError(
                            'external_runtime_protocol_error',
                            'Antigravity 运行时返回了空的回合结果。',
                        )
                    if isinstance(result.get('session'), dict):
                        self._session = result['session']
                    return result
        finally:
            stop_watch.set()
            watcher.join(timeout=1.0)


_SESSIONS_LOCK = threading.Lock()
_SESSIONS: dict[tuple[int, str], _LiveRuntimeSession] = {}


def _get_session_entry(owner_user_id: int, conv_id: str) -> _LiveRuntimeSession:
    key = (int(owner_user_id), str(conv_id or ''))
    with _SESSIONS_LOCK:
        entry = _SESSIONS.get(key)
        if entry is None:
            entry = _LiveRuntimeSession(key)
            _SESSIONS[key] = entry
        return entry


def close_all_external_runtime_sessions() -> None:
    """Shutdown and reap every cached external-runtime process."""
    with _SESSIONS_LOCK:
        entries = list(_SESSIONS.values())
        _SESSIONS.clear()
    for entry in entries:
        try:
            with entry.lock:
                entry.close()
        except Exception:
            logger.debug('[ExternalRuntime] failed to close session %s', entry.key, exc_info=True)


atexit.register(close_all_external_runtime_sessions)


def _append_task_channel(task: dict[str, Any], channel: str, text: str) -> None:
    if not text:
        return
    with task.get('content_lock') or nullcontext():
        task[channel] = (task.get(channel) or '') + text
    append_event(task, build_event(EventType.DELTA, **{channel: text}))


def run_external_runtime_turn(
    *,
    task: dict[str, Any],
    rs: Any,
    messages: list[dict[str, Any]],
    cfg: dict[str, Any],
    model: str,
    project_path: str,
    project_enabled: bool,
    tid: str,
    executable: str = '',
    binding_options: dict[str, Any] | None = None,
) -> int:
    """Execute one interactive chat turn via the Rust ``tofu-agent-runtime`` service."""
    spec = task.get('_externalRuntime')
    if not isinstance(spec, dict) or spec.get('subscription') != 'antigravity':
        raise ExternalRuntimeError(
            'external_runtime_invalid',
            'Task lacks a verified external runtime binding.',
        )
    owner_user_id = int(task.get('_userId') or 0)
    conv_id = str(task.get('convId') or '')
    selected_model = str(spec.get('model') or model or '').strip()
    if selected_model:
        task['model'] = selected_model
        rs.model = selected_model

    prompt_text, handoff = extract_turn_prompt_and_handoff(messages)
    binary = resolve_agent_runtime_binary()
    system_prompt = str(cfg.get('systemPrompt') or '').strip()
    workspace = project_path if project_enabled and project_path else ''

    append_event(task, build_event(EventType.ROUND_START, roundNum=0))
    emit_phase(task, Phase.LLM_THINKING, detail=f'Antigravity · {selected_model}')

    entry = _get_session_entry(owner_user_id, conv_id)
    with entry.lock:
        if task.get('aborted'):
            rs.last_finish_reason = 'aborted'
            rs.exit_reason = 'user_abort'
            return 0
        entry.ensure_ready(
            owner_user_id=owner_user_id,
            conv_id=conv_id,
            workspace_path=workspace,
            system_prompt=system_prompt,
            handoff=handoff,
            binary=binary,
            executable=executable,
            binding_options=binding_options,
        )

        def _on_delta(chunk: str) -> None:
            _append_task_channel(task, 'content', chunk)

        def _on_reasoning(chunk: str) -> None:
            _append_task_channel(task, 'thinking', chunk)

        def _on_tool_call(payload: dict[str, Any]) -> None:
            title = str(payload.get('title') or '').strip()
            status = str(payload.get('status') or '').strip()
            detail = f'Antigravity · {title}' if title else 'Antigravity · 运行工具'
            if status:
                detail = f'{detail} ({status})'
            emit_phase(task, Phase.WORKING, detail=detail)

        t0 = time.monotonic()
        result = entry.run_turn(
            task=task,
            prompt_text=prompt_text,
            model=selected_model,
            on_delta=_on_delta,
            on_reasoning=_on_reasoning,
            on_tool_call=_on_tool_call,
        )
        logger.debug(
            '[Task %s] External runtime turn settled status=%s model=%s elapsed=%.2fs',
            tid, result.get('status'), selected_model, time.monotonic() - t0,
        )

    status = str(result.get('status') or '')
    if status == 'cancelled' or task.get('aborted'):
        task['aborted'] = True
        content = task.get('content') or ''
        thinking = task.get('thinking') or ''
        rs.assistant_msg = {
            'role': 'assistant',
            'content': content,
            **({'reasoning_content': thinking} if thinking else {}),
        }
        rs.last_finish_reason = 'aborted'
        rs.exit_reason = 'user_abort'
        return 0

    if status != 'completed':
        err_msg = str(result.get('error') or f'status={status or "unknown"}')
        raise ExternalRuntimeError(
            'external_runtime_turn_failed',
            f'Antigravity 未能完成本轮回复：{err_msg}',
            hint='可重新发送或切换到其他模型。',
        )

    final_text = result.get('text')
    if isinstance(final_text, str) and final_text and not (task.get('content') or ''):
        _append_task_channel(task, 'content', final_text)

    content = task.get('content') or ''
    thinking = task.get('thinking') or ''
    rs.assistant_msg = {
        'role': 'assistant',
        'content': content,
        **({'reasoning_content': thinking} if thinking else {}),
    }
    rs.last_finish_reason = 'stop'
    rs.exit_reason = 'end_turn'
    return 0
