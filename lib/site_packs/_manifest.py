"""Site pack manifest parsing and validation (tofu.site-pack/v1, Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass, field

from lib.server_boot._tail_bridge import call as _tail_call, get_bridge as _tail_bridge

MAX_INLINE_SCHEMA_CHARS = 8192


class ManifestError(ValueError):
    """A pack file failed schema or semantic validation."""


@dataclass(frozen=True)
class PackAuth:
    login_url: str
    label: str = ''
    aliases: tuple[str, ...] = ()
    access_strategy: str = 'browser_first'
    risk_notice: str = ''
    risk_note_key: str = ''
    fields: tuple[dict, ...] = ()
    domain: str = ''
    project: bool = True


@dataclass(frozen=True)
class PackOperation:
    name: str
    description: str
    access: str
    input_schema: dict
    output_schema: dict
    session: str
    window_mode: str
    timeout: int
    min_interval_s: int
    cooldown_s: int
    steps: tuple[dict, ...] = field(default_factory=tuple)


@dataclass(frozen=True)
class PackManifest:
    id: str
    name: str
    version: int
    routing_hint: str
    domains: tuple[str, ...]
    aliases: tuple[str, ...]
    auth: PackAuth | None
    operations: tuple[PackOperation, ...]
    source_path: str = ''


def _manifest_from_dict(data: dict) -> PackManifest:
    a = data.get('auth')
    auth = PackAuth(**{
        **a, 'aliases': tuple(a['aliases']), 'fields': tuple(dict(f) for f in a['fields']),
    }) if a else None
    ops = tuple(PackOperation(**{**op, 'steps': tuple(op['steps'])}) for op in data['operations'])
    return PackManifest(**{
        **data, 'domains': tuple(data['domains']), 'aliases': tuple(data['aliases']),
        'auth': auth, 'operations': ops,
    })


def parse_manifest(raw: dict, *, source: str) -> PackManifest:
    """Validate one pack document in Rust and return its typed manifest."""
    try:
        parsed = _tail_call('site_packs.parse_manifest', {'raw': raw, 'source': source},
                            sanitize=True, strict=False)
    except _tail_bridge().RustRpcError as exc:
        if exc.error_type == 'ManifestError':
            raise ManifestError(exc.message) from None
        raise
    return _manifest_from_dict(parsed)
