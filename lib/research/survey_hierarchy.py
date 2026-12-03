"""Task-local survey checkpoints; derived cache only, never a library authority.

Batch boundaries, evidence-card identity, recursive reduction grouping, reply
normalization, prompt/cache identity and ledger validation live in the pure-Rust
``tofu-research`` engine (``research_survey_*``). Python keeps only model
dispatch, the derived checkpoint files, and the usage meter port.
"""
from __future__ import annotations

from contextlib import contextmanager
import threading
import json
from pathlib import Path

from lib.llm.llm_errors import AbortedError
from lib.paper.contracts import PAPER_SURVEY_CONTEXT_CHARS
from lib.research import _rust_bridge as _rb

VERSION = 'survey-hierarchy-v1'



class SurveyMapFailed(RuntimeError):
    """Bounded map receipts survive total failure; no partial survey is implied."""

    def __init__(self, failures):
        self.failures = failures[:200]
        samples = '; '.join(
            f"batch {row['batch'] + 1}: {row['error']}" for row in self.failures[:3])
        detail = f' ({len(self.failures)} failed; {samples})' if samples else ' (no readable inputs)'
        super().__init__('no successful survey map batches' + detail)

class BoundedCalls:
    def __init__(self, dispatch, parse, meter, *, direction, user_id, model=None,
                 abort=None, workdir=None, sources=(), model_budget_admit=None):
        if model_budget_admit is not None and not callable(model_budget_admit):
            raise ValueError('model_budget_admit must be callable')
        self.model_budget_admit = model_budget_admit
        self.dispatch, self.parse, self.meter = dispatch, parse, meter
        self.model, self.abort = model, abort

        self.user_id = user_id
        self.identity = [VERSION, user_id, direction, model, sources]
        self.root = Path(workdir) / 'survey_cache' if workdir else None
        self.cache_hits = 0
        # Charge pessimistically when the provider omits token usage.
        self.reserved_tokens = 0
        self.ledger = None
        self._lock = threading.RLock()
        self._usage_records = []
        self._restored_records = 0
        if self.root:
            identity_key = _rb.call(
                'research_survey_ledger_identity_digest',
                {'identity': self.identity},
                strict=True,
            )
            self.ledger = self.root / ('usage-' + identity_key + '.json')
            with self._checkpoint_lock():
                self._restore_usage()

    @contextmanager
    def _checkpoint_lock(self):
        # Hold through dispatch and publication: same-key callers reuse a single
        # paid response; different keys share one atomic admission ledger.
        with self._lock:
            if not self.ledger:
                yield
                return
            self.root.mkdir(parents=True, exist_ok=True)
            with self.ledger.with_suffix('.lock').open('a+b') as handle:
                try:
                    import fcntl
                except ImportError:
                    import msvcrt
                    handle.write(b'\0')
                    handle.flush()
                    handle.seek(0)
                    msvcrt.locking(handle.fileno(), msvcrt.LK_LOCK, 1)
                    try:
                        yield
                    finally:
                        handle.seek(0)
                        msvcrt.locking(handle.fileno(), msvcrt.LK_UNLCK, 1)
                else:
                    fcntl.flock(handle.fileno(), fcntl.LOCK_EX)
                    try:
                        yield
                    finally:
                        fcntl.flock(handle.fileno(), fcntl.LOCK_UN)

    def _restore_usage(self):
        if not self.ledger or not self.ledger.exists():
            return
        try:
            saved = json.loads(self.ledger.read_text())
            restored = _rb.call(
                'research_survey_restore_usage', {'saved': saved}, strict=True)
            self.reserved_tokens = max(
                self.reserved_tokens, int(restored['reserved_tokens']))
            # Replay through the public accounting API, including failed and
            # unmetered attempts. Never replay a hit twice on the same meter.
            records = list(restored['usage_records'])
            for usage in records[self._restored_records:]:
                self.meter.observe_agent_round(usage, {})
            self._usage_records = records
            self._restored_records = len(records)
            self.meter.agent_dispatches = max(
                self.meter.agent_dispatches, int(restored['dispatches']))
        except (ValueError, TypeError, KeyError, OSError):
            # A corrupt cache ledger only loses reconstructible work; it grants
            # no authority and must not change what the run may spend.
            self.reserved_tokens = 0

    def _save_usage(self):
        if self.ledger:
            temporary = self.ledger.with_suffix('.tmp')
            temporary.write_text(json.dumps({'reserved_tokens': self.reserved_tokens,
                                             'dispatches': self.meter.agent_dispatches,
                                             'usage_records': self._usage_records}))
            temporary.replace(self.ledger)

    def _observe_usage(self, usage, message):
        usage = usage if isinstance(usage, dict) else {}
        self.meter.observe_agent_round(usage, message)
        self._usage_records.append(usage)
        self._restored_records = len(self._usage_records)
        self._save_usage()

    def __call__(self, phase, payload):
        with self._checkpoint_lock():
            self._restore_usage()
            return self._call_locked(phase, payload)

    def _call_locked(self, phase, payload):
        if self.abort and self.abort():
            raise AbortedError('survey aborted')
        request = _rb.call(
            'research_survey_request',
            {
                'identity': self.identity,
                'phase': phase,
                'payload': payload,
                'context_chars': PAPER_SURVEY_CONTEXT_CHARS,
            },
            strict=True,
        )
        body = str(request['body'])
        system = str(request['system'])
        key = str(request['key'])
        estimate = int(request['estimate'])
        path = self.root / (key + '.json') if self.root else None
        if path and path.exists():
            try:
                record = json.loads(path.read_text())
                if record['key'] == key and isinstance(record['result'], dict):
                    self.cache_hits += 1
                    return record['result']
            except (ValueError, KeyError, OSError):
                pass
        # Charge pessimistically when the provider omits token usage; the
        # reservation is only an estimate for the ledger, never an admission
        # gate. Survey cost is reported, not capped.
        self.reserved_tokens += estimate
        self.meter.begin_dispatch()
        self._save_usage()
        chunks = []
        from lib.llm.stream_result import ensure_provider_stream_result

        from lib.production.llm_policy import production_llm_max_429_attempts
        try:
            result = ensure_provider_stream_result(self.dispatch(
                [{'role': 'system', 'content': system}, {'role': 'user', 'content': body}],
                on_content=chunks.append, abort_check=self.abort, prefer_model=self.model,
                strict_model=bool(self.model), capability='text', tools=None,
                # The shared dispatcher counts TOTAL attempts, not extra retries.
                # One attempt preserves the existing per-call cost envelope.
                max_tokens=4000, temperature=0.1, thinking_enabled=False, max_retries=1,
                max_429_attempts=production_llm_max_429_attempts(),
                owner_user_id=self.user_id,
                log_prefix='[Paper:Survey:Hierarchy]',
                **({'model_budget_admit': self.model_budget_admit}
                   if self.model_budget_admit is not None else {})))
        except Exception:
            self._observe_usage({}, {})
            raise
        message, finish, usage = result
        self._observe_usage(usage, message)
        if self.abort and self.abort():
            raise AbortedError('survey aborted')
        if not result.is_verified_complete:
            raise RuntimeError('incomplete survey model response')
        value = self.parse(''.join(chunks) or message.get('content', ''))
        if not isinstance(value, dict) or not value:
            raise ValueError('invalid survey JSON')
        if path:
            self.root.mkdir(parents=True, exist_ok=True)
            temporary = path.with_suffix('.tmp')
            temporary.write_text(json.dumps({'key': key, 'result': value, 'usage': usage}))
            temporary.replace(path)
        return value


