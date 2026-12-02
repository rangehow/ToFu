"""Command-line entry point for the standalone Tofu agent runtime (Rust-backed helpers)."""

from __future__ import annotations

import argparse
import asyncio
import json
import os
from pathlib import Path
import sys

from lib.agent_core.run_contract import THINKING_DEPTHS, resolve_tool_selection
from lib.billing import _rust_bridge
from lib.trajectory import AVAILABLE_FORMATS
from tofu_agent.models import AgentConfigurationError, AgentTimeoutError, ModelRoutingConfig
from tofu_agent.provider_setup import ModelRoutingSetupService
from tofu_agent.provider_store import ModelRoutingSettingsStore, ModelRoutingStoreError
from tofu_agent.runtime import AgentRuntime

_PROXY_ENV_KEYS = ('http_proxy', 'https_proxy', 'HTTP_PROXY', 'HTTPS_PROXY')


def _run_timeout(value: str) -> float | None:
    try:
        return _rust_bridge.call('agent_cli_parse_timeout', {'value': value}, sanitize=True)
    except ValueError as exc:
        raise argparse.ArgumentTypeError(str(exc)) from exc


def _load_dotenv(path: str) -> None:
    try:
        from tofu_dotenv import load_dotenv_file
        load_dotenv_file(Path(path))
    except ImportError:
        pass


def _model_routing_from_args(args) -> ModelRoutingConfig | None:
    if args.model_routing_json and args.model_routing_file:
        raise AgentConfigurationError('pass only one of --model-routing-json and --model-routing-file')
    raw = str(args.model_routing_json or '').strip()
    if args.model_routing_file:
        try:
            raw = Path(args.model_routing_file).read_text(encoding='utf-8')
        except OSError as exc:
            raise AgentConfigurationError('model-routing file could not be read') from exc
    if not raw:
        return ModelRoutingConfig.from_env()
    try:
        return ModelRoutingConfig.from_mapping(json.loads(raw))
    except json.JSONDecodeError as exc:
        raise AgentConfigurationError('model-routing input must be valid JSON') from exc


def _add_runtime_arguments(parser: argparse.ArgumentParser) -> None:
    parser.add_argument('--harness-profile', choices=('auto', 'off', 'longcat_flash'), default='auto')
    parser.add_argument('--model-routing-json', default='')
    parser.add_argument('--model-routing-file', default=os.environ.get('TOFU_AGENT_MODEL_ROUTING_FILE', ''))
    parser.add_argument('--engine', choices=('python', 'rust'), default='python')
    parser.add_argument('--native-archive', default='')
    parser.add_argument('--native-profile', default='')
    parser.add_argument('--native-shutdown-timeout', type=float, default=5.0)
    parser.add_argument('--max-inflight', type=int, default=None)


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog='tofu-agent')
    parser.add_argument('--env-file', default=os.environ.get('TOFU_AGENT_ENV_FILE', '.env'))
    sub = parser.add_subparsers(dest='command', required=True)
    sp = sub.add_parser('serve')
    _add_runtime_arguments(sp)
    sp.add_argument('--host', default=os.environ.get('TOFU_AGENT_HOST', '127.0.0.1'))
    sp.add_argument('--port', type=int, default=int(os.environ.get('TOFU_AGENT_PORT', '15001')))
    sp.add_argument('--token', default=os.environ.get('TOFU_AGENT_TOKEN', ''))
    sp.add_argument('--allow-unauthenticated', action='store_true')
    sp.add_argument('--log-level', default=os.environ.get('TOFU_AGENT_LOG_LEVEL', 'info'))
    sp.add_argument('--no-setup', action='store_false', dest='setup_enabled', default=str(os.environ.get('TOFU_AGENT_SETUP_ENABLED', '1')).strip().lower() not in {'0', 'false', 'no', 'off'})
    _add_runtime_arguments(sub.add_parser('doctor'))
    rp = sub.add_parser('run')
    _add_runtime_arguments(rp)
    rp.add_argument('--task', default=os.environ.get('TOFU_AGENT_RUN_TASK', ''))
    rp.add_argument('--task-file', default=os.environ.get('TOFU_AGENT_RUN_TASK_FILE', ''))
    rp.add_argument('--cwd', default=os.environ.get('TOFU_AGENT_RUN_CWD', ''))
    rp.add_argument('--timeout-s', type=_run_timeout, default=os.environ.get('TOFU_AGENT_RUN_TIMEOUT', 'none'))
    rp.add_argument('--tools', default=os.environ.get('TOFU_AGENT_RUN_TOOLS', '*'))
    rp.add_argument('--tool-specs', default='')
    rp.add_argument('--thinking', choices=sorted(THINKING_DEPTHS), default=os.environ.get('TOFU_AGENT_RUN_THINKING') or None)
    rp.add_argument('--delegate-mode', action='store_true', default=os.environ.get('TOFU_AGENT_RUN_DELEGATE_MODE', '').strip().lower() in ('1', 'true', 'yes'))
    rp.add_argument('--trajectory', default=os.environ.get('TOFU_AGENT_RUN_TRAJECTORY', 'atif'), choices=['', *AVAILABLE_FORMATS])
    rp.add_argument('--output', default=os.environ.get('TOFU_AGENT_RUN_OUTPUT', ''))
    return parser


