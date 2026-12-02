"""lib/paper/openreview_autofill.py — OpenReview single-page auto-fill (Rust pure planner)."""

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call

logger = get_logger(__name__)


def is_submit_control(el):
    """True when ``el`` is a submit/confirm/post control that must NOT be auto-clicked."""
    return bool(_rust_call('is_submit_control', {'element': el if isinstance(el, dict) else {}}, sanitize=True))


def classify_review_form(elements):
    """Map an interactive-elements dump to review-form fields (venue-agnostic)."""
    return _rust_call('classify_review_form', {'elements': list(elements or [])}, sanitize=True)


def build_fill_plan(classified, values):
    """Build the ordered list of bridge actions to FILL the review form."""
    return _rust_call('build_fill_plan', {'classified': classified, 'values': values}, sanitize=True)


def plan_has_submit_action(plan):
    """Audit a fill plan for ANY submit/commit action. Must always be False."""
    return bool(_rust_call('plan_has_submit_action', {'plan': plan}, sanitize=True))


def is_openreview_url(url):
    """True when ``url`` is an openreview.net page."""
    return bool(_rust_call('is_openreview_url', {'url': str(url or '')}))


def _pick_score(line):
    """Extract the reviewer's chosen integer score from a scorecard line, or ''."""
    return _rust_call('pick_score', {'line': str(line or '')})


def extract_review_values(review_body, title=''):
    """Split a finished review into the fillable {title, review, overall, confidence}."""
    return _rust_call('extract_review_values', {
        'review_body': str(review_body or ''),
        'title': str(title or ''),
    })


def autofill_openreview_review(
    bridge,
    review_values,
    *,
    client_id,
    owner_user_id,
    timeout=20,
):
    """Fill the review form on the active OpenReview tab, then STOP (no submit)."""
    def _send(cmd, params, to=None):
        return bridge.send_browser_command(
            cmd,
            params,
            timeout=to or timeout,
            client_id=client_id,
            owner_user_id=owner_user_id,
        )

    tabs, err = _send('list_tabs', {'active': True, 'currentWindow': True})
    if err:
        return {'ok': False, 'stage': 'connect',
                'message': f'Browser bridge not reachable: {err}'}
    if not tabs:
        return {'ok': False, 'stage': 'tab',
                'message': 'No active browser tab found. Open the OpenReview submission page and try again.'}
    tab = tabs[0] if isinstance(tabs, list) else tabs
    tab_id = tab.get('id')
    tab_url = tab.get('url') or ''
    if not is_openreview_url(tab_url):
        return {'ok': False, 'stage': 'not_openreview',
                'message': ('The active tab is not an OpenReview page. Open the paper\'s '
                            'OpenReview submission/forum page, then click auto-fill again.'),
                'tab': {'url': tab_url, 'title': tab.get('title', '')}}

    dump, err = _send('get_interactive_elements', {'tabId': tab_id, 'maxElements': 300, 'viewport': False})
    if err:
        return {'ok': False, 'stage': 'scan',
                'message': f'Could not read the OpenReview form: {err}'}
    elements = (dump or {}).get('elements', []) if isinstance(dump, dict) else []
    classified = classify_review_form(elements)
    if not classified['fields']:
        return {'ok': False, 'stage': 'no_form',
                'message': ('No review form was found on this page. Make sure the review '
                            'form is open (click "Official Review" / the review button first), '
                            'then retry.'),
                'submit_controls_detected': len(classified['submit_controls'])}

    plan = build_fill_plan(classified, review_values)

    if plan_has_submit_action(plan):
        logger.error('[OpenReview] Fill plan unexpectedly contained a submit action — ABORTING')
        return {'ok': False, 'stage': 'guardrail',
                'message': 'Internal safety check failed (a submit action was present) — aborted without touching the form.'}

    filled = []
    for a in plan['actions']:
        if a['op'] == 'fill':
            _res, ferr = _send('type_text', {'tabId': tab_id, 'selector': a['selector'],
                                             'text': a['value'], 'clearFirst': True,
                                             'pressEnter': False})
            filled.append({'field': a['field'], 'ok': ferr is None, 'error': ferr})
        elif a['op'] == 'click':
            _res, ferr = _send('click_element', {'tabId': tab_id, 'selector': a['selector'],
                                                 'scrollTo': True})
            filled.append({'field': a['field'], 'ok': ferr is None, 'error': ferr,
                           'note': 'rating control clicked; pick the exact option manually if needed'})

    ok_count = sum(1 for f in filled if f['ok'])
    return {
        'ok': ok_count > 0,
        'stage': 'filled',
        'filled': filled,
        'skipped': plan['skipped'],
        'submit_controls_detected': len(classified['submit_controls']),
        'tab': {'url': tab_url, 'title': tab.get('title', ''), 'id': tab_id},
        'message': (f'Filled {ok_count} field(s). The review is NOT submitted — '
                    'review the form and click Submit yourself when ready.'),
    }
