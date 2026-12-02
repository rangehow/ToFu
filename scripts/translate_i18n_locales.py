#!/usr/bin/env python3
"""Translate derived UI locales from the source catalogs through Tofu's LLM API.

Thin CLI & model-client driver backed by ``tofu-ops-tools`` (`scripts.translate_i18n_locales.*`).
"""

from __future__ import annotations

import argparse
import collections
import concurrent.futures
import dataclasses
import hashlib
import json
import os
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

I18N_DIR = ROOT / 'frontend' / 'src' / 'i18n'
MANIFEST_PATH, LOCALE_DIR = I18N_DIR / 'languages.json', I18N_DIR / 'locales'
GLOSSARY_PATH = I18N_DIR / 'translation-glossary.json'
FINGERPRINTS_PATH = I18N_DIR / 'translation-sources.json'
BATCH_ENTRY_LIMIT, MAX_OUTPUT_TOKENS, TRANSLATE_ATTEMPTS = 60, 32000, 3
REQUEST_ATTEMPTS, REQUEST_TIMEOUT_S = 6, 900
LANGUAGE_POLICIES: dict[str, dict[str, Any]] = {code: {} for code in ('ja', 'ko', 'fr', 'de', 'ru')}


class TranslationToolError(RuntimeError):
    """A precondition or model exchange failed in a way the operator must fix."""


@dataclasses.dataclass(frozen=True)
class Language:
    code: str
    tag: str
    name: str
    english_name: str


@dataclasses.dataclass(frozen=True)
class Manifest:
    languages: tuple[Language, ...]
    sources: tuple[str, ...]
    fallback: str

    def language(self, code: str) -> Language:
        return next(lang for lang in self.languages if lang.code == code)

    @property
    def derived(self) -> tuple[Language, ...]:
        return tuple(lang for lang in self.languages if lang.code not in self.sources)


@dataclasses.dataclass
class Plan:
    work: dict[str, list[str]]
    reasons: dict[str, collections.Counter]
    extras: dict[str, list[str]]


@dataclasses.dataclass
class BatchResult:
    language: str
    accepted: dict[str, str] = dataclasses.field(default_factory=dict)
    failed: dict[str, list[str]] = dataclasses.field(default_factory=dict)
    review_changes: dict[str, dict] = dataclasses.field(default_factory=dict)
    source_issues: dict[str, str] = dataclasses.field(default_factory=dict)


def _call(op: str, payload: dict[str, Any]) -> Any:
    from tofu_db import _ops_rust_bridge

    try:
        return _ops_rust_bridge.call(f'scripts.translate_i18n_locales.{op}', payload)
    except _ops_rust_bridge.RustRpcError as error:
        if error.error_type == 'TranslationToolError':
            raise TranslationToolError(error.message) from None
        raise


def _mdict(manifest: Manifest) -> dict[str, Any]:
    return {'languages': [dataclasses.asdict(l) for l in manifest.languages],
            'sources': list(manifest.sources), 'fallback': manifest.fallback}


def validate_translation(language: str, text: object, source_values: dict[str, str],
                         fallback: str) -> tuple[list[str], list[str]]:
    res = _call('validate_translation', {
        'language': language, 'source_values': source_values, 'fallback': fallback,
        'text': text if isinstance(text, (str, int, float, bool)) or text is None else None,
    })
    return res['errors'], res['warnings']


def source_fingerprint(key: str, sources: dict[str, dict[str, str]], manifest: Manifest) -> str:
    return _call('source_fingerprint', {'key': key, 'sources': sources, 'manifest': _mdict(manifest)})


def parse_json_object(text: str) -> dict:
    return _call('parse_json_object', {'text': text})


def plan_work(manifest: Manifest, keys: list[str], sources: dict, derived: dict,
              fingerprints: dict[str, str], forced: set[str], languages: list[Language]) -> Plan:
    raw = _call('plan_work', {
        'manifest': _mdict(manifest), 'keys': keys, 'sources': sources, 'derived': derived,
        'fingerprints': fingerprints, 'forced': sorted(forced), 'languages': [l.code for l in languages],
    })
    return Plan(raw['work'], {c: collections.Counter(v) for c, v in raw['reasons'].items()}, raw['extras'])


