"""Checkpoint second pass — per-section self-test flip cards.

The fidelity report is a PASSIVE read; the cheapest proven way to make
understanding stick is active recall. After a report completes, this pass asks
the model — ONE bounded, no-tool call — for a handful of self-test questions,
one per important section, each with a concise answer that carries the
specific number / mechanism from the text. The model NOMINATES the section by
heading text; the deterministic resolver from the insight pass
(``insight_engine._anchors.resolve_anchor``) decides where each card actually
lands — a nomination that does not resolve is DROPPED, never guessed.

Design commitments (mirrors the insight pass deliberately):

  * **One no-tool call**, temp 0.45, with the one-shot repair re-ask at temp 0
    on strict-JSON parse failure (the reliability recipe the insight and
    termfill passes already proved). No agentic search — every answer must
    come from the report itself.
  * **Anchors are resolved, not trusted** — ``anchor_idx`` is computed HERE
    against the report's real h2/h3 sequence and persisted with the row; the
    read path never re-resolves.
  * **Separate-key persistence** (``checkpoints:<ui_lang>``, v2 meta with the
    structured items + usage) — the primary report body is byte-identical
    whether this runs or not, and the frontend distributes flip cards from
    the structured payload (no body merge).
  * **Three-level enable chain** (design §3.4, Settings toggle retired
    2026-08-06): per-request cfg stamp (``paperCheckpointsEnabled``, headless
    fail-closed) > env ``TOFU_PAPER_CHECKPOINTS`` > interactive default ON.
  * **Cost visibility** — the call's usage is returned so
    ``report_engine._hooks._merge_second_pass`` can fold it into the report
    meta's secondPasses breakdown.

Every failure path leaves a trace per CLAUDE.md §2; this module is best-effort
and must NEVER taint the already-finished report.
"""

from __future__ import annotations

import os
import time
import uuid

from lib.agent_loop.agent_loop import AbortSignal
from lib.llm.llm_errors import AbortedError
from lib.llm_dispatch.api import dispatch_stream
from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call, sanitize_json
from lib.paper.report_artifact_keys import checkpoints_lang_key

logger = get_logger(__name__)

__all__ = [
    'checkpoints_enabled',
    'checkpoints_lang_key',
    'run_report_checkpoints',
]

_TEMPERATURE = 0.45
_REPAIR_MAX_TOKENS = 4000
_MAX_TOKENS = 4000
_MAX_CARDS = 8


def checkpoints_enabled(cfg=None) -> bool:
    """Three-level enable chain (mirrors ``insight_engine._config.insight_enabled``):

      1. explicit per-request cfg ``paperCheckpointsEnabled`` (headless stamp /
         opt-in) — always wins;
      2. env ``TOFU_PAPER_CHECKPOINTS`` (fleet kill switch);
      3. interactive default ON (Settings toggle retired 2026-08-06).
    """
    if isinstance(cfg, dict) and 'paperCheckpointsEnabled' in cfg:
        return bool(cfg['paperCheckpointsEnabled'])
    env = (os.environ.get('TOFU_PAPER_CHECKPOINTS', '') or '').strip().lower()
    if env:
        return env in ('1', 'true', 'yes', 'on')
    return True


def _parse_json_obj(text):
    from lib.llm.json_extract import extract_first_json_object
    obj = extract_first_json_object(text or '', log_prefix='[Paper:Checkpoints]',
                                    log=logger)
    if isinstance(obj, dict) and isinstance(obj.get('checkpoints'), list):
        return obj['checkpoints']
    if isinstance(obj, list):
        return obj
    return []