def _is_loopback_host(host: str) -> bool:
    from tofu_agent.server import _is_loopback
    return _is_loopback(host)


def _no_proxy_entry_matches(entry: str, host: str) -> bool:
    return bool(_rust_bridge.call('agent_cli_no_proxy_entry_matches', {'entry': entry, 'host': host}, strict=True))


def _self_heal_no_proxy(access) -> None:
    if access is None or not any(os.environ.get(k) for k in _PROXY_ENV_KEYS):
        return
    patch = _rust_bridge.call('agent_cli_compute_no_proxy_patch', {'document': access.document, 'no_proxy': os.environ.get('no_proxy', ''), 'NO_PROXY': os.environ.get('NO_PROXY', '')}, sanitize=True)
    if not patch.get('changed'):
        return
    os.environ['no_proxy'], os.environ['NO_PROXY'] = patch['no_proxy'], patch['NO_PROXY']
    print('[no_proxy] auto-appended %s: proxy vars are set and would intercept the model base_url' % patch['suffix'], file=sys.stderr)


def _runtime_and_setup(args, *, native_execution=None, remote_principal: bool = True) -> tuple[AgentRuntime, ModelRoutingSetupService]:
    store, access = ModelRoutingSettingsStore(), _model_routing_from_args(args)
    source = 'arguments' if (args.model_routing_json or args.model_routing_file) else ('environment' if access is not None else 'none')
    load_error = ''
    if access is None:
        try:
            access = store.load()
        except ModelRoutingStoreError as exc:
            load_error = str(exc)
        if access is not None:
            source = 'saved'
    _self_heal_no_proxy(access)
    runtime = AgentRuntime.local(
        model_routing=access, model_routing_source=source, max_inflight=args.max_inflight,
        harness_profile=getattr(args, 'harness_profile', 'auto'), remote_principal=remote_principal,
        **({'native_execution': native_execution} if native_execution is not None else {}),
    )
    return runtime, ModelRoutingSetupService(runtime, store, source=source, editable=source in {'none', 'saved'}, load_error=load_error)


def _runtime(args) -> AgentRuntime:
    return _runtime_and_setup(args, remote_principal=False)[0]


def _run_task(args) -> int:
    if getattr(args, 'engine', 'python') == 'rust':
        return asyncio.run(_run_native_task(args))
    task_text, config = _prepare_run(args)
    runtime, execution = _runtime(args), None
    try:
        execution = runtime.start([{'role': 'user', 'content': task_text}], config=config, trajectory=args.trajectory or None, timeout_s=args.timeout_s)
        result = execution.result()
    except AgentTimeoutError:
        try:
            runtime.close(abort=True)
        except AgentTimeoutError:
            pass
        _emit(_timeout_document(args, execution), args.output)
        print(f'run failed: kind=timeout message=run exceeded {args.timeout_s}s', file=sys.stderr)
        return 3
    finally:
        runtime.close(abort=False)
    return _project_run_result(result, args)