def report_check(manifest: Manifest, plan: Plan) -> int:
    res = _call('report_check', {
        'manifest': _mdict(manifest),
        'plan': {'work': plan.work, 'reasons': {k: dict(v) for k, v in plan.reasons.items()}, 'extras': plan.extras},
    })
    if res['stdout']:
        print(res['stdout'])
    if res['stderr']:
        print(res['stderr'], file=sys.stderr)
    return int(res['exit_code'])


def make_batches(keys: list[str], sources: dict, manifest: Manifest) -> list[list[str]]:
    return _call('make_batches', {'keys': keys, 'sources': sources, 'manifest': _mdict(manifest)})


def make_chains(batches: list[list[str]]) -> list[list[list[str]]]:
    return _call('make_chains', {'batches': batches})


class ChatClient:
    def __init__(self, api_url: str, token: str | None, cache_dir: Path, log=None) -> None:
        self.endpoint, self.token, self.cache_dir = api_url.rstrip('/') + '/v1/chat/completions', token, cache_dir
        self.log = log or (lambda _m: None)
        cache_dir.mkdir(parents=True, exist_ok=True)

    def complete_json(self, model: str, system: str, user: str) -> dict:
        body = json.dumps({'model': model, 'max_tokens': MAX_OUTPUT_TOKENS, 'temperature': 0,
                           'messages': [{'role': 'system', 'content': system}, {'role': 'user', 'content': user}]},
                          ensure_ascii=False, sort_keys=True).encode('utf-8')
        cache = self.cache_dir / (hashlib.sha256(body).hexdigest() + '.txt')
        if cache.exists():
            return parse_json_object(cache.read_text(encoding='utf-8'))
        headers = {'Content-Type': 'application/json', **({'Authorization': f'Bearer {self.token}'} if self.token else {})}
        last_error = ''
        for attempt in range(REQUEST_ATTEMPTS):
            if attempt:
                self.log(f'{model}: retry {attempt}/{REQUEST_ATTEMPTS - 1} after {last_error[:160]}')
                time.sleep(min(120, 5 * 2 ** (attempt - 1)))
            try:
                with urllib.request.urlopen(urllib.request.Request(self.endpoint, data=body, headers=headers, method='POST'),
                                            timeout=REQUEST_TIMEOUT_S) as resp:
                    data = json.loads(resp.read().decode('utf-8'))
            except urllib.error.HTTPError as error:
                last_error = f'HTTP {error.code}: {error.read().decode("utf-8", "replace")[:300]}'
                if error.code in (408, 409, 425, 429) or error.code >= 500:
                    continue
                raise TranslationToolError(f'{model}: {last_error}') from error
            except (urllib.error.URLError, TimeoutError, OSError, ValueError) as error:
                last_error = f'{type(error).__name__}: {error}'
                continue
            try:
                extracted = _call('extract_reply_json', {'data': data})
            except TranslationToolError as error:
                last_error = str(error)
                continue
            cache.write_text(extracted['content'], encoding='utf-8')
            return extracted['value']
        raise TranslationToolError(f'{model}: request failed after {REQUEST_ATTEMPTS} attempts: {last_error}')


