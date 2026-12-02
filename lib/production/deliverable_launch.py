"""Declared artifact contract, preflight and outcome taxonomy for headless deliverable runs."""

from __future__ import annotations

import os
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Callable

from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = [
    'CONTRACT_SCHEMA_VERSION', 'KINDS', 'MEASURED_OUTCOMES', 'OUTCOMES',
    'ContractError', 'exit_status', 'launch', 'load_contract', 'preflight',
]

CONTRACT_SCHEMA_VERSION = 1
OUTCOMES = ('scored', 'timeout', 'setup_error', 'infra_error', 'harness_error')
MEASURED_OUTCOMES = ('scored', 'timeout', 'harness_error')
RESULT_FILE = 'launch_result.json'

_TOP_FIELDS = {'schema_version', 'kind', 'inputs', 'parameters', 'output_dir',
               'model', 'budget', 'owner_user_id', 'required_tools'}


class ContractError(ValueError):
    """The contract document itself is malformed (always ``setup_error``)."""


@dataclass(frozen=True)
class InputSpec:
    role: str
    shape: str
    required: bool


@dataclass(frozen=True)
class DeliverableKind:
    """What one recipe needs declared, and how to call it."""

    name: str
    inputs: tuple[InputSpec, ...]
    parameters: dict[str, type]
    required_parameters: tuple[str, ...]
    derived_inputs: Callable[[dict], list[tuple[str, Path, str]]]
    writable_paths: Callable[[dict], list[Path]]
    tools: tuple[dict, ...]
    renderer: Callable[[], dict]
    run: Callable[[dict, threading.Event, Callable[[dict], None]], dict]


def _check(name: str, ok: bool, outcome: str = '', detail: str = '') -> dict:
    return {'check': name, 'ok': True} if ok else {
        'check': name, 'ok': False, 'outcome': outcome, 'detail': detail}


def _oserror_outcome(exc: OSError) -> str:
    return _rust_call('production.deliverable_launch.oserror_outcome', {'errno': exc.errno})


def _slides_renderer() -> dict:
    from lib.slides.readiness import SlidesRuntimeUnavailable, ensure_slides_runtime_ready
    try:
        ready = ensure_slides_runtime_ready()
    except SlidesRuntimeUnavailable as exc:
        return _check('renderer:slides-chromium', False,
                      'setup_error' if exc.missing else 'infra_error', f'{exc} — {exc.hint}')
    return {'check': 'renderer:slides-chromium', 'ok': True,
            'browser': ready.get('browser', ''), 'python': ready['python']}


def _latex_renderer() -> dict:
    from lib.paper.latex_layout import latex_toolchain
    found = latex_toolchain()
    if not found:
        return _check('renderer:latexmk', False, 'setup_error',
                      'latexmk not found (repository .texlive missing and not on PATH)')
    return {'check': 'renderer:latexmk', 'ok': True, 'path': found}


def _run_slides(contract: dict, abort_event: threading.Event, emit) -> dict:
    from lib.slides.recipe import build_deck_from_topic
    params = contract['parameters']
    kwargs = {k: params[k] for k in ('lang', 'style', 'creative_mode', 'max_pages') if k in params}
    mat_path = contract['inputs'].get('material', '')
    result = build_deck_from_topic(
        params['topic'], contract['output_dir'],
        model=contract['model'].get('name') or None,
        owner_user_id=contract.get('owner_user_id'),
        material=Path(mat_path).read_text(encoding='utf-8') if mat_path else '',
        abort_event=abort_event, emit=emit, **kwargs)
    return {'artifact': result['pptx_path'], 'recipe_result': result,
            'summary': {'pptx': result['pptx_path'], 'pages': result.get('pages'),
                        'quality': result.get('quality'),
                        'visual_qa': {k: v for k, v in (result.get('qa') or {}).items()
                                      if k in ('ran', 'reason', 'repaired', 'findings')}}}


SLIDES = DeliverableKind(
    name='slides',
    inputs=(InputSpec('material', 'file', False),),
    parameters={'topic': str, 'lang': str, 'style': str, 'max_pages': int, 'creative_mode': str},
    required_parameters=('topic',),
    derived_inputs=lambda contract: [],
    writable_paths=lambda contract: [Path(contract['output_dir'])],
    tools=(),
    renderer=_slides_renderer,
    run=_run_slides,
)


def _document_brief(contract: dict) -> dict:
    from lib.longform.documents.pipeline import BRIEF_FILE
    return _rust_call('production.deliverable_launch.document_brief', {
        'doc_dir': contract['inputs']['doc_dir'], 'brief_file': BRIEF_FILE})


