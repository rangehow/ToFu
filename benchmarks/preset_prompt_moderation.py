#!/usr/bin/env python3
"""Preset-prompt assembly and gateway content-filter cost, with the model removed.

Responsibility: measure the two hot-path modules this benchmark owns —

* ``lib/tasks_pkg/system_prompt_base``: the built-in ("preset") static system
  prompt assembled once per Turn and carried in the message list;
* ``lib/llm_sanitize/_gateway.py``: the gateway blocked-term content filter
  applied to every model request for a gateway that declares it.

It reports p50/p95 per request class, proves byte stability (no timestamp,
random id or re-serialization), and shows the whole-history scan versus the
per-Turn ``TextMemo`` reuse that skips unchanged text on later rounds. No
storage, provider or model is contacted.

Usage::

    .venv/bin/python3 benchmarks/preset_prompt_moderation.py [--messages 200]
                                                             [--samples 60]

The default history is the deterministic synthetic shape from
``benchmarks/round_prep_body.py`` (real tool-result sizes). Run each compared
tree's copy in a fresh process with ``PYTHONPATH`` set to that tree.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import statistics
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from lib.llm_sanitize._gateway import _sanitize_messages  # noqa: E402
from lib.llm_sanitize.context_sections import (  # noqa: E402
    next_text_memo_round,
    text_memo_scope,
)
from lib.tasks_pkg.system_prompt_base import build_static_prompt  # noqa: E402

# Request classes the composer actually builds: chat (no project), attached
# project with the full file/shell toolset, the GPT-5.6 lean contract, and a
# no-tools chat. ``include_date``/``include_environment`` are False on the hot
# path (the composer renders them as per-turn tail blocks).
_STATIC_CASES = {
    'chat_full': dict(
        cwd='', is_git=False, model='claude-sonnet-4', has_real_tools=True,
        is_code_context=False,
        tool_names={'read_files', 'run_command', 'web_search', 'fetch_url'},
        tool_search_available=True, include_date=False,
        include_environment=False, profile='full'),
    'project_full': dict(
        cwd='/tmp/project', is_git=True, model='claude-sonnet-4',
        has_real_tools=True, is_code_context=True,
        tool_names={'read_files', 'write_file', 'edit_file', 'run_command',
                    'web_search', 'fetch_url', 'search_files', 'find_files'},
        tool_search_available=True, include_date=False,
        include_environment=False, profile='full'),
    'lean_gpt56': dict(
        cwd='/tmp/project', is_git=True, model='gpt-5.6',
        has_real_tools=True, is_code_context=True,
        tool_names={'read_files', 'run_command', 'web_search', 'fetch_url'},
        tool_search_available=True, include_date=False,
        include_environment=False, profile='lean'),
    'chat_no_tools': dict(
        cwd='', is_git=False, model='claude-sonnet-4', has_real_tools=False,
        is_code_context=False, include_date=False, include_environment=False,
        profile='full'),
}


def _p95(values: list[float]) -> float:
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(round(0.95 * (len(ordered) - 1))))]


def _timed(fn, samples: int) -> dict:
    values = []
    for _ in range(samples):
        started = time.perf_counter()
        fn()
        values.append((time.perf_counter() - started) * 1e3)
    return {'p50_ms': round(statistics.median(values), 3),
            'p95_ms': round(_p95(values), 3),
            'n': samples}


def measure_static_prompt(samples: int) -> dict:
    rows = {}
    for name, kwargs in _STATIC_CASES.items():
        text = build_static_prompt(**kwargs)
        again = build_static_prompt(**kwargs)
        encoded = text.encode('utf-8')
        rows[name] = {
            'bytes': len(encoded),
            'approx_tokens': len(encoded) // 4,
            'sha256': hashlib.sha256(encoded).hexdigest()[:16],
            'byte_identical_across_calls': text == again,
            'has_volatile_date': 'Current date:' in text,
            **_timed(lambda: build_static_prompt(**kwargs), samples),
        }
    return rows


def measure_gateway_sanitize(message_counts: list[int], samples: int) -> dict:
    from benchmarks.round_prep_body import synthetic_history

    rows = {}
    for count in message_counts:
        history = synthetic_history(count, 7)
        total_bytes = sum(len(json.dumps(message, ensure_ascii=False))
                          for message in history)
        clean = [dict(message) for message in history]
        sanitized_clean = _sanitize_messages([dict(message) for message in history])
        blocked = [dict(message) for message in history]
        blocked[-1]['content'] = (
            (blocked[-1].get('content') or '') + ' 习主席 FLG')
        sanitized_blocked = _sanitize_messages([dict(message) for message in blocked])
        raw_term = '习主席'
        blocked_text = sanitized_blocked[-1]['content']

        def _no_scope():
            _sanitize_messages([dict(message) for message in history])

        no_scope = _timed(_no_scope, samples)
        with text_memo_scope():
            _sanitize_messages([dict(message) for message in history])
            next_text_memo_round()

            def _steady():
                _sanitize_messages([dict(message) for message in history])

            counter = {'round': 0}

            def _one_new():
                counter['round'] += 1
                fresh = [dict(message) for message in history]
                fresh.append({'role': 'user',
                              'content': f'new round {counter["round"]} ' + 'x' * 2000})
                _sanitize_messages(fresh)

            rows[str(count)] = {
                'messages': count,
                'kib': round(total_bytes / 1024),
                'approx_tokens': total_bytes // 4,
                'clean_output_byte_identical': sanitized_clean == clean,
                'blocked_sample_still_filtered': (
                    raw_term not in blocked_text
                    and '习\u200b主席' in blocked_text),
                'blocked_output_sha256': hashlib.sha256(
                    blocked_text.encode('utf-8')).hexdigest()[:16],
                'no_scope': no_scope,
                'steady_reuse': _timed(_steady, samples),
                'one_new_message': _timed(_one_new, samples),
            }
    return rows


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument('--messages', default='50,200,800',
                        help='comma-separated synthetic history lengths')
    parser.add_argument('--samples', type=int, default=60)
    args = parser.parse_args()
    report = {
        'static_prompt': measure_static_prompt(args.samples),
        'gateway_sanitize': measure_gateway_sanitize(
            [int(value) for value in args.messages.split(',')], args.samples),
    }
    print(json.dumps(report, indent=2, ensure_ascii=False))
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
