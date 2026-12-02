"""lib/slides/author.py — per-page authoring loop (single-path pure Rust validation & prompt engine)."""

from __future__ import annotations

from dataclasses import dataclass
import os
import re

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['AuthorPromptContext', 'author_page', 'author_page_input_sha256',
           'fallback_page', 'PAGE_STYLES_DOC',
           'prepare_author_prompt_context']

_MAX_ROUNDS = 3
_MAX_TOKENS = 6000
_AUTHOR_INPUT_VERSION = 'slide-page-author-v5-coverage'
_TAG_RE = re.compile(r'<(?:[A-Za-z]|/[A-Za-z]|[!?])[^>]*>')

PAGE_STYLES_DOC = """\
- $title    页标题(判断句/问句,大字号,结构色)
- $body     正文(可读字号,墨色)
- $caption  辅助/来源/页脚(小字号,辅助色,可加字距)
- $bignum   巨型数字(强调色,特大字号)
"""


@dataclass(frozen=True)
class AuthorPromptContext:
    """Immutable deck-level prompt material shared by page workers."""

    theme: object
    theme_block: str
    bible_excerpt: str
    cheatsheet: str


def _llm(messages, *, max_tokens: int, model: str | None = None,
         abort_check=None, max_429_attempts: int | None = None,
         owner_user_id: int | None = None, provider_pin_id: str = ''):
    from lib.llm_dispatch.api import dispatch_chat
    from lib.llm_dispatch.provider_pin import provider_pin
    from lib.production.llm_policy import production_llm_dispatch_kwargs
    with provider_pin(provider_pin_id):
        return dispatch_chat(
            messages, max_tokens=max_tokens, temperature=0.35,
            prefer_model=model, strict_model=bool(model),
            owner_user_id=owner_user_id,
            **production_llm_dispatch_kwargs(
                abort_check=abort_check,
                max_429_attempts=max_429_attempts),
            log_prefix='[Slides:author]')


def _validate_page_text(deck, page_path: str, text: str,
                        brief: dict | None = None, *, lang: str = '') -> list:
    """Validate ONE page's YAML in the deck's context. Findings, zero-LLM."""
    import yaml
    try:
        data = yaml.safe_load(text)
    except yaml.YAMLError as e:
        logger.debug('[Slides] page YAML parse failed (author will see the '
                     'finding): %s', e)
        return [f'YAML 解析失败: {e}']
    return list(_rust_call('slides_author_validate_page_data', {
        'deck_title': str(deck.title or ''),
        'deck_size': [deck.width, deck.height],
        'deck_theme': deck.theme or {},
        'deck_root': str(deck.root or ''),
        'page_path': str(page_path or ''),
        'data': data,
        'brief': brief,
        'lang': str(lang or ''),
    }, sanitize=True))


def _legibility_findings(deck, elements: list) -> list[str]:
    return list(_rust_call('slides_author_legibility_findings', {
        'deck_width': deck.width,
        'theme': deck.theme or {},
        'elements': list(elements or []),
    }, sanitize=True))


def _raise_to_legibility_floor(deck, yaml_text: str) -> str:
    """Lift text set below the legibility floor up to it; zero-LLM."""
    import yaml
    try:
        data = yaml.safe_load(yaml_text)
    except yaml.YAMLError:
        return yaml_text
    res = _rust_call('slides_author_raise_to_legibility_floor', {
        'deck_width': deck.width,
        'theme': deck.theme or {},
        'data': data,
    }, sanitize=True)
    if not res.get('changed'):
        return yaml_text
    return yaml.safe_dump(res['data'], allow_unicode=True, sort_keys=False)


def _visible_text_values(data) -> list[str]:
    return list(_rust_call(
        'slides_author_visible_text_values', {'data': data or {}}, sanitize=True))


def _text_number_findings(brief: dict, data: dict, *, total: int) -> list[str]:
    return list(_rust_call('slides_author_text_number_findings', {
        'brief': brief or {},
        'data': data or {},
        'total': int(total),
    }, sanitize=True))


