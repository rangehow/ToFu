"""Generic authenticated-site reconnaissance and deep content collection (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass

from lib.log import get_logger

from . import _rust_bridge

logger = get_logger(__name__)

_MAX_CONTEXT_CHARS = 80_000


def _bounded_int(value, *, default: int, minimum: int, maximum: int) -> int:
    return int(_rust_bridge.call('research_bounded_int', {
        'val': value, 'default': default, 'minimum': minimum, 'maximum': maximum,
    }, sanitize=True))


def _anti_bot_report(payload: dict, *, owner_user_id: str) -> dict:
    allowed_map: dict[str, bool] = {}
    policy_error = None
    network = payload.get('network') if isinstance(payload, dict) else None
    if isinstance(network, dict):
        for row in (network.get('responses') or [])[:80]:
            if not isinstance(row, dict):
                continue
            url = str(row.get('url') or '')
            if url in allowed_map:
                continue
            try:
                from .access import is_read_allowed
                allowed_map[url] = bool(is_read_allowed(owner_user_id, url))
            except Exception as exc:
                if policy_error is None:
                    policy_error = exc
                allowed_map[url] = False
    if policy_error is not None:
        logger.debug(
            '[BrowserResearch] response policy check failed closed; '
            'captured evidence was skipped: %s',
            policy_error,
        )
    return _rust_bridge.call('research_anti_bot_report', {
        'payload': payload if isinstance(payload, dict) else {},
        'allowed_map': allowed_map,
    }, sanitize=True, nonjson_as_null=True)


@dataclass(frozen=True)
class _ResearchEvidence:
    """Accepted content and diagnostics from one explicitly owned collection."""

    content_receipt: dict
    analysis: dict


def _collect_research_evidence(payload: dict, *, owner_user_id: str,
                               target=None) -> _ResearchEvidence:
    from .content import collect_content_and_network

    content_receipt, network = collect_content_and_network(
        payload, owner_user_id=owner_user_id, target=target, max_entries=12)
    anti_bot = _anti_bot_report(payload, owner_user_id=owner_user_id)
    analysis = _rust_bridge.call('research_build_analysis', {
        'payload': payload if isinstance(payload, dict) else {},
        'content_receipt': dict(content_receipt),
        'network': network,
        'anti_bot': anti_bot,
    }, sanitize=True, nonjson_as_null=True)
    return _ResearchEvidence(content_receipt, analysis)


def analyze_research_payload(payload: dict, *, owner_user_id: str, target=None,
                             content_receipt=None) -> dict:
    """Classify one run; a prior content_receipt is compatibility-only input."""
    return _collect_research_evidence(
        payload, owner_user_id=owner_user_id, target=target).analysis


def _render_analysis(analysis: dict, payload: dict) -> str:
    return str(_rust_bridge.call('research_render_analysis', {
        'analysis': analysis, 'payload': payload if isinstance(payload, dict) else {},
    }, sanitize=True, nonjson_as_null=True))


def render_research_payload(
    payload: dict,
    *,
    owner_user_id: str,
    mode: str = 'both',
    max_chars: int = 60_000,
    analysis: dict | None = None,
    prior_observation: dict | None = None,
    current_observation: dict | None = None,
    target=None,
    content_receipt: dict | None = None,
) -> str:
    """Render one already-authorized deep-capture result for model context."""
    from .content import collect_content, render_content
    if mode == 'content':
        content_receipt = content_receipt or collect_content(
            payload, owner_user_id=owner_user_id, target=target)
        return render_content(content_receipt)
    if not analysis:
        evidence = _collect_research_evidence(
            payload, owner_user_id=owner_user_id, target=target)
        content_receipt, analysis = evidence.content_receipt, evidence.analysis
    else:
        content_receipt = content_receipt or collect_content(
            payload, owner_user_id=owner_user_id, target=target)
    analysis_text = _render_analysis(analysis, payload)
    if prior_observation:
        from .site_observations import (
            render_adapter_promotion, render_site_observation,
        )

        prior_text = render_site_observation(prior_observation)
        if prior_text:
            analysis_text = prior_text + '\n\n' + analysis_text
        promotion_text = render_adapter_promotion(current_observation)
        if promotion_text:
            analysis_text += '\n\n' + promotion_text
    if mode == 'analysis':
        return analysis_text
    content = render_content(content_receipt)
    return content + '\n\n--- Collection diagnostics ---\n' + analysis_text


def _content_observation_outcome(content: dict, analysis: dict, prior: dict | None) -> str:
    return str(_rust_bridge.call('research_content_observation_outcome', {
        'content': dict(content),
        'analysis': analysis,
        'has_prior': bool(prior),
    }, sanitize=True))


def research_page(fn_args: dict, runtime) -> str:
    """Execute the extension's bounded background research command."""
    from .content_contract import ReadTarget
    try:
        target = ReadTarget.from_value(fn_args.get('target'))
    except ValueError as exc:
        return f'Error: {exc}'
    operation = 'research' if target.kind == 'auto' else 'research_' + target.kind
    url = str(fn_args.get('url') or '').strip()
    if not url:
        return 'Error: url is required.'
    mode = str(fn_args.get('mode') or 'both').strip().lower()
    if mode not in ('both', 'analysis', 'content'):
        return 'Error: mode must be both, analysis, or content.'
    pagination = str(fn_args.get('pagination') or 'auto').strip().lower()
    if pagination not in ('auto', 'links', 'none'):
        return 'Error: pagination must be auto, links, or none.'
    try:
        from .access import is_read_allowed
        if not is_read_allowed(runtime.owner_user_id, url):
            return 'Error: browser research URL was denied by domain policy.'
    except Exception as exc:
        logger.debug('[BrowserResearch] requested URL policy failed: %s', exc)
        return 'Error: browser research URL was denied by domain policy.'
    from .site_observations import load_site_observation
    prior_observation = load_site_observation(runtime.owner_user_id, url, operation=operation)
    try:
        from .protocol import (
            BrowserUpgradeRequired,
            RESEARCH_CAPABILITIES,
            require_capabilities,
        )
        protocol_info = require_capabilities(runtime.client_id, RESEARCH_CAPABILITIES)
    except BrowserUpgradeRequired as exc:
        return (
            'Error: browser extension upgrade required for deep website '
            f'research; missing capabilities: {", ".join(exc.missing)}')
    available_caps = (
        list(protocol_info.get('capabilities') or ())
        if isinstance(protocol_info, dict) else []
    )
    command_params = _rust_bridge.call('research_build_command_params', {
        'url': url,
        'max_scrolls': fn_args.get('maxScrolls'),
        'max_pages': fn_args.get('maxPages'),
        'pagination': pagination,
        'prior_observation': prior_observation,
        'available_capabilities': available_caps,
    }, sanitize=True)
    result, error = runtime.send('research_url', command_params, timeout=80)
    if error:
        from .site_observations import record_site_observation
        record_site_observation(runtime.owner_user_id, url, operation=operation,
                                outcome='transient_failure')
        return f'Error researching URL: {error}'
    if not isinstance(result, dict):
        return 'Error: browser returned an invalid research result.'
    final_url = str(result.get('url') or '')
    try:
        from .access import is_read_allowed
        if not final_url or not is_read_allowed(runtime.owner_user_id, final_url):
            return 'Error: browser research result was denied by domain policy.'
    except Exception as exc:
        logger.debug('[BrowserResearch] final URL policy failed: %s', exc)
        return 'Error: browser research result was denied by domain policy.'
    try:
        from .cookie_capture import looks_like_login_wall
        if looks_like_login_wall(url, final_url, str(result.get('title') or '')):
            from .site_observations import record_site_observation
            record_site_observation(
                runtime.owner_user_id, url, operation=operation, outcome='auth_challenge')
            return (
                'Error: the page redirected to a sign-in screen. Finish '
                f'signing in at {final_url}, then retry this research call.')
    except Exception as exc:
        logger.debug('[BrowserResearch] login-wall classification degraded: %s', exc)
    if (result.get('research') or {}).get('stopReason') == 'cross_origin_redirect':
        return 'Error: browser research stopped after a cross-origin navigation.'
    evidence = _collect_research_evidence(
        result, owner_user_id=runtime.owner_user_id, target=target)
    content_receipt, analysis = evidence.content_receipt, evidence.analysis
    accepted_urls = {row['url'] for row in content_receipt['evidence']}
    analysis['network']['candidates'] = [
        row for row in analysis['network']['candidates'] if row.get('url') in accepted_urls]
    if content_receipt['evidence']:
        analysis['strategy'] = content_receipt['evidence'][0]['strategy']
    outcome = _content_observation_outcome(content_receipt, analysis, prior_observation)
    from .site_observations import distill_site_observation, record_site_observation
    research_stats = result.get('research')
    elapsed_ms = _bounded_int(
        research_stats.get('elapsedMs') if isinstance(research_stats, dict) else 0,
        default=0, minimum=0, maximum=120_000)
    try:
        observation = (distill_site_observation(analysis, elapsed_ms=elapsed_ms)
                       if outcome == 'success' else None)
        current_observation = record_site_observation(
            runtime.owner_user_id, url, observation=observation,
            operation=operation, outcome=outcome)
    except Exception as exc:
        logger.debug('[BrowserResearch] site observation distillation skipped: %s', exc)
        current_observation = None
    return render_research_payload(
        result, owner_user_id=runtime.owner_user_id,
        mode=mode, analysis=analysis,
        prior_observation=prior_observation,
        current_observation=current_observation, target=target,
        content_receipt=content_receipt)


__all__ = [
    'analyze_research_payload', 'render_research_payload', 'research_page',
]