class Translator:
    def __init__(self, *, manifest: Manifest, keys: list[str], sources: dict, derived: dict,
                 glossary: dict, usage: dict, client: ChatClient, model: str, review_model: str, log) -> None:
        self.manifest, self._mraw, self.keys = manifest, _mdict(manifest), list(keys)
        self.sources, self.derived, self.glossary, self.usage = sources, derived, glossary, usage
        self.client, self.model, self.review_model, self.log = client, model, review_model, log
        self._lock = threading.Lock()

    def _ctx(self, code: str) -> dict[str, Any]:
        with self._lock:
            existing = dict(self.derived.get(code, {}))
        return {'manifest': self._mraw, 'language': code, 'keys': self.keys, 'sources': self.sources,
                'derived_for_lang': existing, 'glossary': self.glossary, 'usage': self.usage}

    def run_chain(self, language: Language, batches: list[list[str]]) -> list[BatchResult]:
        results = []
        for batch in batches:
            res = self.run_batch(language, batch)
            with self._lock:
                self.derived.setdefault(language.code, {}).update(res.accepted)
            self.log(f'[{language.code}] {batch[0].split(".", 1)[0]}: {len(res.accepted)} ok, '
                     f'{len(res.review_changes)} revised, {len(res.failed)} failed')
            results.append(res)
        return results

    def run_batch(self, language: Language, batch: list[str]) -> BatchResult:
        res, translations, remaining, problems = BatchResult(language.code), {}, list(batch), {}
        for attempt in range(TRANSLATE_ATTEMPTS):
            if not remaining:
                break
            step = _call('plan_translate_step', {**self._ctx(language.code), 'remaining': remaining, 'problems': problems})
            try:
                reply = self.client.complete_json(self.model, step['system'], step['user'])
            except TranslationToolError as err:
                self.log(f'[{language.code}] translate attempt {attempt + 1} failed: {err}')
                continue
            proc = _call('process_translate_reply', {
                'manifest': self._mraw, 'language': language.code, 'keys': self.keys,
                'sources': self.sources, 'remaining': remaining, 'reply': reply,
            })
            res.source_issues.update(proc['source_issues'])
            translations.update(proc['accepted'])
            problems.update(proc['problems'])
            remaining = proc['next_remaining']
        for key in remaining:
            res.failed[key] = problems.get(key, ['no reply'])
        reviewed = [k for k in batch if k in translations]
        if reviewed:
            self._review(language.code, reviewed, translations, res)
        res.accepted = {k: translations[k] for k in batch if k in translations}
        return res

    def _review(self, code: str, keys: list[str], translations: dict[str, str], res: BatchResult) -> None:
        rev = _call('plan_review_step', {**self._ctx(code), 'batch_keys': keys, 'translations': translations})
        try:
            findings = self.client.complete_json(self.review_model, rev['system'], rev['user'])
        except TranslationToolError as err:
            self.log(f'[{code}] review failed: {err}')
            for k in keys:
                res.failed[k], _ = [f'review failed: {err}'], translations.pop(k, None)
            return
        adj = _call('plan_adjudicate_step', {**self._ctx(code), 'translations': translations, 'findings': findings})
        if not adj['flagged']:
            return
        try:
            decisions = self.client.complete_json(self.model, adj['system'], adj['user'])
        except TranslationToolError as err:
            self.log(f'[{code}] adjudication failed: {err}')
            for k in adj['flagged']:
                res.failed[k], _ = [f'adjudication failed: {err}'], translations.pop(k, None)
            return
        applied = _call('apply_adjudication', {
            'manifest': self._mraw, 'language': code, 'sources': self.sources,
            'translations': translations, 'flagged': adj['flagged'], 'decisions': decisions,
        })
        translations.clear()
        translations.update(applied['translations'])
        res.review_changes.update(applied['review_changes'])


