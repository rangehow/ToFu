"""Owner-scoped, non-executable observations from generic browser research (Rust-backed)."""

from __future__ import annotations

import time

from lib.log import get_logger

from . import _rust_bridge

logger = get_logger(__name__)

SITE_OBSERVATION_SCHEMA_VERSION = 1
SITE_OBSERVATION_OPERATION = "research"
SITE_OBSERVATION_MAX_BYTES = 4_096
SITE_OBSERVATION_MAX_HINTS = 5
SITE_OBSERVATION_MAX_SHAPE_ENTRIES = 12
_STORAGE_DEADLINE_SECONDS = 0.25


def _owner_id(owner_user_id: str | int) -> int:
    return int(_rust_bridge.call('site_obs_owner_id_int', {'val': owner_user_id}, sanitize=True))


def _origin(url: str) -> str:
    return str(_rust_bridge.call('site_obs_origin_of_url', {'url': str(url or '')}))


def _template_path(url: str) -> str:
    return str(_rust_bridge.call('site_obs_template_path', {'url': str(url or '')}))


def site_observation_identity(url: str, *, operation: str = SITE_OBSERVATION_OPERATION) -> dict:
    return _rust_bridge.call('site_obs_identity', {
        'url': str(url or ''), 'operation': str(operation or ''),
    })


def distill_site_observation(analysis: dict, *, elapsed_ms: int = 0) -> dict:
    """Return the bounded persistence projection for authorized analysis."""
    return _rust_bridge.call('site_obs_distill', {
        'analysis': analysis, 'elapsed_ms': int(elapsed_ms or 0),
    }, sanitize=True, nonjson_as_null=True)


def load_site_observation(
    owner_user_id: str | int,
    url: str,
    *,
    operation: str = SITE_OBSERVATION_OPERATION,
) -> dict | None:
    """Best-effort lookup; storage failure must never break page research."""
    try:
        from lib.storage import get_storage_client
        from lib.storage.retry import decline_storage_wait, storage_wait_owner

        identity = site_observation_identity(url, operation=operation)
        with storage_wait_owner(decline_storage_wait):
            return get_storage_client().query(
                "browser.site_observation.get",
                {"owner_user_id": _owner_id(owner_user_id), **identity,
                 "now_ms": int(time.time() * 1000)},
                deadline=_STORAGE_DEADLINE_SECONDS,
            )
    except Exception as exc:
        logger.debug("[BrowserResearch] site observation lookup unavailable: %s", exc)
        return None


def record_site_observation(
    owner_user_id: str | int,
    url: str,
    *,
    observation: dict | None = None,
    outcome: str = "success",
    operation: str = SITE_OBSERVATION_OPERATION,
) -> dict | None:
    """Best-effort bounded update after a live research outcome."""
    try:
        from lib.storage import get_storage_client
        from lib.storage.retry import decline_storage_wait, storage_wait_owner

        identity = site_observation_identity(url, operation=operation)
        payload = {
            "owner_user_id": _owner_id(owner_user_id),
            **identity,
            "outcome": str(outcome or ""),
            "observed_at_ms": int(time.time() * 1000),
        }
        if observation is not None:
            payload["observation"] = observation
        with storage_wait_owner(decline_storage_wait):
            return get_storage_client(write=True).command(
                "browser.site_observation.record", payload, command_id=None,
                deadline=_STORAGE_DEADLINE_SECONDS,
            )
    except Exception as exc:
        logger.debug("[BrowserResearch] site observation write unavailable: %s", exc)
        return None


def render_site_observation(observation: dict | None) -> str:
    """Render a small advisory block; current live evidence always wins."""
    return str(_rust_bridge.call('site_obs_render', {'observation': observation}, sanitize=True))


def render_adapter_promotion(observation: dict | None) -> str:
    """Suggest human-reviewed promotion only after measured stable reuse."""
    return str(_rust_bridge.call(
        'site_obs_render_promotion', {'observation': observation}, sanitize=True,
    ))


__all__ = [
    "SITE_OBSERVATION_MAX_BYTES", "SITE_OBSERVATION_SCHEMA_VERSION",
    "distill_site_observation", "load_site_observation",
    "record_site_observation", "render_site_observation",
    "render_adapter_promotion",
    "site_observation_identity",
]
