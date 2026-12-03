"""Execute pack operation step pipelines over BrowserPage primitives (Rust planner)."""

from __future__ import annotations

from lib.browser.access import BrowserAccessDenied, BrowserWriteAuthorizationRequired
from lib.browser.adapter_errors import AdapterExecutionError
from lib.browser.page import BrowserOperationStopped
from lib.browser.protocol import BrowserUpgradeRequired, RESEARCH_CAPABILITIES
from lib.browser.read_pipeline import (
    ensure_site_page,
    extract_result,
    page_content,
    read_detail,
    read_json_payload,
    read_search_records,
    receipt_document_url,
)
from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

from ._inputs import prepare_steps
from ._manifest import PackManifest, PackOperation
from ._templates import render_template

logger = get_logger(__name__)

_PIPELINE_FAILURES = (
    AdapterExecutionError, BrowserAccessDenied, BrowserWriteAuthorizationRequired,
    BrowserUpgradeRequired, BrowserOperationStopped,
)


def operation_capabilities(operation: PackOperation) -> tuple[str, ...]:
    return tuple(_tail_call('site_packs.operation_capabilities', {
        'steps': list(operation.steps),
        'research_capabilities': [c.value for c in RESEARCH_CAPABILITIES],
    }))


def _truncate_fields(declared: dict, raw) -> dict:
    return _tail_call('site_packs.truncate_fields', {
        'declared': declared, 'raw': raw,
    }, sanitize=True, strict=False)


def _run_step(pack: PackManifest, operation: PackOperation, step: dict,
              page, params: dict, slots: dict):
    slot_view = {}
    if step.get('do') == 'normalize':
        kind = step.get('kind')
        if kind == 'search_records':
            slot_view = {'candidates': slots.get('candidates')}
        elif kind == 'detail':
            slot_view = (
                {'payload': True} if slots.get('payload') is not None
                else {'fields': slots.get('fields')}
            )
    plan = _tail_call('site_packs.plan_step', {
        'step': step, 'params': params, 'slots': slot_view, 'access': operation.access,
    }, sanitize=True, strict=False)
    action = plan['action']

    if action == 'navigate':
        page.new_tab(plan['url'])
        return None
    if action == 'ensure_auth':
        ensure_site_page(page, pack.domains, site=pack.name, login_url=pack.auth.login_url)
        return None
    if action == 'fill':
        page.fill(plan['value'], selector=plan['selector'], trusted_read=plan['trusted_read'])
        return None
    if action == 'press':
        page.press(plan['keys'], selector=plan['selector'], trusted_read=plan['trusted_read'])
        return None
    if action == 'click':
        page.click(selector=plan['selector'], trusted_read=False)
        return None
    if action == 'try':
        result = None
        try:
            for sub in plan['steps']:
                result = _run_step(pack, operation, sub, page, params, slots)
        except _PIPELINE_FAILURES:
            raise
        except Exception as exc:
            logger.debug('[SitePacks] best-effort step group degraded for %s: %s', pack.id, exc)
        return result
    if action == 'wait':
        try:
            page.wait(selector=plan['selector'], condition=plan['condition'],
                      timeout=plan['timeout'])
        except _PIPELINE_FAILURES:
            raise
        except Exception as exc:
            if not plan['optional']:
                raise
            logger.debug('[SitePacks] optional wait degraded for %s: %s', pack.id, exc)
        return None
    if action == 'paginate':
        for _ in range(plan['scroll_count']):
            page.scroll(direction='down', amount=plan['amount'], trusted_read=True)
        return None
    if action == 'research':
        receipt = page.research(
            plan['url'], max_chars=plan['max_chars'], max_scrolls=plan['max_scrolls'],
            max_pages=plan['max_pages'], pagination=plan['pagination'])
        payload = receipt.get('result') if isinstance(receipt, dict) else None
        payload = payload if isinstance(payload, dict) else {}
        payload.setdefault('url', plan['url'])
        slots['payload'] = payload
        slots['payload_document_url'] = receipt_document_url(receipt)
        return None
    if action == 'extract':
        receipt = page.execute(plan['js'], args=plan['args'], trusted_read=True)
        slots[plan['into']] = extract_result(receipt)
        if plan['into'] == 'payload':
            slots['payload_document_url'] = receipt_document_url(receipt)
        return None
    if action == 'normalize_search_records':
        return read_search_records(
            page, plan['query'], plan['limit'], pack.id, plan['source_name'],
            candidates=plan['candidates'], payload=slots.get('payload'))
    if action == 'normalize_json_payload':
        return read_json_payload(
            page, slots.get('payload'), document_url=slots.get('payload_document_url'),
            site=pack.name, data_field=plan['data_field'],
            coverage_scope=plan['coverage_scope'], max_output_bytes=plan['max_output_bytes'])
    if action == 'normalize_detail_payload':
        return page_content(page, target={'kind': 'article'},
                            payload=slots.get('payload'), max_chars=plan['max_chars'])
    if action == 'normalize_detail':
        return read_detail(page, plan['params'], fields=plan['fields'])
    raise ValueError(f'unknown step action {action!r}')


def operation_handler(pack: PackManifest, operation: PackOperation):
    """Capture steps for the shared adapter's validated-input execution port."""
    steps = prepare_steps(operation.steps)

    def handler(page, params):
        slots: dict = {}
        result = None
        for step in steps:
            result = _run_step(pack, operation, step, page, params, slots)
        return result

    return handler
