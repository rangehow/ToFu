"""lib/memory/user_profile/_mutate.py — consolidation write primitives (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.memory import _rust_bridge as _rb
from lib.memory.user_profile._io import load_profile, profile_char_count, save_profile

logger = get_logger(__name__)
_DEFAULT_HEADER = '## Preferences'


def apply_reinforcement(old_text: str, new_text: str, scope: str = '') -> dict:
    body = load_profile(scope)
    out = _rb.call('profile', {
        'action': 'apply_reinforcement_text',
        'body': body, 'old_text': old_text or '', 'new_text': new_text or '',
    })
    if not out.get('matched'):
        if out.get('reason') == 'ambiguous':
            logger.warning('[UserProfile] reinforcement skipped — old_text ambiguous (%d matches)',
                           out.get('count', 0))
        else:
            logger.info('[UserProfile] reinforcement skipped — old_text not found')
        return {'saved': False, 'matched': False, 'chars': int(out['chars'])}
    res = save_profile(out['updated'], scope)
    res['matched'] = True
    return res


def apply_new_preference(text: str, header: str = _DEFAULT_HEADER, scope: str = '') -> dict:
    body = load_profile(scope)
    out = _rb.call('profile', {
        'action': 'apply_new_preference_text',
        'body': body, 'text': text or '', 'header': header,
    })
    if out['status'] == 'empty':
        return {'saved': False, 'chars': profile_char_count(body)}
    if out['status'] == 'already_present':
        return {'saved': True, 'chars': int(out['chars']), 'already_present': True}
    return save_profile(out['updated'], scope)