def map_reduce(inputs, direction, call, extract):
    represented, cards, summaries, failures, matrix = [], [], [], [], []
    # Extract on every paper, not a globally ranked top-k.
    prepared = [extract([paper], direction)[0] for paper in inputs if paper.get('content')]
    for index, batch in enumerate(_rb.call(
            'research_survey_plan_batches', {'prepared': prepared})):
        batch_papers = list(batch['papers'])
        batch_cards = list(batch['cards'])
        try:
            result = call('map', {'direction': direction[:2000], 'cards': batch_cards,
                'instruction': 'Return summary (<=1600 chars), support, counterevidence (each <=1600 chars), '
                'and method_matrix rows. Explicitly retain competing solutions and limitations.'})
            normalized = _rb.call(
                'research_survey_map_summary',
                {'papers': batch_papers, 'result': result},
                sanitize=True,
            )
            summaries.append(normalized['summary'])
            represented.extend(batch_papers)
            cards.extend(batch_cards)
            matrix.extend(normalized['matrix'])
        except AbortedError:
            raise
        except Exception as error:
            failures.append({'batch': index, 'paper_ids': [p['arxiv_id'] for p in batch_papers],
                             'error': f'{type(error).__name__}: {error}'[:300]})
    if not summaries:
        raise SurveyMapFailed(failures)
    # Recursive bounded reduction; IDs travel in a deterministic sidecar, never model-selected.
    while True:
        step = _rb.call('research_survey_reduce_groups', {'summaries': summaries})
        groups = list(step.get('groups') or [])
        if not groups:
            break
        reduced = []
        for group in groups:
            result = call('reduce', {'summaries': group, 'instruction':
                'Return summary, support, counterevidence, each <=1600 chars. Preserve contradictions.'})
            reduced.append(_rb.call(
                'research_survey_reduce_summary',
                {'group': group, 'result': result},
                sanitize=True,
            ))
        summaries = reduced
    final = call('synthesis', {'direction': direction[:2000], 'summaries': summaries,
        'instruction': 'Return survey_md and gap_map with clusters, method_matrix, open_gaps. '
        'Gaps need id, gap, scoped_claim, why_open, evidence (paper IDs), closest_work, '
        'counterevidence, falsifier, unknowns. Do not discard evidence that closes a gap.'})
    survey_md, gap_map = _rb.call(
        'research_survey_finalize',
        {'final_result': final, 'matrix': matrix, 'summaries': summaries},
        sanitize=True,
    )
    return survey_md, gap_map, represented, cards, failures