def _timeout_document(args, execution) -> dict:
    base = _run_document(execution.result()) if (execution is not None and execution.done) else {}
    return _rust_bridge.call('agent_cli_timeout_document', {'base_document': base, 'timeout_s': args.timeout_s}, sanitize=True)


def _prepare_run(args):
    task_text = (Path(args.task_file).read_text(encoding='utf-8') if args.task_file else '') or args.task
    if not task_text.strip():
        task_text = args.task
    if not task_text.strip():
        raise AgentConfigurationError('no task given; pass --task or --task-file')
    os.environ.setdefault('TOFU_DISABLE_CONFIGURED_SLOTS', '1')
    config = _rust_bridge.call('agent_cli_prepare_run_config', {
        'project': args.cwd or os.getcwd(), 'tools': args.tools, 'tool_specs': getattr(args, 'tool_specs', ''),
        'thinking': getattr(args, 'thinking', None), 'native_exposure': os.environ.get('TOFU_AGENT_RUN_NATIVE_EXPOSURE', 'full'),
        'delegate_mode': bool(getattr(args, 'delegate_mode', False)),
    }, strict=True)
    resolve_tool_selection(config['tools'])
    return task_text, config


def _run_document(result) -> dict:
    return _rust_bridge.call('agent_cli_run_document', {
        'ok': result.ok, 'id': result.id, 'task_id': result.task_id, 'model': result.model,
        'status': result.status, 'finish_reason': result.finish_reason, 'content': result.content,
        'thinking': result.thinking, 'usage': dict(result.usage), 'n_tool_rounds': result.n_tool_rounds,
        'error': result.error, 'provider_id': result.provider_id, 'raw': dict(result.raw),
        'trajectory_format': result.trajectory_format, 'trajectory': result.trajectory,
    }, sanitize=True)


def _project_run_result(result, args):
    _emit(_run_document(result), args.output)
    code = int(_rust_bridge.call('agent_cli_exit_code', {'ok': result.ok, 'status': result.status, 'error': result.error}, sanitize=True))
    if code != 0:
        _report_failure(result)
    return code


async def _run_native_task(args) -> int:
    from tofu_agent.native_runtime import owned_native_agent_configuration
    task_text, config = _prepare_run(args)
    async with owned_native_agent_configuration(archive=args.native_archive, configuration=_native_profile(args), working_directory=config['project'], environ=dict(os.environ), shutdown_seconds=args.native_shutdown_timeout) as native:
        runtime, _ = _runtime_and_setup(args, native_execution=native, remote_principal=False)
        execution = None
        try:
            execution = runtime.start([{'role': 'user', 'content': task_text}], config=config, trajectory=args.trajectory or None, timeout_s=args.timeout_s)
            result = await execution.result_async()
        except AgentTimeoutError:
            try:
                await runtime.close_async(abort=True)
            except AgentTimeoutError:
                pass
            _emit(_timeout_document(args, execution), args.output)
            print(f'run failed: kind=timeout message=run exceeded {args.timeout_s}s', file=sys.stderr)
            return 3
        finally:
            await runtime.close_async(abort=True)
        return _project_run_result(result, args)


def _native_profile(args):
    if not args.native_archive or not args.native_profile:
        raise AgentConfigurationError('Rust execution requires --native-archive and --native-profile')
    try:
        profile = json.loads(Path(args.native_profile).read_text(encoding='utf-8'))
    except (OSError, ValueError) as exc:
        raise AgentConfigurationError('Cannot read native SDK resource profile') from exc
    if not isinstance(profile, dict):
        raise AgentConfigurationError('Native SDK resource profile must be an object')
    return profile


