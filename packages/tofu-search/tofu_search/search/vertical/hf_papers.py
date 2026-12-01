"""Hugging Face Daily Papers vertical — trending/curated AI papers (Rust parser)."""

import json
import re
from concurrent.futures import as_completed
from datetime import datetime, timedelta, timezone
from importlib import import_module

from tofu_search._rust_bridge import bridge as _rb
from tofu_search._worker_executor import DemandThreadPoolExecutor as ThreadPoolExecutor
from tofu_search.search.vertical.base import _HEADERS, _TIMEOUT, logger

base = import_module('tofu_search.search.vertical.base')

TYPE = 'hf_papers'
DOMAIN = 'academic'

_TRIGGER_RE = re.compile(
    r'\b(?:hugging\s*face|hf)\s+(?:daily\s+)?papers?\b'
    r'|\b(?:daily|trending|hot|latest|recent)\s+(?:ai\s+|ml\s+|research\s+)?papers?\b',
    re.IGNORECASE,
)
_STOPWORDS_RE = re.compile(
    r'\b(?:hugging\s*face|hf|daily|trending|hot|latest|recent|weekly|monthly|'
    r'this|past|week|month|day|days|papers?|on|about|for|the|in|ai|ml|research|'
    r'\d+)\b',
    re.IGNORECASE,
)


def detect(q):
    """Detect a Hugging Face Daily Papers intent. Returns tuple or None."""
    if not _TRIGGER_RE.search(q):
        return None
    period = 'day'
    if re.search(r'\b(this\s+)?week|weekly|past\s+7\s+days?\b', q, re.IGNORECASE):
        period = 'week'
    elif re.search(r'\b(this\s+)?month|monthly|past\s+30\s+days?\b', q, re.IGNORECASE):
        period = 'month'
    topic = re.sub(r'\s+', ' ', _STOPWORDS_RE.sub(' ', q).strip())
    return (TYPE, topic, {'period': period})


def search(identifier, params):
    """HF Daily Papers: trending/curated papers by topic or period."""
    period = (params or {}).get('period', 'day')
    topic = (identifier or '').strip()

    try:
        records = []
        if topic:
            resp = base.http_get(
                'https://huggingface.co/api/papers/search',
                params={'q': topic},
                headers=_HEADERS,
                timeout=_TIMEOUT,
            )
            if not resp.ok:
                logger.warning('[Vertical] HF search HTTP %d for %r', resp.status_code, topic)
                return None
            records = resp.json() or []
            heading = f'## Hugging Face Papers — "{topic}"'
        else:
            days = {'day': 1, 'week': 7, 'month': 30}.get(period, 1)
            today = datetime.now(timezone.utc).date()
            dates = [(today - timedelta(days=i)).isoformat() for i in range(days)]

            def _one_day(date_str):
                r = base.http_get(
                    'https://huggingface.co/api/daily_papers',
                    params={'date': date_str, 'limit': 50},
                    headers=_HEADERS,
                    timeout=_TIMEOUT,
                )
                return r.json() if r.ok else []

            with ThreadPoolExecutor(max_workers=min(8, max(1, days))) as pool:
                futs = [pool.submit(_one_day, d) for d in dates]
                for fut in as_completed(futs):
                    try:
                        records.extend(fut.result() or [])
                    except Exception as e:
                        logger.debug('[Vertical] HF daily_papers day fetch failed: %s', e)
            heading = f'## Hugging Face Daily Papers — past {period} ({len(records)} papers)'

        if not records:
            return None

        parsed = _rb.call(
            'parse-vertical',
            {
                'kind': 'hf_papers',
                'sort_by_upvotes': not bool(topic),
                'heading': heading,
                'body': json.dumps(records, ensure_ascii=False),
                'max_results': 15,
            },
        )
        papers = parsed.get('papers') or []
        if not papers:
            return None
        items = [
            {
                'title': p['title'],
                'snippet': (p.get('summary') or '')[:240],
                'url': p['url'],
                'arxiv_id': p['id'],
                'upvotes': p['upvotes'],
                'type': TYPE,
                'source': 'Hugging Face Papers',
            }
            for p in papers
        ]
        return {
            'domain': DOMAIN,
            'type': TYPE,
            'identifier': topic or period,
            'content': parsed['content'],
            'source': 'Hugging Face Papers',
            'items': items,
        }
    except Exception as e:
        logger.warning('[Vertical] HF Papers lookup failed for %r: %s', identifier, e)
        return None