def _coverage_findings(brief: dict, data: dict) -> list[str]:
    return list(_rust_call('slides_author_coverage_findings', {
        'brief': brief or {},
        'data': data or {},
    }, sanitize=True))


def _series_colour_findings(data: dict) -> list[str]:
    return list(_rust_call(
        'slides_author_series_colour_findings', {'data': data or {}}, sanitize=True))


def _brief_evidence_text(brief: dict) -> str:
    return str(_rust_call(
        'slides_author_brief_evidence_text', {'brief': brief or {}}, sanitize=True))


def _brief_fidelity_findings(brief: dict, text: str, *, page_index: int,
                             total: int) -> list[str]:
    """Reject invented chart and text numbers absent from the evidence."""
    import yaml
    try:
        data = yaml.safe_load(text)
    except yaml.YAMLError:
        return []
    if not isinstance(data, dict):
        return []
    return list(_rust_call('slides_author_brief_fidelity_findings', {
        'brief': brief or {},
        'data': data,
        'total': int(total),
    }, sanitize=True))


def _claim_number_findings(seed_yaml: str, text: str) -> list[str]:
    """A repair may cut copy but never the numbers of the page's claim."""
    import yaml
    try:
        seed = yaml.safe_load(seed_yaml)
        data = yaml.safe_load(text)
    except yaml.YAMLError:
        return []
    if not isinstance(seed, dict) or not isinstance(data, dict):
        return []
    return list(_rust_call('slides_author_claim_number_findings', {
        'seed': seed,
        'data': data,
    }, sanitize=True))


def _extract_yaml(content: str) -> str:
    return str(_rust_call(
        'slides_author_extract_yaml', {'content': str(content or '')}))


def _shared_author_prompt_prefix(deck, total: int, theme_block: str,
                                 bible_excerpt: str, cheatsheet: str,
                                 lang: str) -> str:
    return str(_rust_call('slides_author_shared_prompt_prefix', {
        'deck_title': str(deck.title or ''),
        'deck_width': deck.width,
        'deck_height': deck.height,
        'total': int(total),
        'theme_block': str(theme_block or ''),
        'bible_excerpt': str(bible_excerpt or ''),
        'cheatsheet': str(cheatsheet or ''),
        'lang': str(lang or 'zh'),
    }))


def _build_prompt(deck, brief: dict, page_index: int, total: int,
                  theme_block: str, bible_excerpt: str, cheatsheet: str,
                  image_urls: list, lang: str) -> str:
    return str(_rust_call('slides_author_build_prompt', {
        'deck_title': str(deck.title or ''),
        'deck_width': deck.width,
        'deck_height': deck.height,
        'brief': brief or {},
        'page_index': int(page_index),
        'total': int(total),
        'theme_block': str(theme_block or ''),
        'bible_excerpt': str(bible_excerpt or ''),
        'cheatsheet': str(cheatsheet or ''),
        'image_urls': list(image_urls or []),
        'lang': str(lang or 'zh'),
    }, sanitize=True))


def prepare_author_prompt_context(deck, theme=None) -> AuthorPromptContext:
    """Resolve and read deck-level prompt material exactly once per batch."""
    from lib.design_sys.themes import design_bible_text, theme_prompt_block

    if theme is None:
        from lib.design_sys.themes import default_theme_id, get_theme
        theme = get_theme(default_theme_id('tech-engineering'))
    return AuthorPromptContext(
        theme=theme,
        theme_block=theme_prompt_block(theme),
        bible_excerpt=design_bible_text(theme.scenario, limit=3500),
        cheatsheet=_read_cheatsheet(deck),
    )


