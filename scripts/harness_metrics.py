#!/usr/bin/env python3
"""Agent-harness metrics: recompute the docs/METRICS.md scorecard, read-only.

Thin HTTP reader & CLI facade backed by ``tofu-ops-tools`` (`scripts.harness_metrics.*`).
"""
from __future__ import annotations

import argparse
import datetime as dt
import http.client
import json
import os
import sys
import time
from pathlib import Path
from typing import Any
from urllib.parse import quote, urlencode

REPO_ROOT = Path(__file__).resolve().parents[1]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

DEFAULT_PORT, REQUEST_DEADLINE_SECONDS = 15000, 300
CONVERSATION_PAGE, TURN_HISTORY_PAGE, TASK_PAGE = 1000, 256, 100
TAIL_WINDOW, ROLE_WORKER = 'tail-96', 'worker'


class APIError(RuntimeError):
    """A bounded read failed; the message never contains a response body."""


def _call(op: str, payload: dict[str, Any]) -> Any:
    from tofu_db import _ops_rust_bridge

    try:
        return _ops_rust_bridge.call(f'scripts.harness_metrics.{op}', payload)
    except _ops_rust_bridge.RustRpcError as error:
        if error.error_type == 'APIError':
            raise APIError(error.message) from None
        raise


class LoopbackReader:
    def __init__(self, origin: str):
        parsed = _call('validate_loopback_origin', {'origin': origin})
        self.host, self.port, self.requests, self.bytes = parsed['host'], int(parsed['port']), 0, 0

    def get(self, path: str, params: dict | None = None, *, accept=(200,)) -> tuple[int, dict]:
        conn = http.client.HTTPConnection(self.host, self.port, timeout=REQUEST_DEADLINE_SECONDS)
        try:
            conn.request('GET', path + ('?' + urlencode(params) if params else ''),
                         headers={'Accept': 'application/json', 'Accept-Encoding': 'identity'})
            resp = conn.getresponse()
            body = resp.read()
        except (OSError, http.client.HTTPException) as error:
            raise APIError(f'GET {path} failed: {type(error).__name__}') from None
        finally:
            conn.close()
        self.requests, self.bytes = self.requests + 1, self.bytes + len(body)
        if resp.status not in accept:
            raise APIError(f'GET {path} answered HTTP {resp.status}')
        try:
            return resp.status, json.loads(body)
        except ValueError:
            raise APIError(f'GET {path} answered non-JSON') from None


def api_origin(explicit: str | None) -> str:
    if explicit:
        return explicit.rstrip('/')
    from tofu_dotenv import read_dotenv_values
    environment = {**read_dotenv_values(REPO_ROOT / '.env'), **os.environ}
    raw = (environment.get('PORT') or '').strip()
    return f'http://127.0.0.1:{int(raw) if raw else DEFAULT_PORT}'


def _data(payload: dict):
    return payload.get('data', payload) if isinstance(payload, dict) else payload


def _slim_tool(round_: dict) -> dict:
    return _call('slim_tool', {'round': round_})


def _resolved_records(content: str) -> list[dict]:
    return _call('resolved_records', {'content': content})


def _slim_turn(conversation_id: str, turn: dict) -> dict:
    return _call('slim_turn', {'conversation_id': conversation_id, 'turn': turn})


def _slim_attempt(attempt: dict) -> dict:
    return _call('slim_attempt', {'attempt': attempt})


def _slim_assignment(row: dict) -> dict:
    return _call('slim_assignment', {'row': row})


