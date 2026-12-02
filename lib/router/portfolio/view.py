"""Read-only portfolio views: the ranked registry, the ledger, the digest section (Rust cutover)."""
from __future__ import annotations

from lib.channels._rust_bridge import call as _rust

from .ranking import VALUE_UNITS, rank, start_blockers
from .registry import TERMINAL, RouterPortfolio


def ledger(owner: int, *, client=None) -> list[dict]:
    """Promised and delivered value per unit over every started initiative."""
    registry = RouterPortfolio(owner, client=client)
    opportunities = registry.open()
    closed = []
    cursor = None
    while True:
        page = registry.page_closed(cursor=cursor)
        closed.extend(page['closed'])
        cursor = page['closed_cursor']
        if cursor is None:
            break
    return _ledger(opportunities + closed)


def _ledger(opportunities: list[dict]) -> list[dict]:
    return _rust('router.portfolio.ledger', {'opportunities': list(opportunities)})['rows']


def counts(opportunities: list[dict]) -> dict:
    return _rust('router.portfolio.counts', {'opportunities': list(opportunities)})['counts']


def initiative_usage(owner: int, opportunity: dict) -> dict | None:
    """Usage so far of the Project Router request an initiative opened, or None."""
    request = (opportunity['initiative'] or {}).get('request')
    if request is None:
        return None
    from lib.conversations.coordinator_budget import request_usage
    return request_usage(owner, opportunity['projectPath'], conversation_id=request['conversationId'],
                         binding_revision=request['bindingRevision'], turn_id=request['inputTurnId'])


def portfolio_view(owner: int, arguments: dict, *, client=None) -> dict:
    """router_portfolio(operation=list): ranked open opportunities, closed page, ledger, review."""
    from .review import review_state
    from ..binding import global_router
    from ..instructions import RouterInstructions
    registry = RouterPortfolio(owner, client=client)
    opportunities = registry.open()
    page = registry.page_closed(cursor=arguments.get('cursor'))
    ranked = rank(opportunities)
    router = global_router(owner, create=False, client=client)
    instructions = RouterInstructions(owner, client=client)
    active = [value for value in opportunities if value['state'] == 'started']
    open_rows = []
    for position, entry in enumerate(ranked):
        opportunity = entry['opportunity']
        instruction = None
        if opportunity['instructionId'] is not None:
            try:
                instruction = instructions.read(opportunity['instructionId'])
            except ValueError:
                instruction = None
        if router['availability'] == 'available':
            blockers = start_blockers(opportunity, instruction=instruction,
                                      router_conversation_id=router['conversationId'],
                                      dependency_state=registry.state_of, active=active,
                                      ahead=[row['opportunity'] for row in ranked[:position]])
        else:
            blockers = ['router_unavailable']
        open_rows.append({'opportunity': opportunity, 'score': entry['score'],
                          'valueShare': entry['valueShare'],
                          'dominantResourceShare': entry['dominantResourceShare'],
                          'startBlockers': blockers, 'deferral': opportunity['deferral']})
    return {'open': open_rows, 'running': active, 'closed': page['closed'],
            'closed_cursor': page['closed_cursor'], 'ledger': _ledger(opportunities + page['closed']),
            'review': review_state(owner), 'counts': counts(opportunities + page['closed'])}


def _why(opportunity: dict, copy: dict[str, str]) -> str:
    return str(_rust('router.portfolio.why', {'opportunity': opportunity, 'copy': dict(copy)})['text'])


def _cost(usage: dict | None, opportunity: dict, copy: dict[str, str]) -> str:
    return str(_rust('router.portfolio.cost', {
        'usage': usage, 'opportunity': opportunity, 'copy': dict(copy),
    })['text'])


def _deferral_detail(deferral: dict, opportunity: dict, copy: dict[str, str]) -> str:
    return str(_rust('router.portfolio.deferral_detail', {
        'deferral': deferral, 'opportunity': opportunity, 'copy': dict(copy),
    })['detail'])


def portfolio_digest(owner: int, *, client=None, since: str | None = None,
                     usage=initiative_usage, language=None) -> tuple[str | None, dict]:
    """One digest section: owner decisions, starts with why and cost, value, deferrals."""
    from lib.router.proactive.digest_messages import messages
    copy = messages(language)
    view = portfolio_view(owner, {}, client=client)
    usages = {value['opportunityId']: usage(owner, value) for value in view.get('running') or ()}
    rendered = _rust('router.portfolio.render_digest', {
        'view': view,
        'usages': usages,
        'since': since,
        'language': language,
        'copy': copy,
    })
    return rendered['section'], rendered['counts']


__all__ = ['TERMINAL', 'VALUE_UNITS', 'counts', 'initiative_usage', 'ledger',
           'portfolio_digest', 'portfolio_view']