def _author_prompt(deck, brief: dict, page_index: int, total: int, *,
                   theme=None, image_urls: list | None = None,
                   lang: str = 'zh', extra_findings: list | None = None,
                   seed_yaml: str | None = None,
                   prompt_context: AuthorPromptContext | None = None):
    """Return ``(resolved_theme, exact_prompt)`` for authoring/checkpointing."""
    context = prompt_context or prepare_author_prompt_context(deck, theme)
    if theme is not None and context.theme != theme:
        raise ValueError('prompt_context theme does not match page theme')
    theme = context.theme
    prompt = str(_rust_call('slides_author_build_prompt', {
        'deck_title': str(deck.title or ''),
        'deck_width': deck.width,
        'deck_height': deck.height,
        'brief': brief or {},
        'page_index': int(page_index),
        'total': int(total),
        'theme_block': str(context.theme_block or ''),
        'bible_excerpt': str(context.bible_excerpt or ''),
        'cheatsheet': str(context.cheatsheet or ''),
        'image_urls': list(image_urls or []),
        'lang': str(lang or 'zh'),
        'extra_findings': (
            [str(f) for f in extra_findings] if extra_findings else None
        ),
        'seed_yaml': seed_yaml if seed_yaml else None,
    }, sanitize=True))
    return theme, prompt


def author_page_input_sha256(
        deck, brief: dict, page_index: int, total: int, *, theme=None,
        image_urls: list | None = None, lang: str = 'zh',
        model: str | None = None, max_rounds: int = _MAX_ROUNDS,
        extra_findings: list | None = None,
        seed_yaml: str | None = None,
        prompt_context: AuthorPromptContext | None = None) -> str:
    """Hash every prompt/policy input that can change one authored page."""
    _resolved_theme, prompt = _author_prompt(
        deck, brief, page_index, total, theme=theme,
        image_urls=image_urls, lang=lang, extra_findings=extra_findings,
        seed_yaml=seed_yaml, prompt_context=prompt_context)
    return str(_rust_call('slides_author_input_sha256', {
        'prompt': prompt,
        'model': str(model or ''),
        'max_rounds': int(max_rounds),
    }))


