"""lib/design_sys/visual_qa.py — multimodal visual QA (Rust-backed core)."""

from __future__ import annotations

import base64
import os

from lib.error_envelope._rust_bridge import call as _call
from lib.log import get_logger

logger = get_logger(__name__)
__all__ = ['QA_CHECKLIST', 'visual_qa_available', 'screenshot_composition', 'qa_compare',
           'resolve_visual_qa_model', 'qa_frame_input_sha256', 'qa_frame',
           'load_visual_qa_cache', 'cached_visual_qa_result',
           'remember_visual_qa_result', 'findings_text']

_MAX_QA_IMAGE_BYTES = 16 * 1024 * 1024
_CONST_ATTRS = frozenset({'QA_CHECKLIST', '_QA_PROMPT_ZH', '_COMPARE_PROMPT_ZH',
                          '_MAX_REVIEW_CONTEXT_CHARS', '_QA_INPUT_VERSION', '_QA_OUTPUT_ALLOWANCE'})


def __getattr__(name: str):
    if name in _CONST_ATTRS:
        c, g = _call('ds_vqa_constants'), globals()
        g['QA_CHECKLIST'] = tuple((a, b) for a, b in c['qa_checklist'])
        g['_QA_PROMPT_ZH'], g['_COMPARE_PROMPT_ZH'] = c['qa_prompt_zh'], c['compare_prompt_zh']
        g['_MAX_REVIEW_CONTEXT_CHARS'] = c['max_review_context_chars']
        g['_QA_INPUT_VERSION'], g['_QA_OUTPUT_ALLOWANCE'] = c['qa_input_version'], c['qa_output_allowance']
        return g[name]
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def _theme_payload(theme) -> dict | None:
    return None if theme is None else {'label': theme.label, 'colors': dict(theme.colors)}


def visual_qa_available() -> tuple:
    try:
        import playwright.sync_api  # noqa: F401
    except Exception as e:
        logger.debug('[VisualQA] playwright unavailable: %s', e)
        return False, f'playwright unavailable: {e}'
    return (True, '') if _vision_model() else (False, 'no vision-capable model slot in the dispatcher')


def _vision_model() -> str:
    try:
        from lib.llm_dispatch.factory import get_dispatcher
        for slot in getattr(get_dispatcher(), 'slots', []) or []:
            try:
                if 'vision' in (getattr(slot, 'capabilities', None) or ()):
                    return getattr(slot, 'model', '') or ''
            except Exception as e:
                logger.debug('[VisualQA] slot capability probe failed: %s', e)
    except Exception as e:
        logger.debug('[VisualQA] dispatcher probe failed: %s', e)
    return ''


def resolve_visual_qa_model(preferred: str = '') -> str:
    return str(preferred or '').strip() or _vision_model()


def _qa_prompt(theme, subject: str, review_context: str = '', lang: str = 'zh') -> str:
    return str(_call('ds_vqa_build_qa_prompt', {
        'theme': _theme_payload(theme), 'subject': subject,
        'review_context': str(review_context or ''), 'lang': lang or 'zh',
    }))


def _qa_input_sha256(prompt: str, model: str, raw_image: bytes) -> str:
    return str(_call('ds_vqa_input_sha256', {
        'prompt': prompt, 'model': model, 'raw_image_b64': base64.b64encode(raw_image).decode('ascii'),
    }))


def qa_frame_input_sha256(image_path: str, *, theme=None, subject: str = '视频帧',
                          model: str = '', review_context: str = '', lang: str = 'zh') -> str:
    resolved_model = resolve_visual_qa_model(model)
    if not resolved_model:
        raise ValueError('no vision-capable model slot')
    return str(_call('ds_vqa_prepare_frame', {
        'image_path': image_path, 'theme': _theme_payload(theme), 'subject': subject,
        'model': resolved_model, 'review_context': str(review_context or ''), 'lang': lang or 'zh',
        'max_image_bytes': int(_MAX_QA_IMAGE_BYTES), 'include_data_uri': False, 'strict_errors': True,
    })['input_sha256'])