def _fill_glossary(glossary: dict, mraw: dict, codes: list[str], sources: dict,
                   client: ChatClient, model: str, review_model: str, log) -> tuple[dict, bool]:
    changed = False
    for code in codes:
        plan = _call('glossary_plan', {'glossary': glossary, 'manifest': mraw, 'language': code, 'sources': sources})
        if not plan['pending']:
            continue
        log(f'[{code}] glossary: {len(plan["pending"])} term(s)')
        rev = _call('glossary_review_step', {
            'rows': plan['rows'], 'proposals': client.complete_json(model, plan['system'], plan['translate_user']),
        })
        adj = _call('glossary_adjudicate_step', {
            'rows': plan['rows'], 'proposals': rev['proposals'],
            'findings': client.complete_json(review_model, plan['review_system'], rev['user']),
        })
        decisions = client.complete_json(model, plan['adjudicate_system'], adj['user']) if adj['flagged'] else {}
        applied = _call('glossary_apply', {'glossary': glossary, 'language': code, 'pending': plan['pending'],
                                           'proposals': rev['proposals'], 'decisions': decisions})
        glossary, changed = applied['glossary'], changed or bool(applied['changed'])
    return glossary, changed


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    p.add_argument('--check', action='store_true')
    p.add_argument('--model')
    p.add_argument('--review-model')
    p.add_argument('--languages', default='')
    p.add_argument('--keys', default='')
    p.add_argument('--api-url', default=f"http://127.0.0.1:{os.environ.get('PORT') or 15000}")
    p.add_argument('--api-token-env', default='')
    p.add_argument('--jobs', type=int, default=8)
    p.add_argument('--cache-dir', default=str(Path(tempfile.gettempdir()) / 'tofu-i18n-translate'))
    p.add_argument('--report', default='')
    args = p.parse_args(argv)

    st = _call('load_repo_state', {'i18n_dir': str(I18N_DIR), 'languages_arg': args.languages, 'keys_arg': args.keys})
    manifest = Manifest(tuple(Language(e['code'], e['tag'], e['name'], e['english_name'])
                              for e in st['manifest']['languages']),
                        tuple(st['manifest']['sources']), st['manifest']['fallback'])
    languages = [manifest.language(c) for c in st['languages']]
    plan = plan_work(manifest, st['keys'], st['sources'], st['derived'], st['fingerprints'], set(st['forced']), languages)
    if args.check:
        return report_check(manifest, plan)
    if not args.model or not args.review_model:
        p.error('--model and --review-model are required to translate')

    lock = threading.Lock()
    log = lambda msg: (lock.acquire(), print(msg, file=sys.stderr, flush=True), lock.release())  # noqa: E731
    token = os.environ.get(args.api_token_env) if args.api_token_env else None
    client = ChatClient(args.api_url, token, Path(args.cache_dir), log)
    glossary, changed = _fill_glossary(_call('load_json', {'path': str(GLOSSARY_PATH)}), st['manifest'],
                                       st['languages'], st['sources'], client, args.model, args.review_model, log)
    if changed:
        _call('write_json_atomic', {'path': str(GLOSSARY_PATH), 'value': glossary})
    translator = Translator(
        manifest=manifest, keys=st['keys'], sources=st['sources'],
        derived={c: dict(cat) for c, cat in st['derived'].items()}, glossary=glossary,
        usage=_call('build_usage_index', {'root': str(ROOT), 'keys': st['keys']}),
        client=client, model=args.model, review_model=args.review_model, log=log)
    sched = _call('schedule_chains', {'manifest': st['manifest'], 'sources': st['sources'],
                                      'work': plan.work, 'languages': st['languages']})
    log(f'{sched["total_translations"]} translations in {sched["total_batches"]} batches / {sched["total_chains"]} chains')
    results: list[BatchResult] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
        futs = [pool.submit(translator.run_chain, manifest.language(it['language']), it['chain']) for it in sched['chains']]
        for done, fut in enumerate(concurrent.futures.as_completed(futs), 1):
            results.extend(fut.result())
            log(f'chains done: {done}/{len(futs)}')
    _call('write_results', {
        'i18n_dir': str(I18N_DIR), 'manifest': st['manifest'], 'keys': st['keys'], 'sources': st['sources'],
        'derived': st['derived'], 'fingerprints': st['fingerprints'], 'plan_work': plan.work,
        'results': [{'language': r.language, 'accepted': r.accepted} for r in results], 'languages': st['languages'],
    })
    if args.report:
        _call('write_run_report', {'path': args.report, 'results': [dataclasses.asdict(r) for r in results]})
    failed = {f'{r.language}:{k}': errs for r in results for k, errs in r.failed.items()}
    for name, errs in sorted(failed.items()):
        log(f'FAILED {name}: {"; ".join(errs)}')
    return 1 if failed else 0


if __name__ == '__main__':
    try:
        sys.exit(main())
    except TranslationToolError as error:
        print(f'translate_i18n_locales: {error}', file=sys.stderr)
        sys.exit(2)
