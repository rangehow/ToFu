"""Declared site-domain scope for adapter execution on BrowserPage (Rust-backed)."""

from dataclasses import dataclass

from . import _rust_bridge


def matches_site_domain(url: str, domains: tuple[str, ...]) -> bool:
    return bool(_rust_bridge.call(
        'matches_site_domain', {'url': str(url or ''), 'domains': list(domains or ())},
    ))


@dataclass(frozen=True)
class SiteScope:
    domains: tuple[str, ...]
    site: str
    login_url: str = ''

    def __post_init__(self):
        object.__setattr__(self, 'domains', tuple(self.domains))

    def require(self, url: str, *, redirect: bool) -> None:
        _rust_bridge.call('site_scope_check', {
            'url': str(url or ''),
            'domains': list(self.domains),
            'site': self.site,
            'login_url': self.login_url,
            'redirect': bool(redirect),
        })