def _report_failure(result) -> None:
    print(_rust_bridge.call('agent_cli_format_failure', {'status': result.status, 'finish_reason': result.finish_reason, 'error': result.error}, sanitize=True), file=sys.stderr)


def _emit(document: dict, output: str) -> None:
    payload = json.dumps(document, ensure_ascii=False, indent=2)
    Path(output).write_text(payload + '\n', encoding='utf-8') if output else print(payload)


def _doctor_output(runtime, model_routing_setup):
    doc = _rust_bridge.call('agent_cli_doctor_document', {
        'model': runtime.default_model, 'model_routing': runtime.model_routing.public_dict() if runtime.model_routing else None,
        'capacity': runtime.capacity, 'native_execution': getattr(runtime, '_native_execution', None) is not None,
        'setup_source': model_routing_setup.source, 'setup_editable': model_routing_setup.editable, 'setup_load_error': model_routing_setup.load_error,
    }, sanitize=True)
    print(json.dumps(doc, ensure_ascii=False, indent=2))


async def _doctor_native(args):
    from tofu_agent.native_runtime import owned_native_agent_configuration
    async with owned_native_agent_configuration(archive=args.native_archive, configuration=_native_profile(args), working_directory=os.getcwd(), environ=dict(os.environ), shutdown_seconds=args.native_shutdown_timeout) as native:
        runtime, setup = _runtime_and_setup(args, native_execution=native)
        try:
            _doctor_output(runtime, setup)
        finally:
            await runtime.close_async(abort=False)
    return 0


async def _serve(args) -> None:
    if not _is_loopback_host(args.host) and not args.token and not args.allow_unauthenticated:
        raise AgentConfigurationError('refusing a non-loopback bind without authentication; set TOFU_AGENT_TOKEN or explicitly pass --allow-unauthenticated')
    if getattr(args, 'engine', 'python') == 'rust':
        from tofu_agent.native_runtime import owned_native_agent_configuration
        async with owned_native_agent_configuration(archive=args.native_archive, configuration=_native_profile(args), working_directory=os.getcwd(), environ=dict(os.environ), shutdown_seconds=args.native_shutdown_timeout) as native:
            return await _serve_runtime(args, native_execution=native)
    return await _serve_runtime(args)


async def _serve_runtime(args, *, native_execution=None) -> None:
    runtime, model_routing_setup = _runtime_and_setup(args, native_execution=native_execution)
    from tofu_agent.server import HeadlessServerConfig, create_app
    app = create_app(runtime=runtime, config=HeadlessServerConfig(bind_host=args.host, token=args.token, auth_mode='open' if args.allow_unauthenticated else 'auto', setup_enabled=args.setup_enabled), model_routing_setup=model_routing_setup)
    from hypercorn.asyncio import serve
    from hypercorn.config import Config
    hypercorn = Config()
    hypercorn.bind, hypercorn.accesslog, hypercorn.errorlog, hypercorn.loglevel = [f'{args.host}:{args.port}'], '-', '-', args.log_level
    if args.setup_enabled:
        print(f'Model-routing setup: http://{args.host if _is_loopback_host(args.host) else "127.0.0.1"}:{args.port}/setup', flush=True)
    try:
        await serve(app, hypercorn)
    finally:
        await asyncio.to_thread(runtime.close)


def main(argv: list[str] | None = None) -> int:
    preliminary, _ = _parser().parse_known_args(argv)
    _load_dotenv(preliminary.env_file)
    parser = _parser()
    args = parser.parse_args(argv)
    try:
        if args.command == 'doctor':
            if args.engine == 'rust':
                return asyncio.run(_doctor_native(args))
            runtime, setup = _runtime_and_setup(args)
            try:
                _doctor_output(runtime, setup)
            finally:
                runtime.close(abort=False)
            return 0
        if args.command == 'run':
            return _run_task(args)
        asyncio.run(_serve(args))
        return 0
    except (AgentConfigurationError, ValueError) as exc:
        parser.error(str(exc))
    return 2


__all__ = ['main']