def _document_inputs(contract: dict) -> list[tuple[str, Path, str]]:
    from lib.longform.documents.pipeline import BRIEF_FILE, DOSSIER_FILE
    rows = _rust_call('production.deliverable_launch.document_inputs', {
        'doc_dir': contract['inputs']['doc_dir'],
        'draft': contract['parameters'].get('draft'),
        'brief_file': BRIEF_FILE, 'dossier_file': DOSSIER_FILE,
    })
    return [(role, Path(path), shape) for role, path, shape in rows]


def _document_writable(contract: dict) -> list[Path]:
    from lib.longform.documents.pipeline import BRIEF_FILE
    paths = _rust_call('production.deliverable_launch.document_writable', {
        'doc_dir': contract['inputs']['doc_dir'],
        'output_dir': contract['output_dir'], 'brief_file': BRIEF_FILE,
    })
    return [Path(p) for p in paths]


def _run_document(contract: dict, abort_event: threading.Event, emit) -> dict:
    from lib.longform.documents.pipeline import run_document_pipeline
    overrides = {}
    if contract['parameters'].get('draft'):
        overrides['draft'] = {'main': contract['parameters']['draft']}
    if contract['model'].get('name'):
        overrides['writer_model'] = contract['model']['name']
    artifacts = run_document_pipeline(
        contract['inputs']['doc_dir'], contract['output_dir'],
        owner_user_id=contract.get('owner_user_id'), emit=emit,
        abort_event=abort_event, brief_overrides=overrides,
        portfolio_policy=contract['parameters'].get('portfolio_policy'))
    deliver = artifacts['deliver']
    manifest = deliver['manifest']
    return {'artifact': deliver['pdf'], 'recipe_result': artifacts,
            'summary': {
                'delivered': deliver['pdf'], 'output_dir': deliver['output_dir'],
                'mode': manifest['mode'], 'blind': manifest['blind']['verdict'],
                'review': manifest['review'],
                'writers': sorted({row['reported'] for row in manifest['models_by_call']
                                   if row['role'] == 'writer'})}}


DOCUMENT = DeliverableKind(
    name='document',
    inputs=(InputSpec('doc_dir', 'dir', True),),
    parameters={'draft': str, 'portfolio_policy': str},
    required_parameters=(),
    derived_inputs=_document_inputs,
    writable_paths=_document_writable,
    tools=(),
    renderer=_latex_renderer,
    run=_run_document,
)

KINDS: dict[str, DeliverableKind] = {kind.name: kind for kind in (SLIDES, DOCUMENT)}


def load_contract(document: dict, *, base_dir: str | os.PathLike = '.') -> dict:
    res = _rust_call('production.deliverable_launch.load_contract', {
        'document': document,
        'base_dir': str(Path(base_dir).absolute()),
        'home_dir': os.path.expanduser('~'),
    })
    if not res['ok']:
        raise ContractError(res['error'])
    return res['contract']


def _input_check(role: str, path: Path, shape: str) -> dict:
    return _rust_call('production.deliverable_launch.input_check',
                      {'role': role, 'path': str(path), 'shape': shape})