def author_page(deck, brief: dict, page_index: int, total: int, *,
                theme=None, image_urls: list | None = None, lang: str = 'zh',
                model: str | None = None, max_rounds: int = _MAX_ROUNDS,
                extra_findings: list | None = None,
                seed_yaml: str | None = None, abort_check=None,
                max_429_attempts: int | None = None,
                owner_user_id: int | None = None,
                provider_pin_id: str = '',
                prompt_context: AuthorPromptContext | None = None,
                layout_findings=None) -> dict:
    """Author one page. Returns ``{'ok', 'yaml', 'mode', 'rounds', 'findings'}``."""
    theme, prompt = _author_prompt(
        deck, brief, page_index, total, theme=theme,
        image_urls=image_urls, lang=lang, extra_findings=extra_findings,
        seed_yaml=seed_yaml, prompt_context=prompt_context)

    messages = [{'role': 'user', 'content': prompt}]
    findings: list = []
    measured = None
    for rnd in range(1, max_rounds + 1):
        if abort_check is not None and abort_check():
            return {'ok': False, 'yaml': seed_yaml or '', 'mode': 'aborted',
                    'rounds': rnd - 1, 'findings': ['aborted']}
        try:
            content, usage = _llm(messages, max_tokens=_MAX_TOKENS,
                                  model=model, abort_check=abort_check,
                                  max_429_attempts=max_429_attempts,
                                  owner_user_id=owner_user_id,
                                  provider_pin_id=provider_pin_id)
        except Exception as e:
            if abort_check is not None and abort_check():
                return {'ok': False, 'yaml': seed_yaml or '',
                        'mode': 'aborted', 'rounds': rnd - 1,
                        'findings': ['aborted']}
            logger.warning('[Slides] page %d author dispatch failed: %s',
                           page_index + 1, e)
            findings = [f'页面作者调用失败: {type(e).__name__}: {e}']
            break
        if abort_check is not None and abort_check():
            return {'ok': False, 'yaml': seed_yaml or '', 'mode': 'aborted',
                    'rounds': rnd, 'findings': ['aborted']}
        yaml_text = _raise_to_legibility_floor(
            deck, _extract_yaml(content or ''))
        findings = _validate_page_text(deck, f'pages/{page_index + 1:02d}.page',
                                       yaml_text, brief, lang=lang)
        if (usage or {}).get('finish_reason') == 'length':
            findings = ['输出在页面写完之前被截断。精简元素和文案，'
                        '输出一份完整的页面 YAML。']
        if not findings:
            findings.extend(_brief_fidelity_findings(
                brief, yaml_text, page_index=page_index, total=total))
        if not findings and seed_yaml:
            findings.extend(_claim_number_findings(seed_yaml, yaml_text))
        required_assets = [str(path) for path in
                           (brief.get('resolved_assets') or []) if path]
        missing_assets = [path for path in required_assets
                          if path not in yaml_text]
        if not findings and missing_assets:
            findings.append(
                '页面没有引用已经生成的本页主视觉: '
                + ', '.join(missing_assets)
                + '。必须用 image 元素实际放入页面,不能生成后丢弃。')
        if not findings and layout_findings is not None:
            findings = list(layout_findings(yaml_text))
            if findings:
                measured = {'yaml': yaml_text, 'findings': findings}
        if not findings:
            logger.info('[Slides] page %d authored in %d round(s)',
                        page_index + 1, rnd)
            return {'ok': True, 'yaml': yaml_text, 'mode': 'authored',
                    'rounds': rnd, 'findings': []}
        logger.info('[Slides] page %d round %d: %d finding(s), e.g. %.100s',
                    page_index + 1, rnd, len(findings), findings[0])
        messages = [
            {'role': 'user', 'content': prompt},
            {'role': 'assistant', 'content': content},
            {'role': 'user', 'content': (
                '校验发现以下问题,请修复后重新输出完整页面 YAML(只输出 '
                'YAML):\n' + '\n'.join(f'- {f}' for f in findings[:10]))},
        ]
    if measured is not None:
        return {'ok': True, 'yaml': measured['yaml'], 'mode': 'authored',
                'rounds': max_rounds, 'findings': measured['findings']}
    logger.warning('[Slides] page %d degraded to fallback after %d rounds',
                   page_index + 1, max_rounds)
    if seed_yaml:
        return {'ok': False, 'yaml': seed_yaml, 'mode': 'unchanged',
                'rounds': max_rounds, 'findings': findings}
    return {'ok': True, 'yaml': fallback_page(deck, brief, theme=theme),
            'mode': 'fallback', 'rounds': max_rounds, 'findings': findings}


