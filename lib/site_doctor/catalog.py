"""Site repair catalog: supported pages, tool schemas and model instructions."""

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

_CATALOG = _tail_call('site_doctor.catalog')
SITE_BRIEFS = _CATALOG['site_briefs']
DOCTOR_TOOLS = _CATALOG['doctor_tools']


def _builtin_reference(site: str) -> str:
    """The engine's CURRENT built-in selectors, for the repair prompt."""
    if site != 'xiaohongshu.com':
        return ''
    try:
        from lib.search.search_runtime import prepare_search_dependency_import
        prepare_search_dependency_import()
        from tofu_search.search.engines import xhs
        return (f'wait_selector: {xhs._WAIT_SELECTOR}\n'
                f'extractor_js:\n{xhs._CARD_EXTRACT_JS}')
    except Exception as e:
        logger.debug('[SiteDoctor] builtin reference unavailable: %s', e)
        return ''


def build_prompt(site: str, url: str, evidence: dict) -> str:
    return _tail_call('site_doctor.build_prompt', {
        'site': site,
        'url': url,
        'evidence': evidence,
        'builtin': _builtin_reference(site),
    }, sanitize=True, strict=False)
