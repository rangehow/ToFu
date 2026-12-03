"""Model release watch: upstream listings the Model registry withholds (pure-Rust backed)."""
from __future__ import annotations

from datetime import date, datetime

from lib.config_dir import config_path
from lib.error_envelope import _rust_bridge as _bridge
from lib.json_store import JsonStoreReadError, read_json, update_json_atomic

STATE_PATH = config_path('model_release_watch.json')
STATE_VERSION = 2
DECISIONS = ('deferred', 'declined')
MAX_REASON_CHARS = 500
MAX_SOURCE_URLS = 8


class ReleaseWatchError(ValueError):
    """The watch state or a requested review cannot be used."""


_bridge.register_error_type('ReleaseWatchError', lambda _resp, msg: ReleaseWatchError(msg))


def release_candidates(templates: list[dict]) -> tuple[dict, list[dict]]:
    from lib.model_routing.world_catalog import withheld_catalog_models
    res = _bridge.call('mc_rw_release_candidates', {
        'templates': templates, 'withheld': withheld_catalog_models(templates),
    }, sanitize=True)
    return dict(res['feeds']), list(res['candidates'])


def _update_state(state_path: str, mutator):
    try:
        return update_json_atomic(state_path, mutator, default=None, strict=True)
    except JsonStoreReadError as exc:
        raise ReleaseWatchError(f'release watch state is unreadable: {exc}') from exc


def _load_templates(templates):
    if templates is not None:
        return templates
    from lib.provider.provider_template_recipes import load_provider_templates
    return load_provider_templates()


def release_watch_report(*, templates: list[dict] | None = None, state_path: str = STATE_PATH, now: datetime | None = None) -> dict:
    feeds, candidates = release_candidates(_load_templates(templates))
    if not feeds:
        return {'status': 'unavailable', 'feeds': {}, 'new': [], 'deferred': [], 'baseline': 0}
    stamp = (now or datetime.now()).isoformat(timespec='seconds')
    holder: dict = {}

    def settle(state):
        res = _bridge.call('mc_rw_settle_state', {'state': state, 'feeds': feeds, 'candidates': candidates, 'stamp': stamp}, sanitize=True)
        holder['report'] = res['report']
        return res['next_state']

    _update_state(state_path, settle)
    return dict(holder['report'])


def record_review(identity: str, decision: str, reason: str, source_urls=(), *,
                  templates: list[dict] | None = None, state_path: str = STATE_PATH, today: date | None = None) -> dict:
    _feeds, candidates = release_candidates(_load_templates(templates))
    review = dict(_bridge.call('mc_rw_prepare_review', {
        'identity': str(identity or ''), 'decision': str(decision or ''), 'reason': str(reason or ''),
        'source_urls': list(source_urls), 'candidates': candidates, 'today': (today or date.today()).isoformat(),
    }, sanitize=True))

    def apply(state):
        return _bridge.call('mc_rw_apply_review', {'state': state, 'identity': identity, 'review': review}, sanitize=True)

    _update_state(state_path, apply)
    return review


def baseline_identities(*, state_path: str = STATE_PATH) -> list[str]:
    try:
        state = read_json(state_path, default=None, strict=True)
    except JsonStoreReadError as exc:
        raise ReleaseWatchError(f'release watch state is unreadable: {exc}') from exc
    return list(_bridge.call('mc_rw_baseline_identities', {'state': state}, sanitize=True))


__all__ = ['DECISIONS', 'MAX_REASON_CHARS', 'MAX_SOURCE_URLS', 'ReleaseWatchError',
           'STATE_PATH', 'baseline_identities', 'record_review', 'release_candidates', 'release_watch_report']