def edit_page(deck_dir: str, page_index: int, instruction: str, *,
              lang: str = 'zh', model: str | None = None,
              max_rounds: int = 2, owner_user_id: int | None = None,
              tenant_id: str | None = None,
              export: bool = True) -> dict:
    """Chat-driven single-page edit: instruction → re-authored page → fresh
    preview + re-exported PPTX."""
    from lib.slides.pptd import parse_deck
    from lib.slides.render_png import render_page_png

    deck = parse_deck(os.path.join(deck_dir, 'deck.pptd'))
    if page_index < 0 or page_index >= len(deck.pages):
        return {'ok': False,
                'detail': f'page {page_index + 1} out of range '
                          f'(deck has {len(deck.pages)} pages)'}
    page = deck.pages[page_index]
    page_abs = os.path.join(deck_dir, page.path)
    try:
        with open(page_abs, encoding='utf-8') as f:
            current_yaml = f.read()
    except OSError as e:
        logger.warning('[Slides] edit_page cannot read %s: %s', page_abs, e)
        return {'ok': False, 'detail': f'cannot read page file: {e}'}

    from lib.design_sys.themes import (THEMES, design_bible_text, get_theme,
                                       theme_prompt_block)
    theme = None
    colors = (deck.theme or {}).get('colors') or {}
    for t in THEMES:
        if t.colors.get('primary') == colors.get('primary'):
            theme = t
            break
    if theme is None:
        from lib.design_sys.themes import classify_scenario, default_theme_id
        theme = get_theme(default_theme_id(classify_scenario(deck.title)))
    theme_block = theme_prompt_block(theme)
    bible = design_bible_text(theme.scenario, limit=2500)
    cheatsheet = _read_cheatsheet(deck)
    prompt = str(_rust_call('slides_author_edit_page_prompt', {
        'deck_title': str(deck.title or ''),
        'deck_width': deck.width,
        'deck_height': deck.height,
        'page_index': int(page_index),
        'current_yaml': current_yaml,
        'instruction': str(instruction or ''),
        'theme_block': theme_block,
        'bible': bible,
        'cheatsheet': cheatsheet,
        'lang': str(lang or 'zh'),
    }))

    from lib.production.owner_routing import owner_chat_route
    with owner_chat_route(
            owner_user_id, tenant_id=tenant_id, prefer_model=model or '',
            owner_tag=(f'slides-edit:{owner_user_id}'
                       if owner_user_id is not None else 'slides-edit')) as route:
        messages = [{'role': 'user', 'content': prompt}]
        findings: list = []
        for rnd in range(1, max_rounds + 1):
            try:
                content, _usage = _llm(
                    messages, max_tokens=_MAX_TOKENS, model=model,
                    owner_user_id=owner_user_id,
                    provider_pin_id=route.pin_id)
            except Exception as e:
                logger.warning('[Slides] page %d edit dispatch failed: %s',
                               page_index + 1, e)
                return {'ok': False, 'detail': f'LLM dispatch failed: {e}'}
            yaml_text = _extract_yaml(content or '')
            findings = _validate_page_text(deck, page.path, yaml_text)
            if not findings:
                from lib.json_store import write_text_atomic
                write_text_atomic(page_abs, yaml_text)
                deck = parse_deck(os.path.join(deck_dir, 'deck.pptd'))
                preview = os.path.join(deck_dir, 'preview', 'pages',
                                       f'{page_index + 1:02d}.png')
                try:
                    render_page_png(deck, page_index, preview, scale=2.0)
                except Exception as e:
                    logger.warning('[Slides] page %d preview re-render failed: '
                                   '%s', page_index + 1, e)
                from lib.slides.export_pptx import export_pptx
                import glob as _glob
                out_path = ''
                if export:
                    existing = _glob.glob(os.path.join(deck_dir, '*.pptx'))
                    out_path = existing[0] if existing else os.path.join(
                        deck_dir, 'deck.pptx')
                    export_pptx(deck, out_path)
                logger.info('[Slides] page %d edited in %d round(s)%s',
                            page_index + 1, rnd,
                            f' → {out_path}' if out_path else ' (export deferred)')
                return {'ok': True, 'mode': 'edited', 'rounds': rnd,
                        'pptx_path': out_path, 'preview': preview}
            messages = [
                {'role': 'user', 'content': prompt},
                {'role': 'assistant', 'content': content},
                {'role': 'user', 'content': (
                    '校验发现以下问题,请修复后重新输出完整页面 YAML(只输出 '
                    'YAML):\n' + '\n'.join(f'- {f}' for f in findings[:10]))},
            ]
    return {'ok': False,
            'detail': 'edit failed validation after '
                      f'{max_rounds} round(s): {findings[:2]}',
            'findings': findings}


def _read_cheatsheet(deck) -> str:
    path = os.path.join(os.path.dirname(os.path.abspath(__file__)),
                        'guide', 'PPTD_CHEATSHEET.md')
    try:
        with open(path, encoding='utf-8') as f:
            text = f.read()
    except OSError as e:
        logger.warning('[Slides] cheatsheet unreadable: %s', e)
        return ''
    return (text.replace('{W}', str(deck.width))
                .replace('{H}', str(deck.height)))


def fallback_page(deck, brief: dict, *, theme=None) -> str:
    """Deterministic editorial floor used between author retry attempts."""
    import yaml
    data = _rust_call('slides_author_fallback_page_data', {
        'deck_title': str(deck.title or ''),
        'deck_width': deck.width,
        'deck_height': deck.height,
        'brief': brief or {},
    }, sanitize=True)
    return yaml.safe_dump(data, allow_unicode=True, sort_keys=False)
