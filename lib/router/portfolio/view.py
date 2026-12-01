"""Read-only portfolio views: the ranked registry, the ledger, the digest section.

The promised -> delivered ledger is derived from the durable records
(initiative.promise vs outcome), never from activity counts: each unit row
reports how many initiatives started, how many delivered and their measured
value against what was promised, and how many ended as an explicit negative
result. The owner sees value, not work done. The digest names every start with
why it started (its rank, the authority it applied, the resources measured
available), what it has cost so far (its Project Router request's usage
account) and its expected outcome, and every proposal a review deferred with
the measured reason.

Entry points: portfolio_view (router_portfolio list), ledger, portfolio_digest
(the digest's portfolio section), initiative_usage, counts.
"""
from __future__ import annotations

from datetime import datetime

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
    rows = []
    for unit in VALUE_UNITS:
        started = [value for value in opportunities if value['initiative'] is not None
                   and value['initiative']['promise']['unit'] == unit]
        if not started:
            continue
        delivered = [value for value in started if value['state'] == 'delivered']
        negative = [value for value in started if value['state'] == 'negative']
        rows.append({'unit': unit, 'initiatives': len(started),
                     'running': sum(1 for value in started if value['state'] == 'started'),
                     'delivered': len(delivered), 'negative': len(negative),
                     'promised': sum(value['initiative']['promise']['amount']
                                     * value['initiative']['promise']['probability'] for value in started),
                     'measured': sum(value['outcome']['amount'] or 0.0 for value in delivered)})
    return rows


def counts(opportunities: list[dict]) -> dict:
    result = {state: sum(1 for value in opportunities if value['state'] == state)
              for state in ('proposed', 'started') + TERMINAL}
    result['awaitingOwner'] = sum(1 for value in opportunities
                                  if value['state'] == 'proposed' and value['approval']['required']
                                  and not value['approval']['grantedTurnId'])
    return result


def initiative_usage(owner: int, opportunity: dict) -> dict | None:
    """Usage so far of the Project Router request an initiative opened, or None.

    None while the forward waits in the Project Router's queue (no account yet)
    or when the initiative opened no request of its own.
    """
    request = (opportunity['initiative'] or {}).get('request')
    if request is None:
        return None
    from lib.conversations.coordinator_budget import request_usage
    return request_usage(owner, opportunity['projectPath'], conversation_id=request['conversationId'],
                         binding_revision=request['bindingRevision'], turn_id=request['inputTurnId'])


def portfolio_view(owner: int, arguments: dict, *, client=None) -> dict:
    """router_portfolio(operation=list): ranked open opportunities, a page of closed
    ones, the ledger and the owner's review switch."""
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


def _at(milliseconds: int) -> str:
    return datetime.fromtimestamp(milliseconds / 1000).strftime('%m-%d %H:%M')


def _why(opportunity: dict, copy: dict[str, str]) -> str:
    admission = opportunity['initiative']['admission']
    authority = admission['authority']
    score = (f'{copy["portfolio_score"]} {admission["score"]:.3g}'
             if admission['score'] is not None else copy['portfolio_unmeasured'])
    basis = f'{copy["portfolio_rank"]} {admission["rank"]}/{admission["ranked"]} ({score})'
    authority_label = (copy['portfolio_instruction'] if authority['kind'] == 'instruction'
                       else copy['portfolio_owner_approval'])
    resources = admission['resources']
    measured = f'{copy["portfolio_route"]}: {resources["model"]}'
    if resources.get('gpuQueue'):
        measured += f', {copy["portfolio_gpu"]}: {resources["gpuQueue"]}'
    return f'{basis}; {copy["portfolio_authorized"]}: {authority_label} {authority["id"]}; {measured}'