def _writable_check(path: Path) -> dict:
    name = f'writable:{path}'
    probe = path / f'.tofu-preflight-{os.getpid()}-{threading.get_ident()}'
    try:
        path.mkdir(parents=True, exist_ok=True)
        if not path.is_dir():
            return _check(name, False, 'setup_error', f'not a directory: {path}')
        fd = os.open(probe, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        try:
            os.write(fd, b'preflight\n')
            os.fsync(fd)
        finally:
            os.close(fd)
        renamed = probe.with_suffix('.renamed')
        os.replace(probe, renamed)
        os.unlink(renamed)
    except OSError as exc:
        for leftover in (probe, probe.with_suffix('.renamed')):
            try:
                leftover.unlink()
            except OSError:
                pass
        return _check(name, False, _oserror_outcome(exc), f'{path}: {exc}')
    return _check(name, True)


def _tool_check(tool: dict) -> dict:
    (key, value), = tool.items()
    if key == 'executable':
        return _rust_call('production.deliverable_launch.check_executable',
                          {'name': value, 'path_env': os.environ.get('PATH', '')})
    import importlib.util
    try:
        found = importlib.util.find_spec(value) is not None
    except (ImportError, ValueError):
        found = False
    return (_check(f'module:{value}', True) if found else
            _check(f'module:{value}', False, 'setup_error',
                   f'python module not importable: {value}'))


def preflight(contract: dict) -> dict:
    kind = KINDS[contract['kind']]
    checks = [_input_check(spec.role, Path(contract['inputs'][spec.role]), spec.shape)
              for spec in kind.inputs if spec.role in contract['inputs']]
    if all(row['ok'] for row in checks):
        checks.extend(_input_check(role, path, shape)
                      for role, path, shape in kind.derived_inputs(contract))
    seen = set()
    for path in kind.writable_paths(contract):
        if path not in seen:
            seen.add(path)
            checks.append(_writable_check(path))
    checks.extend(_tool_check(tool) for tool in (*kind.tools, *contract['required_tools']))
    checks.append(kind.renderer())
    res = _rust_call('production.deliverable_launch.finalize_preflight', {'checks': checks})
    return {'ok': res['ok'], 'outcome': res['outcome'], 'checks': res['checks']}


def _classify(exc: BaseException, *, deadline_hit: bool,
              infra_exceptions: tuple) -> tuple[str, dict]:
    from lib.production.stages import StageAborted, StageFailed
    chain, seen, cur = [], set(), exc
    while cur is not None and id(cur) not in seen:
        seen.add(id(cur))
        chain.append({
            'type_name': type(cur).__name__, 'str': str(cur),
            'is_infra': bool(infra_exceptions and isinstance(cur, infra_exceptions)),
            'errno': cur.errno if isinstance(cur, OSError) else None,
        })
        cur = cur.__cause__ or cur.__context__
    res = _rust_call('production.deliverable_launch.classify_error', {
        'chain': chain, 'deadline_hit': deadline_hit,
        'top_type': type(exc).__name__, 'top_str': str(exc),
        'is_stage_aborted': isinstance(exc, StageAborted),
        'is_stage_failed': isinstance(exc, StageFailed),
        'stage': exc.stage if isinstance(exc, StageFailed) else '',
        'detail': exc.detail if isinstance(exc, StageFailed) else '',
        'errors': [str(e) for e in exc.errors] if isinstance(exc, StageFailed) else [],
    })
    return res['outcome'], res['fields']


def _contract_digest(contract: dict) -> str:
    return _rust_call('production.deliverable_launch.contract_digest', {'contract': contract})


def _publish(contract: dict, record: dict) -> None:
    out = Path(contract['output_dir'])
    if not out.is_dir():
        return
    from lib.json_store import write_json_atomic
    try:
        write_json_atomic(str(out / RESULT_FILE), record)
        record['result_file'] = str(out / RESULT_FILE)
    except OSError as exc:
        record['result_file_error'] = f'{type(exc).__name__}: {exc}'


def launch(contract: dict, *, install_model_route: Callable[[dict], None],
           infra_exceptions: tuple = (), emit: Callable[[dict], None] | None = None) -> dict:
    started = time.time()
    record = {'schema_version': CONTRACT_SCHEMA_VERSION, 'kind': contract['kind'],
              'contract_sha256': _contract_digest(contract), 'started_at': started,
              'model_route_installed': False}
    report = preflight(contract)
    record['preflight'] = report['checks']
    if not report['ok']:
        record.update(outcome=report['outcome'], delivered=False,
                      detail='; '.join(r['detail'] for r in report['checks'] if not r['ok']))
        record = _rust_call('production.deliverable_launch.finish_record',
                            {'record': record, 'elapsed_s': time.time() - started})
        _publish(contract, record)
        return record

    abort_event, deadline_hit, timer = threading.Event(), threading.Event(), None
    deadline = contract['budget']['deadline_s']
    deadline_at = time.monotonic() + deadline if deadline is not None else None
    if deadline is not None:
        timer = threading.Timer(deadline, lambda: (deadline_hit.set(), abort_event.set()))
        timer.daemon = True
        timer.start()
    succeeded, result = False, None
    try:
        install_model_route(contract['model'])
        record['model_route_installed'] = True
        result = KINDS[contract['kind']].run(contract, abort_event, emit or (lambda _e: None))
        succeeded = True
    except Exception as exc:
        outcome, fields = _classify(exc, deadline_hit=deadline_hit.is_set(),
                                    infra_exceptions=tuple(infra_exceptions))
        record.update(outcome=outcome, **fields)
        record.setdefault('delivered', False)
        if outcome == 'harness_error':
            logger.exception('[DeliverableLaunch] %s run raised', contract['kind'])
    finally:
        if timer is not None:
            timer.cancel()
    finish_payload = {'record': record, 'elapsed_s': time.time() - started, 'succeeded': succeeded}
    if succeeded and result is not None:
        finish_payload.update(
            expired=deadline_at is not None and time.monotonic() >= deadline_at,
            artifact=result['artifact'], summary=result['summary'])
    record = _rust_call('production.deliverable_launch.finish_record',
                        finish_payload, sanitize=True)
    _publish(contract, record)
    return record


def exit_status(record: dict) -> int:
    return int(_rust_call('production.deliverable_launch.exit_status', {
        'outcome': record['outcome'], 'delivered': bool(record.get('delivered'))}))
