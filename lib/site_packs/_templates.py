"""Shared parameter grammar for manifest references, URLs and form values (Rust-backed)."""

from lib.server_boot._tail_bridge import call as _tail_call


def template_params(template: str) -> set[str]:
    return set(_tail_call('site_packs.template_params', {'template': template or ''}))


def render_template(template: str, params: dict) -> str:
    """Render URL parameters, including explicitly requested floor transforms."""
    return _tail_call('site_packs.render_template', {
        'template': template or '',
        'params': params or {},
    }, sanitize=True, strict=False)


def render_value(template: str, params: dict) -> str:
    return _tail_call('site_packs.render_value', {
        'template': template or '',
        'params': params or {},
    }, sanitize=True, strict=False)