def _conversation_window(reader: LoopbackReader, conversation_id: str, start_ms: int, end_ms: int) -> dict:
    base = '/api/v4/conversations/' + quote(conversation_id, safe='')
    snap = reader.get(base + '/sync', {'segmentPayload': 'refs', 'toolPayload': 'lazy', 'turnWindow': TAIL_WINDOW})[1]
    turns, attempts, win = list(snap.get('turns') or []), list(snap.get('attempts') or []), snap.get('turnWindow') or {}
    more, before, sync, gap = win.get('hasMore'), win.get('nextBeforeOrdinal'), snap.get('syncSeq'), None
    while more and turns and min(t.get('createdAt') or 0 for t in turns) >= start_ms:
        status, page = reader.get(base + '/turns/history', {
            'laneId': 'main', 'syncSeq': sync, 'beforeOrdinal': before, 'limit': TURN_HISTORY_PAGE,
            'segmentPayload': 'refs', 'toolPayload': 'lazy'}, accept=(200, 409))
        if status == 409:
            gap = 'history page stale; older Turns of this conversation were not read'
            break
        turns += page.get('turns') or []
        attempts += page.get('attempts') or []
        more, before = page.get('hasMore'), page.get('nextBeforeOrdinal')
    return _call('slim_window', {'conversation_id': conversation_id, 'turns': turns, 'attempts': attempts,
                                 'start_ms': start_ms, 'end_ms': end_ms, 'gap': gap})


def collect(reader: LoopbackReader, start_ms: int, end_ms: int, log=print) -> dict:
    convs, params = [], {'limit': CONVERSATION_PAGE}
    while True:
        page = _data(reader.get('/api/v4/conversations', params)[1])
        convs += page['items']
        cur = page.get('page') or {}
        if not cur.get('hasMore'):
            break
        params = {'limit': CONVERSATION_PAGE, 'before': cur['nextBefore'], 'before_id': cur['nextBeforeId']}
    cls = _call('classify_roles', {
        'conversations': convs, 'start_ms': start_ms,
        'router_conv_id': (_data(reader.get('/api/v4/router')[1]) or {}).get('conversationId'),
        'watchdog_conv_id': (_data(reader.get('/api/v4/router/watchdog')[1]) or {}).get('conversationId'),
    })
    meta, active, projects = cls['meta'], cls['active'], cls['projects']
    ev = {'version': 1, 'generatedAt': int(time.time() * 1000), 'window': {'start': start_ms, 'end': end_ms},
          'conversations': meta, 'turns': [], 'attempts': [], 'tasks': {}, 'assignments': [], 'approvals': [], 'gaps': []}
    for i, cid in enumerate(active, 1):
        try:
            win = _conversation_window(reader, cid, start_ms, end_ms)
            ev['turns'] += win['turns']
            ev['attempts'] += [{**r, 'conv': cid} for r in win['attempts']]
            if win['gap']:
                ev['gaps'].append({'conv': cid, 'gap': win['gap']})
            if meta[cid]['role'] == ROLE_WORKER:
                path, rows, tp = '/api/v4/tasks/by-conv/' + quote(cid, safe=''), [], {'limit': TASK_PAGE}
                while True:
                    tpage = _data(reader.get(path, tp)[1])
                    batch = tpage.get('tasks') or []
                    rows += _call('slim_tasks_batch', {'batch': batch})
                    if not tpage.get('hasMore') or not batch:
                        break
                    tp = {'limit': TASK_PAGE, 'before': min(r.get('createdAt') or 0 for r in batch)}
                ev['tasks'][cid] = rows
        except (APIError, KeyError, TypeError, ValueError) as err:
            ev['gaps'].append({'conv': cid, 'gap': f'not read: {err}'})
        if i % 50 == 0 or i == len(active):
            log(f'[harness-metrics] {i}/{len(active)} conversations, {reader.requests} requests, '
                f'{reader.bytes / 1e6:.0f} MB read', file=sys.stderr)
    created = {cid: row['created'] or 0 for cid, row in meta.items()}
    for project in projects:
        try:
            rows, ap = [], {'path': project}
            while True:
                apage = _data(reader.get('/api/v4/project/coordination/assignments', ap)[1])
                batch = [_slim_assignment(r) for r in apage.get('assignments') or []]
                rows += batch
                cur = apage.get('olderCursor')
                if not cur or all(created.get(r['worker'] or '', 0) < start_ms for r in batch):
                    break
                ap = {'path': project, 'cursor': cur}
            ev['assignments'] += rows
        except (APIError, KeyError, TypeError, ValueError) as err:
            ev['gaps'].append({'project': project, 'gap': f'assignments not read: {err}'})
    approvals = _data(reader.get('/api/v4/update/lifecycle-approvals')[1]) or {}
    ev['approvals'] = _call('slim_approvals', {'records': approvals.get('records') or []})
    ev['reads'] = {'requests': reader.requests, 'bytes': reader.bytes}
    return ev