def run_report_checkpoints(report_md, ui_lang='en', *, phash='', model=None,
                           abort=None, persist=True, user_id: int) -> dict:
    """Generate → anchor → persist per-section checkpoint cards. Best-effort."""
    out = {'items': [], 'usage': None, 'persisted': False, 'llmError': False}
    report_md = (report_md or '').strip()
    if not report_md:
        return out

    built = _rust_call(
        'build_checkpoint_messages',
        {'report_md': report_md, 'ui_lang': ui_lang},
    )
    if not built:
        logger.info('[Paper:Checkpoints] report too short for section cards — hash=%s', phash)
        return out
    headings = built['headings']
    messages = built['messages']

    abort_signal = AbortSignal.from_callback(abort)
    usage_acc = {'prompt_tokens': 0, 'completion_tokens': 0,
                 'cache_read_tokens': 0, 'cache_write_tokens': 0,
                 'reasoning_tokens': 0}

    def _acc(usage):
        if not isinstance(usage, dict):
            return
        try:
            from lib.cost import normalize_usage as _nu
            _n = _nu(usage)
            usage_acc['prompt_tokens'] += _n['input']
            usage_acc['completion_tokens'] += _n['output']
            usage_acc['cache_read_tokens'] += _n['cache_read']
            usage_acc['cache_write_tokens'] += _n['cache_write']
            usage_acc['reasoning_tokens'] += _n['thinking']
        except Exception as e:
            logger.debug('[Paper:Checkpoints] usage accumulate failed: %s', e)

    def _dispatch(msgs, *, temperature, max_tokens, prefix):
        buf = {'content': ''}

        def _on_content(text):
            buf['content'] += text

        from lib.llm.stream_result import require_verified_provider_stream_result
        stream_result = require_verified_provider_stream_result(dispatch_stream(
            msgs,
            on_content=_on_content,
            abort_check=abort_signal.is_set,
            prefer_model=model or None,
            strict_model=bool(model),
            capability='text',
            max_tokens=max_tokens,
            temperature=temperature,
            thinking_enabled=False,
            log_prefix=prefix,
        ), context='paper checkpoint generation')
        _msg = stream_result.message
        usage = stream_result.usage
        _acc(usage)
        content = buf['content'] or (_msg.get('content') if isinstance(_msg, dict) else '')
        return content

    try:
        content = _dispatch(messages, temperature=_TEMPERATURE,
                            max_tokens=_MAX_TOKENS, prefix='[Paper:Checkpoints]')
        cards = _parse_json_obj(content)
        if not cards:
            logger.info('[Paper:Checkpoints] unparseable reply — one-shot repair re-ask')
            repair = list(messages)
            repair.append({'role': 'assistant', 'content': (content or '')[:6000]})
            from lib.tasks_pkg.context_composer import append_injection
            append_injection(repair, 'paper_output_repair',
                           'Your previous reply could not be parsed as JSON. Reply with ONLY '
                           'the single JSON object described earlier — starting with { and '
                           'ending with } and nothing else.')
            content = _dispatch(repair, temperature=0.0,
                                max_tokens=_REPAIR_MAX_TOKENS,
                                prefix='[Paper:Checkpoints:Repair]')
            cards = _parse_json_obj(content)
    except AbortedError:
        logger.info('[Paper:Checkpoints] aborted — hash=%s', phash)
        return out
    except Exception as e:
        logger.error('[Paper:Checkpoints] dispatch failed hash=%s: %s', phash, e, exc_info=True)
        out['llmError'] = True
        return out

    out['usage'] = dict(usage_acc)

    items = _rust_call(
        'filter_and_anchor_checkpoints',
        {
            'cards': sanitize_json(cards if isinstance(cards, list) else []),
            'headings': headings,
            'max_cards': _MAX_CARDS,
        },
    )
    out['items'] = items
    logger.info('[Paper:Checkpoints] hash=%s — %d/%d cards anchored', phash,
                len(items), len(cards) if isinstance(cards, list) else 0)

    if persist and items:
        try:
            from lib.paper.artifact_repository import (
                PaperArtifactRepository,
                PaperReport,
            )
            meta = {'kind': 'checkpoints', 'v': 2, 'items': items,
                    'usage': out['usage']}
            report_text = _rust_call(
                'render_checkpoints_markdown',
                {'items': items, 'ui_lang': ui_lang},
            )
            PaperArtifactRepository(user_id).put_report(
                PaperReport(
                    paper_hash=phash,
                    lang=checkpoints_lang_key(ui_lang),
                    report=report_text,
                    model=model or '',
                    meta=meta,
                    created_at=int(time.time()),
                ),
                command_id=f'paper.checkpoints.upsert:{uuid.uuid4().hex}',
            )
            out['persisted'] = True
            logger.info('[Paper:Checkpoints] Persisted — hash=%s key=%s %d cards',
                        phash, checkpoints_lang_key(ui_lang), len(items))
        except Exception as e:
            logger.warning('[Paper:Checkpoints] persist failed hash=%s: %s', phash, e)
    return out