def screenshot_composition(scene_dir: str, out_path: str, *, width: int = 0, height: int = 0,
                           settle_ms: int = 500, timeout_ms: int = 20000) -> str:
    from playwright.sync_api import sync_playwright
    try:
        import chromium_env
        chromium_env.ensure_chromium_env(os.environ)
    except Exception as e:
        logger.debug('[VisualQA] chromium_env shim unavailable: %s', e)
    index = os.path.abspath(os.path.join(scene_dir, 'index.html'))
    geo = _call('ds_vqa_composition_geometry', {'index_path': index, 'width': int(width), 'height': int(height)})
    with sync_playwright() as p:
        browser = p.chromium.launch()
        try:
            page = browser.new_page(viewport={'width': geo['width'], 'height': geo['height']})
            page.goto('file://' + index, wait_until='load', timeout=timeout_ms)
            page.wait_for_timeout(350)
            page.evaluate('() => { const t = window.__timelines || {};'
                          ' for (const k in t) { try { t[k].progress(1).pause(); } catch (e) {} } }')
            page.wait_for_timeout(settle_ms)
            page.screenshot(path=out_path)
        finally:
            browser.close()
    return out_path


def _check_vision_capability(model: str) -> str:
    try:
        from lib.model_info._capabilities import model_supports_vision
        if not model_supports_vision(model):
            return f'{model} has no vision capability'
    except Exception as e:
        logger.debug('[VisualQA] vision probe failed for %s: %s', model, e)
    return ''


def _dispatch_vlm(messages: list, *, model: str, label: str, abort_check,
                  max_429_attempts: int | None, owner_user_id: int | None, provider_pin_id: str):
    from lib.llm_dispatch.api import dispatch_chat
    from lib.llm_dispatch.provider_pin import provider_pin
    from lib.production.llm_policy import production_llm_dispatch_kwargs
    with provider_pin(provider_pin_id):
        return dispatch_chat(
            messages, max_tokens=None, temperature=0.1, prefer_model=model, strict_model=True,
            owner_user_id=owner_user_id,
            **production_llm_dispatch_kwargs(abort_check=abort_check, max_429_attempts=max_429_attempts),
            log_prefix=f'[VisualQA:{label}]')


def qa_frame(image_path: str, *, theme=None, label: str = '', subject: str = '视频帧',
             model: str = '', review_context: str = '', lang: str = 'zh', abort_check=None,
             max_429_attempts: int | None = None, owner_user_id: int | None = None,
             provider_pin_id: str = '') -> dict:
    """Run the checklist against one rendered frame/page image; never raises."""
    out = {'ok': False, 'skipped': False, 'reason': '', 'findings': [], 'has_blocker': False, 'summary': ''}
    if abort_check is not None and abort_check():
        return {**out, 'skipped': True, 'reason': 'aborted before visual QA'}
    if not os.path.isfile(image_path):
        return {**out, 'skipped': True, 'reason': f'frame image missing: {image_path}'}
    model = resolve_visual_qa_model(model)
    if not model:
        return {**out, 'skipped': True, 'reason': 'no vision-capable model slot'}
    cap_err = _check_vision_capability(model)
    if cap_err:
        return {**out, 'skipped': True, 'reason': cap_err}
    prep = _call('ds_vqa_prepare_frame', {
        'image_path': image_path, 'theme': _theme_payload(theme), 'subject': subject, 'model': model,
        'review_context': str(review_context or ''), 'lang': lang or 'zh',
        'max_image_bytes': int(_MAX_QA_IMAGE_BYTES), 'include_data_uri': True, 'strict_errors': False,
    })
    if not prep.get('ok'):
        return {**out, 'skipped': True, 'reason': str(prep.get('reason', ''))}
    out['input_sha256'] = prep['input_sha256']
    try:
        content, usage = _dispatch_vlm(
            prep['messages'], model=model, label=label, abort_check=abort_check,
            max_429_attempts=max_429_attempts, owner_user_id=owner_user_id, provider_pin_id=provider_pin_id)
    except Exception as e:
        if abort_check is not None and abort_check():
            return {**out, 'skipped': True, 'reason': 'aborted during visual QA'}
        logger.warning('[VisualQA] %s QA dispatch failed: %s', label, e)
        return {**out, 'reason': f'VLM dispatch failed: {e}'}
    if abort_check is not None and abort_check():
        return {**out, 'skipped': True, 'reason': 'aborted after visual QA'}
    final = _call('ds_vqa_finalize_frame', {
        'content': content or '', 'usage': usage if isinstance(usage, dict) else {},
        'input_sha256': prep['input_sha256'],
    }, sanitize=True)
    log_kind = final.pop('log_kind', '')
    if log_kind == 'cutoff':
        logger.warning('[VisualQA] %s %s', label, final['reason'])
    elif log_kind == 'unparseable':
        logger.warning('[VisualQA] %s reply not parseable: %.200s', label, content)
    else:
        logger.info('[VisualQA] %s: %d finding(s) (blocker=%s)', label, len(final['findings']), final['has_blocker'])
    return final