def local_day(ms: int) -> str: return _call('local_day', {'ms': int(ms)})
def window_days(start_ms: int, end_ms: int) -> list[str]: return _call('window_days', {'start_ms': int(start_ms), 'end_ms': int(end_ms)})
def percentile(values: list[float], fraction: float) -> float | None: return _call('percentile', {'values': list(values), 'fraction': float(fraction)})
def first_sentence(text: str) -> str: return _call('first_sentence', {'text': text})


def classify_owner_message(text: str, *, after_failure: bool = False, after_stop: bool = False,
                           after_question: bool = False, earlier: list[str] = ()) -> str:
    return _call('classify_owner_message', {'text': text, 'after_failure': bool(after_failure),
                                            'after_stop': bool(after_stop), 'after_question': bool(after_question),
                                            'earlier': list(earlier)})


def owner_interventions(evidence: dict, days: list[str]) -> dict: return _call('owner_interventions', {'evidence': evidence, 'days': list(days)})
def owner_needed_share(evidence: dict, days: list[str]) -> dict: return _call('owner_needed_share', {'evidence': evidence, 'days': list(days)})
def worker_starts(evidence: dict, days: list[str]) -> dict: return _call('worker_starts', {'evidence': evidence, 'days': list(days)})
def mttr(evidence: dict, days: list[str]) -> dict: return _call('mttr', {'evidence': evidence, 'days': list(days)})
def throughput(evidence: dict, days: list[str]) -> dict: return _call('throughput', {'evidence': evidence, 'days': list(days)})
def cost(evidence: dict, days: list[str], completed: int) -> dict: return _call('cost', {'evidence': evidence, 'days': list(days), 'completed': int(completed)})
def router_outages(model_turns: list[dict], attempts: dict, end: int) -> list[tuple[int, int]]:
    return [(int(a), int(b)) for a, b in _call('router_outages', {'model_turns': model_turns, 'attempts': attempts, 'end': int(end)})]
def availability(evidence: dict, days: list[str]) -> dict: return _call('availability', {'evidence': evidence, 'days': list(days)})
def compute(evidence: dict) -> dict: return _call('compute', {'evidence': evidence})
def render(metrics: dict) -> str: return _call('render', {'metrics': metrics})
def write_private(path: Path, text: str) -> None: _call('write_private', {'path': str(path), 'text': text})
def merge_evidence(documents: list[dict]) -> dict: return _call('merge_evidence', {'documents': documents})


def main(argv=None) -> int:
    p = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    p.add_argument('--days', type=int, default=7)
    p.add_argument('--api-url')
    p.add_argument('--json', type=Path)
    src = p.add_mutually_exclusive_group()
    src.add_argument('--evidence', type=Path)
    src.add_argument('--from-evidence', type=Path, nargs='+')
    args = p.parse_args(argv)
    if args.days < 1:
        p.error('--days must be at least 1')
    try:
        if args.from_evidence:
            evidence = _call('merge_evidence_files', {'paths': [str(x) for x in args.from_evidence]})
        else:
            today = dt.datetime.now().replace(hour=0, minute=0, second=0, microsecond=0)
            end_ms = int(today.timestamp() * 1000)
            start_ms = int((today - dt.timedelta(days=args.days)).timestamp() * 1000)
            evidence = collect(LoopbackReader(api_origin(args.api_url)), start_ms, end_ms)
            if args.evidence:
                write_private(args.evidence, json.dumps(evidence, ensure_ascii=False))
        metrics = compute(evidence)
        if args.json:
            write_private(args.json, json.dumps(metrics, ensure_ascii=False, indent=1))
    except (APIError, OSError) as error:
        print(f'error: {error}', file=sys.stderr)
        return 1
    print(render(metrics))
    return 0


if __name__ == '__main__':
    sys.exit(main())
