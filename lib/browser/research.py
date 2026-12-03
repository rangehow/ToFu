"""Generic authenticated-site reconnaissance and deep content collection (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass

from lib.log import get_logger

from . import _rust_bridge

logger = get_logger(__name__)
_MAX_CONTEXT_CHARS = 80_000


def _bounded_int(value, *, default: int, minimum: int, maximum: int) -> int:
    return int(_rust_bridge.call('research_bounded_int',
                                 {'val': value, 'default': default, 'minimum': minimum, 'maximum': maximum}, sanitize=True))


def _anti_bot_report(payload: dict, *, owner_user_id: str) -> dict:
    allowed_map: dict[str, bool] = {}
    network = payload.get('network') if isinstance(payload, dict) else None
    if isinstance(network, dict):
        from .access import is_read_allowed
        logged_policy_failure = False
        for row in (network.get('responses') or [])[:80]:
            if not isinstance(row, dict):
                continue
            url = str(row.get('url') or '')
            if url not in allowed_map:
                try:
                    allowed_map[url] = bool(is_read_allowed(owner_user_id, url))
                except Exception as exc:
                    if not logged_policy_failure:
                        logger.debug('[BrowserResearch] response policy check failed closed: %s', exc)
                        logged_policy_failure = True
                    allowed_map[url] = False
    return _rust_bridge.call('research_anti_bot_report', {
        'payload': payload if isinstance(payload, dict) else {}, 'allowed_map': allowed_map,
    }, sanitize=True, nonjson_as_null=True)


@dataclass(frozen=True)
class _ResearchEvidence:
    content_receipt: dict
    analysis: dict


def _collect_research_evidence(payload: dict, *, owner_user_id: str, target=None) -> _ResearchEvidence:
    from .content import collect_content_and_network
    content_receipt, network = collect_content_and_network(payload, owner_user_id=owner_user_id, target=target, max_entries=12)
    analysis = _rust_bridge.call('research_build_analysis', {
        'payload': payload if isinstance(payload, dict) else {},
        'content_receipt': dict(content_receipt), 'network': network,
        'anti_bot': _anti_bot_report(payload, owner_user_id=owner_user_id),
    }, sanitize=True, nonjson_as_null=True)
    return _ResearchEvidence(content_receipt, analysis)


def analyze_research_payload(payload: dict, *, owner_user_id: str, target=None, content_receipt=None) -> dict:
    return _collect_research_evidence(payload, owner_user_id=owner_user_id, target=target).analysis


def _render_analysis(analysis: dict, payload: dict) -> str:
    return str(_rust_bridge.call('research_render_analysis', {
        'analysis': analysis, 'payload': payload if isinstance(payload, dict) else {},
    }, sanitize=True, nonjson_as_null=True))


def render_research_payload(payload: dict, *, owner_user_id: str, mode: str = 'both', max_chars: int = 60_000,
                            analysis: dict | None = None, prior_observation: dict | None = None,
                            current_observation: dict | None = None, target=None,
                            content_receipt: dict | None = None) -> str:
    from .content import collect_content, render_content
    if mode == 'content':
        return render_content(content_receipt or collect_content(payload, owner_user_id=owner_user_id, target=target))
    if not analysis:
        ev = _collect_research_evidence(payload, owner_user_id=owner_user_id, target=target)
        content_receipt, analysis = ev.content_receipt, ev.analysis
    else:
        content_receipt = content_receipt or collect_content(payload, owner_user_id=owner_user_id, target=target)
    analysis_text = _render_analysis(analysis, payload)
    if prior_observation:
        from .site_observations import render_adapter_promotion, render_site_observation
        prior_text = render_site_observation(prior_observation)
        if prior_text:
            analysis_text = prior_text + '\n\n' + analysis_text
        promo = render_adapter_promotion(current_observation)
        if promo:
            analysis_text += '\n\n' + promo
    if mode == 'analysis':
        return analysis_text
    return render_content(content_receipt) + '\n\n--- Collection diagnostics ---\n' + analysis_text


def _content_observation_outcome(content: dict, analysis: dict, prior: dict | None) -> str:
    return str(_rust_bridge.call('research_content_observation_outcome', {
        'content': dict(content), 'analysis': analysis, 'has_prior': bool(prior),
    }, sanitize=True))


def _url_allowed_safe(owner_user_id: str, url: str) -> bool:
    try:
        from .access import is_read_allowed
        return bool(url and is_read_allowed(owner_user_id, url))
    except Exception:
        return False


def research_page(fn_args: dict, runtime) -> str:
    from .content_contract import ReadTarget
    try:
        target = ReadTarget.from_value(fn_args.get('target'))
    except ValueError as exc:
        return f'Error: {exc}'
    prep = _rust_bridge.call('research_prepare_inputs', {'fn_args': fn_args, 'target_kind': target.kind}, sanitize=True)
    if not prep.get('ok'):
        return str(prep['error'])
    url, mode, pagination, operation = prep['url'], prep['mode'], prep['pagination'], prep['operation']
    if not _url_allowed_safe(runtime.owner_user_id, url):
        return 'Error: browser research URL was denied by domain policy.'
    from .protocol import BrowserUpgradeRequired, RESEARCH_CAPABILITIES, require_capabilities
    from .site_observations import distill_site_observation, load_site_observation, record_site_observation
    prior_obs = load_site_observation(runtime.owner_user_id, url, operation=operation)
    try:
        protocol_info = require_capabilities(runtime.client_id, RESEARCH_CAPABILITIES)
    except BrowserUpgradeRequired as exc:
        return f'Error: browser extension upgrade required for deep website research; missing capabilities: {", ".join(exc.missing)}'
    command_params = _rust_bridge.call('research_build_command_params', {
        'url': url, 'max_scrolls': fn_args.get('maxScrolls'), 'max_pages': fn_args.get('maxPages'),
        'pagination': pagination, 'prior_observation': prior_obs,
        'available_capabilities': list(protocol_info.get('capabilities') or ()) if isinstance(protocol_info, dict) else [],
    }, sanitize=True)
    result, error = runtime.send('research_url', command_params, timeout=80)
    if error:
        record_site_observation(runtime.owner_user_id, url, operation=operation, outcome='transient_failure')
        return f'Error researching URL: {error}'
    if not isinstance(result, dict):
        return 'Error: browser returned an invalid research result.'
    final_url = str(result.get('url') or '')
    if not _url_allowed_safe(runtime.owner_user_id, final_url):
        return 'Error: browser research result was denied by domain policy.'
    try:
        from .cookie_capture import looks_like_login_wall
        if looks_like_login_wall(url, final_url, str(result.get('title') or '')):
            record_site_observation(runtime.owner_user_id, url, operation=operation, outcome='auth_challenge')
            return f'Error: the page redirected to a sign-in screen. Finish signing in at {final_url}, then retry this research call.'
    except Exception as exc:
        logger.debug('[BrowserResearch] login-wall classification degraded: %s', exc)
    if (result.get('research') or {}).get('stopReason') == 'cross_origin_redirect':
        return 'Error: browser research stopped after a cross-origin navigation.'

    ev = _collect_research_evidence(result, owner_user_id=runtime.owner_user_id, target=target)
    stats = result.get('research')
    fin = _rust_bridge.call('research_finalize_evidence', {
        'analysis': ev.analysis, 'content_receipt': dict(ev.content_receipt), 'has_prior': bool(prior_obs),
        'elapsed_raw': stats.get('elapsedMs') if isinstance(stats, dict) else 0,
    }, sanitize=True, nonjson_as_null=True)
    analysis, outcome = fin['analysis'], str(fin['outcome'])
    try:
        obs = distill_site_observation(analysis, elapsed_ms=int(fin['elapsed_ms'])) if outcome == 'success' else None
        current_obs = record_site_observation(runtime.owner_user_id, url, observation=obs, operation=operation, outcome=outcome)
    except Exception:
        current_obs = None
    return render_research_payload(
        result, owner_user_id=runtime.owner_user_id, mode=mode, analysis=analysis,
        prior_observation=prior_obs, current_observation=current_obs, target=target, content_receipt=ev.content_receipt)


__all__ = ['analyze_research_payload', 'render_research_payload', 'research_page']
