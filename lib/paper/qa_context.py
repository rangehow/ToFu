"""Section-aware context assembly for paper Q&A — Rust-backed single path."""

from collections.abc import Mapping

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call, sanitize_json
from lib.paper.contracts import (
    PAPER_QA_HISTORY_MAX_CHARS,
    PAPER_QA_HISTORY_MAX_MESSAGES,
    PAPER_QA_HISTORY_MESSAGE_MAX_CHARS,
    PAPER_QA_SOURCE_CONTEXT_MAX_CHARS,
)

logger = get_logger(__name__)

_DEFAULT_SECTION_BUDGET = PAPER_QA_SOURCE_CONTEXT_MAX_CHARS
_FALLBACK_CHUNK_CHARS = 3500
_OMITTED_HISTORY_MARKER = '\n[… middle of message omitted …]\n'
_OMITTED_SECTIONS_MARKER = (
    '\n\n[… omitted sections not relevant to this question …]\n'
)


def _token_set(s):
    """Return bounded lexical units for Latin text and CJK questions."""
    if not isinstance(s, str) or not s:
        return set()
    return set(_rust_call('qa_token_set', {'text': s}))


def _allocate_source_budgets(paper_chars, report_chars, total_chars):
    """Split one cap between primary paper text and its derived report."""
    res = _rust_call(
        'allocate_source_budgets',
        {
            'paper_chars': max(0, int(paper_chars or 0)),
            'report_chars': max(0, int(report_chars or 0)),
            'total_chars': max(0, int(total_chars or 0)),
        },
    )
    return int(res['paper_budget']), int(res['report_budget'])


def _clip_history_content(content, max_chars):
    """Keep both ends of one dialogue message within an exact char cap."""
    return _rust_call(
        'clip_history_content',
        {'content': content, 'max_chars': int(max_chars)},
    )


def _normalize_history_for_rpc(history):
    if not isinstance(history, list):
        return None
    out = []
    for item in history:
        if isinstance(item, Mapping):
            out.append({str(k): sanitize_json(v) for k, v in item.items()})
        else:
            out.append(sanitize_json(item))
    return out


def _bounded_history(history):
    """Validate and newest-first admit recent dialogue under finite memory."""
    res = _rust_call(
        'bounded_history',
        {'history': _normalize_history_for_rpc(history)},
    )
    return res['history'], res['diag']


def split_into_sections(text):
    """Split parsed paper text into ``[{heading, body, text, index}]``."""
    return _rust_call('split_into_sections', {'text': text or ''})


def select_relevant_sections(question, sections, *, history=None,
                             budget_chars=_DEFAULT_SECTION_BUDGET,
                             always_keep_head=2):
    """Rank sections by overlap with the question + recent history, fill budget."""
    if not sections:
        return []
    return _rust_call(
        'select_relevant_sections',
        {
            'question': question or '',
            'sections': sanitize_json(list(sections)),
            'history': _normalize_history_for_rpc(list(history) if history is not None else None),
            'budget_chars': int(budget_chars),
            'always_keep_head': int(always_keep_head),
        },
    )


def _render_sections(sections, all_sections_count):
    """Render selected sections to a context string, flagging any omissions."""
    return _rust_call(
        'render_sections',
        {
            'sections': sanitize_json(list(sections)),
            'all_sections_count': int(all_sections_count),
        },
    )


def build_qa_messages(question, paper_text, report_md, *, history=None,
                      lang='en', section_budget=_DEFAULT_SECTION_BUDGET):
    """Build the message list for an agentic Q&A turn."""
    from .injection_guard import sanitize_paper_text
    from .prompts import date_anchor_clause

    sanitized_paper, inj_findings = sanitize_paper_text(paper_text)
    ui_lang = 'zh' if lang == 'zh' else 'en'
    date_clause = date_anchor_clause(ui_lang)

    res = _rust_call(
        'build_qa_messages',
        {
            'question': question,
            'paper_text': sanitized_paper or '',
            'report_md': report_md if isinstance(report_md, str) else '',
            'history': _normalize_history_for_rpc(history),
            'lang': lang,
            'section_budget': int(section_budget),
            'pre_sanitized': True,
            'inj_findings': list(inj_findings or []),
        },
    )
    messages = res['messages']
    diag = res['diag']

    # Preserve caller-level monkeypatch hooks on `lib.paper.prompts.date_anchor_clause`.
    if messages and messages[0].get('role') == 'system':
        sys_text = messages[0]['content']
        marker = '## 🛡️ '
        marker_idx = sys_text.find(marker)
        if marker_idx >= 0 and sys_text[:marker_idx] != date_clause:
            messages[0]['content'] = date_clause + sys_text[marker_idx:]
            diag['system_chars'] = len(messages[0]['content'])

    logger.info('[Paper:QA] Built messages — paper sections %d/%d (%d chars), '
                'report sections %d/%d (%d chars), history=%d/%d chars, '
                'system=%d chars',
                diag['n_sections_selected'], diag['n_sections_total'],
                diag['paper_source_chars'], diag['report_sections_selected'],
                diag['report_sections_total'], diag['report_source_chars'],
                diag['history_messages'], diag['history_chars'],
                diag['system_chars'])
    return messages, diag
