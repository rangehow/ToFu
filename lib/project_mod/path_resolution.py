"""Multi-root-aware project path resolution (Rust-backed)."""

from lib.log import get_logger
from lib.project_mod import _rust_bridge
from lib.project_mod.config import UnknownWorkspaceRootError, resolve_namespaced_path

logger = get_logger(__name__)


def _resolve_base(base_path, rel_path, conv_id=None):
    """Resolve base_path + rel_path, supporting multi-root 'name:path' syntax."""
    parsed = _rust_bridge.call('guard_parse_namespaced_root', {
        'rel_path': rel_path if isinstance(rel_path, str) else '',
    })
    if parsed is not None:
        _name, _rest = parsed
        try:
            return resolve_namespaced_path(rel_path, conv_id=conv_id)
        except ValueError as _ve:
            logger.warning('[Tools] namespaced path %r: unknown root %r — '
                           'refusing to fall through to primary '
                           '(would risk silent clobber). %s',
                           rel_path, _name, _ve)
            msg = _rust_bridge.call('guard_format_unknown_root_error', {
                'name': _name,
                'rel_path': rel_path,
                'detail': str(_ve),
                'base_path': str(base_path),
            })
            raise UnknownWorkspaceRootError(msg) from _ve
    return base_path, rel_path