def _cost(usage: dict | None, opportunity: dict, copy: dict[str, str]) -> str:
    estimate = opportunity['validation']['cost']
    estimated = (f'{copy["portfolio_estimate"]}: ¥{estimate["modelCny"]:g} {copy["portfolio_model_cost"]}, '
                 f'{estimate["gpuHours"]:g} GPU h, {estimate["wallHours"]:g} h')
    if usage is None:
        label = (copy['portfolio_queued'] if opportunity['initiative']['disposition'] == 'queued'
                 else copy['portfolio_usage_missing'])
        return f'{label} ({estimated})'
    spent = f'{usage["tokens"]:,} tokens / {usage["modelRequests"]} {copy["portfolio_requests"]}'
    if not usage['usageComplete']:
        spent += f' ({copy["portfolio_incomplete"]})'
    return f'{spent} ({estimated})'


def _deferral_detail(deferral: dict, opportunity: dict, copy: dict[str, str]) -> str:
    """Localize verified producer templates while preserving opaque text.

    Deferral detail is an open string in the durable contract. Recognize only
    known capacity/forwarding formats with matching structured fields. The GPU
    read-error template has an open exception suffix: keep that suffix exactly.
    Return unfamiliar, inconsistent or truncated values unchanged.
    """
    reason, detail = deferral['reason'], deferral['detail']
    observed = deferral.get('observed')
    if not isinstance(detail, str) or not isinstance(observed, dict) or len(detail) >= 2000:
        return detail
    if reason == 'model_route_unavailable':
        model = observed.get('model')
        if isinstance(model, str) and observed.get('holds') == []:
            expected = f'No admissible route serves {model} (missing route, billing stop or exclusion).'
            if detail == expected:
                return copy['portfolio_detail_model'].format(model=model)
    if reason == 'provider_rate_limited':
        model, holds = observed.get('model'), observed.get('holds')
        if (isinstance(model, str) and isinstance(holds, list) and holds
                and all(isinstance(h, dict) and isinstance(h.get('reason'), str)
                        and isinstance(h.get('providerNamed'), bool) for h in holds)):
            causes = sorted({h['reason'] for h in holds})
            named = all(h['providerNamed'] for h in holds)
            suffix = (' The provider named its reset.' if named else
                      ' No provider reset was named; the next review checks again.')
            expected = f'Every route of {model} is held by its provider ({", ".join(causes)}).' + suffix
            if detail == expected:
                translated = ', '.join(copy.get('portfolio_cause_' + cause, cause) for cause in causes)
                ending = copy['portfolio_detail_named' if named else 'portfolio_detail_unnamed']
                return copy['portfolio_detail_provider'].format(model=model, causes=translated) + ' ' + ending
    queue = (opportunity.get('validation') or {}).get('gpuQueue')
    if reason in ('gpu_queue_full', 'gpu_queue_unreadable') and isinstance(queue, dict):
        name, connection = queue.get('queue'), queue.get('connection')
        if isinstance(name, str) and observed.get('queue') == name:
            if reason == 'gpu_queue_full':
                count, gpu_type = queue.get('gpuCount'), queue.get('gpuType') or 'GPU'
                expected = f'{name} has fewer than {count} available {gpu_type}(s) now.'
                if type(count) is int and observed.get('gpuCount') == count and detail == expected:
                    return copy['portfolio_detail_gpu_full'].format(queue=name, count=count, gpu_type=gpu_type)
            elif isinstance(connection, str):
                prefix = f'{name} via {connection}: '
                if detail.startswith(prefix):
                    error = detail[len(prefix):]
                    error_type, separator, _ = error.partition(': ')
                    if separator and error_type.isascii() and error_type.isidentifier():
                        return copy['portfolio_detail_gpu_unreadable'].format(
                            queue=name, connection=connection, error=error)
    if reason == 'start_failed':
        disposition = observed.get('disposition')
        if disposition in ('busy', 'target_missing', 'start_failed'):
            expected = ('The Project Router did not accept the forwarded request '
                        f'({disposition}); retry with the same arguments')
            if detail == expected:
                label = copy['portfolio_disposition_' + disposition]
                return copy['portfolio_detail_start_failed'].format(disposition=label)
    return detail


