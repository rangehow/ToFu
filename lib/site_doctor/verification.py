"""Live extraction verification and terminal decisions for one site repair."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass

from lib.log import audit_log, get_logger
from lib.server_boot._tail_bridge import call as _tail_call
from lib.site_knowledge.repository import knowledge_contract

logger = get_logger(__name__)
MAX_EXTRACTOR_CHARS = knowledge_contract()['$defs']['entry']['properties']['extractor_js']['maxLength']


@dataclass(frozen=True)
class VerifiedExtractor:
    wait_selector: str
    extractor_js: str
    scrolls: int
    count: int


def shape_errors(items) -> str:
    """Return the first violation; every extracted card must satisfy the shape."""
    return _tail_call('site_doctor.shape_errors', {
        'items': items, 'items_type': type(items).__name__,
    }, sanitize=True, strict=False)


class RepairSession:
    """One live page's evidence; no verification survives another page read."""

    def __init__(self, site: str, url: str, evidence: dict, *,
                 sample_js: str, scrape: Callable, pin: Callable):
        self.site, self.url, self.evidence = site, url, evidence
        self.sample_js, self.scrape, self.pin = sample_js, scrape, pin
        self._state = {'verified': None, 'pinned': False, 'gave_up': False, 'detail': ''}
        self.verified: VerifiedExtractor | None = None
        self.pinned = self.gave_up = False
        self.detail = ''

    def _sync(self, state: dict) -> None:
        self._state = state
        v = state.get('verified')
        self.verified = VerifiedExtractor(**v) if isinstance(v, dict) else None
        self.pinned, self.gave_up = bool(state.get('pinned')), bool(state.get('gave_up'))
        self.detail = str(state.get('detail') or '')

    @property
    def terminal(self) -> bool:
        return self.pinned or self.gave_up

    def _record_give_up(self, reason: str) -> None:
        logger.warning('[SiteDoctor] %s gave up: %s', self.site, reason)
        audit_log('site_doctor_give_up', domain=self.site, reason=reason)

    def execute(self, tool_call: dict) -> dict | str:
        step = _tail_call('site_doctor.session_step', {
            'phase': 'begin', 'state': self._state, 'tool_call': tool_call,
            'evidence': self.evidence, 'max_extractor_chars': MAX_EXTRACTOR_CHARS,
        }, sanitize=True, strict=False)
        self._sync(step['state'])
        action = step['action']

        if action == 'return':
            return step['result']
        if action == 'give_up':
            self._record_give_up(step['reason'])
            return step['result']
        if action == 'inspect':
            try:
                sample = self.scrape(self.url, extractor_js=self.sample_js, scrolls=1)
            except Exception as error:
                logger.warning('[SiteDoctor] inspect scrape failed: %s', error)
                sample = None
            res = _tail_call('site_doctor.session_step', {
                'phase': 'inspect_result', 'state': self._state, 'sample': sample,
            }, sanitize=True, strict=False)
            self._sync(res['state'])
            if res['action'] == 'give_up':
                self._record_give_up(res['reason'])
            return res['result']
        if action == 'scrape_try':
            try:
                raw = self.scrape(self.url, wait_selector=step['wait_selector'],
                                  extractor_js=step['extractor_js'], scrolls=step['scrolls'])
            except Exception as error:
                logger.warning('[SiteDoctor] try_extractor scrape failed: %s', error)
                raw = None
            res = _tail_call('site_doctor.session_step', {
                'phase': 'try_result', 'state': self._state, 'raw': raw,
                'raw_is_none': raw is None, 'raw_type': type(raw).__name__,
                'raw_str': str(raw)[:300], 'wait_selector': step['wait_selector'],
                'extractor_js': step['extractor_js'], 'scrolls': step['scrolls'],
            }, sanitize=True, strict=False)
            self._sync(res['state'])
            return res['result']
        if action == 'pin':
            entry = self.pin(self.site, **step['pin_kwargs'])
            res = _tail_call('site_doctor.session_step', {
                'phase': 'pin_committed', 'state': self._state, 'version': entry.get('version'),
            })
            self._sync(res['state'])
            logger.warning('[SiteDoctor] %s re-pinned to knowledge v%s (%d cards verified live)',
                           self.site, entry.get('version'), step['verified_count'])
            audit_log('site_knowledge_pinned', domain=self.site,
                      version=entry.get('version'), verified_count=step['verified_count'])
            return res['result']
        return step.get('result')