def qa_compare(before_path: str, after_path: str, findings: list, *, subject: str = '幻灯片页面',
               model: str = '', review_context: str = '', label: str = '', abort_check=None,
               max_429_attempts: int | None = None, owner_user_id: int | None = None,
               provider_pin_id: str = '') -> dict:
    """Judge each finding on a page's current and revised render together."""
    out = {'ok': False, 'reason': '', 'present': []}
    model = resolve_visual_qa_model(model)
    if not model or not findings:
        return {**out, 'reason': 'no vision-capable model slot' if not model else 'no findings'}
    cap_err = _check_vision_capability(model)
    if cap_err:
        return {**out, 'reason': cap_err}
    prep = _call('ds_vqa_prepare_compare', {
        'before_path': before_path, 'after_path': after_path, 'findings': list(findings),
        'subject': subject, 'review_context': str(review_context or ''), 'max_image_bytes': int(_MAX_QA_IMAGE_BYTES),
    }, sanitize=True)
    if not prep.get('ok'):
        return {**out, 'reason': str(prep.get('reason', ''))}
    try:
        content, _usage = _dispatch_vlm(
            prep['messages'], model=model, label=label or 'compare', abort_check=abort_check,
            max_429_attempts=max_429_attempts, owner_user_id=owner_user_id, provider_pin_id=provider_pin_id)
    except Exception as e:
        logger.warning('[VisualQA] %s comparison dispatch failed: %s', label, e)
        return {**out, 'reason': f'VLM dispatch failed: {e}'}
    verdict = _call('ds_vqa_parse_compare', {'content': content or '', 'count': len(findings)})
    if not verdict.get('ok'):
        logger.warning('[VisualQA] %s comparison incomplete: %.200s', label, content)
        return {**out, 'reason': str(verdict.get('reason', ''))}
    return {'ok': True, 'reason': '', 'present': [tuple(pair) for pair in verdict['present']]}


def load_visual_qa_cache(path: str, *, version: str, max_entries: int, max_bytes: int) -> dict:
    res = _call('ds_vqa_cache_load', {
        'path': path, 'version': version, 'max_entries': int(max_entries), 'max_bytes': int(max_bytes),
    })
    if res.get('warning'):
        logger.warning('[VisualQA] cache ignored at %s: %s', path, res['warning'])
    return res['cache']


def cached_visual_qa_result(row: dict | None, input_sha256: str, *, max_findings: int = 64) -> dict | None:
    return _call('ds_vqa_cache_lookup', {
        'row': row, 'input_sha256': input_sha256, 'max_findings': int(max_findings),
    }, sanitize=True)


def remember_visual_qa_result(cache: dict, path: str, key: str, input_sha256: str, result: dict, *,
                              max_entries: int, max_bytes: int, max_findings: int = 64) -> bool:
    res = _call('ds_vqa_cache_remember', {
        'cache': cache, 'path': path, 'key': key, 'input_sha256': input_sha256, 'result': result,
        'max_entries': int(max_entries), 'max_bytes': int(max_bytes), 'max_findings': int(max_findings),
    }, sanitize=True)
    if res.get('mutated'):
        cache['entries'] = res['entries']
    if res.get('warning'):
        logger.warning('[VisualQA] %s', res['warning'])
    return bool(res.get('saved'))


def _parse_findings(content: str) -> list | None:
    return _call('ds_vqa_parse_findings', {'content': content or ''})


def findings_text(findings: list, *, limit: int = 6) -> str:
    return str(_call('ds_vqa_findings_text', {'findings': list(findings or []), 'limit': int(limit)}, sanitize=True))