def portfolio_digest(owner: int, *, client=None, since: str | None = None,
                     usage=initiative_usage, language=None) -> tuple[str | None, dict]:
    """One digest section: owner decisions, starts with why and cost, value, deferrals.

    ``since`` is the previous digest run (ISO), so a start or a closed
    initiative is reported once. Nothing is sent when there is nothing to say.
    """
    from lib.router.proactive.digest_messages import messages

    copy = messages(language)
    cutoff = 0
    if since:
        try:
            cutoff = int(datetime.fromisoformat(since).timestamp() * 1000)
        except (TypeError, ValueError):
            cutoff = 0
    view = portfolio_view(owner, {}, client=client)
    lines = []
    awaiting = [row for row in view['open'] if 'owner_approval' in row['startBlockers']]
    if awaiting:
        lines.append(f'{copy["portfolio_approval"]}: {len(awaiting)}')
        for row in awaiting:
            opportunity = row['opportunity']
            value = opportunity['value']
            lines.append(f'- {opportunity["title"]} — {copy["portfolio_expected"]} '
                         f'{value["amount"] * value["probability"]:g} {value["unit"]}; '
                         f'{copy["portfolio_validation"]}: {opportunity["validation"]["cost"]["modelCny"]:g} CNY {copy["portfolio_model_cost"]}, '
                         f'{opportunity["validation"]["cost"]["gpuHours"]:g} GPU h, '
                         f'{opportunity["validation"]["cost"]["wallHours"]:g} h')
            lines.append(f'  {copy["portfolio_why_owner"]}: {opportunity["approval"]["reason"]}')
    closed = [value for value in view['closed'] if value['outcome'] is not None
              and value['outcome']['closedAt'] >= cutoff]
    delivered = [value for value in closed if value['state'] == 'delivered']
    negative = [value for value in closed if value['state'] == 'negative']
    started = [value for value in view['running'] if value['initiative']['startedAt'] >= cutoff]
    if started:
        lines.append(f'{copy["portfolio_started"]}:')
        for value in started:
            promise = value['initiative']['promise']
            lines.append(f'- {value["title"]} ({value["projectPath"]})')
            lines.append(f'  {copy["portfolio_promise"]}: {promise["amount"]:g} {promise["unit"]} '
                         f'(p={promise["probability"]:g}), {copy["portfolio_measured_by"]} {_at(promise["dueAt"])}')
            lines.append(f'  {copy["portfolio_why"]}: {_why(value, copy)}')
            lines.append(f'  {copy["portfolio_cost_so_far"]}: {_cost(usage(owner, value), value, copy)}')
    if delivered or negative:
        lines.append(f'{copy["portfolio_value"]}:')
        for value in delivered:
            promise = value['initiative']['promise']
            lines.append(f'- {value["title"]}: {copy["portfolio_measured"]} {value["outcome"]["amount"]:g} '
                         f'{promise["unit"]} ({copy["portfolio_promised"]} {promise["amount"]:g})')
        for value in negative:
            lines.append(f'- {copy["portfolio_negative"]}: {value["title"]} — {value["outcome"]["reason"]}')
    deferred = [row for row in view['open'] if row['deferral'] is not None
                and row['deferral']['observedAt'] >= cutoff]
    if deferred:
        lines.append(f'{copy["portfolio_deferred"]}:')
        for row in deferred:
            deferral = row['deferral']
            retry = f'; {copy["portfolio_retry"]}: {_at(deferral["retryAt"])}' if deferral['retryAt'] else ''
            reason = copy.get('portfolio_reason_' + deferral['reason'], deferral['reason'])
            detail = _deferral_detail(deferral, row['opportunity'], copy)
            lines.append(f'- {row["opportunity"]["title"]}: {reason} — {detail}{retry}')
    if not lines:
        return None, {}
    return '\n'.join(lines), {'awaiting_owner': len(awaiting), 'started': len(started),
                              'delivered': len(delivered), 'negative': len(negative),
                              'running': len(view['running']), 'deferred': len(deferred)}


__all__ = ['counts', 'initiative_usage', 'ledger', 'portfolio_digest', 'portfolio_view']
