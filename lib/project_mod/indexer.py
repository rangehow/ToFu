"""Context generation for project co-pilot.

``.gitignore`` maintenance and prompt context assembly are backed by
``tofu-project-cli`` (``packages/tofu-project/src/context_core.rs``).
"""
import os

from lib.agent_loop.agent_artifacts import GITIGNORE_PATTERN as _TOFU_ARTIFACT_GLOB
from lib.log import get_logger
from lib.project_mod import _rust_bridge
from lib.project_mod.config import _lock, _roots, _state

logger = get_logger(__name__)

_JOURNAL_FILE = 'JOURNAL.md'
_TOFU_ARTIFACT_IGNORES = (_TOFU_ARTIFACT_GLOB,)


def _within_git_tree(path: str) -> bool:
    try:
        cur = os.path.abspath(path)
    except OSError as e:
        logger.debug('[Context] _within_git_tree abspath failed for %s: %s', path, e)
        return False
    return bool(_rust_bridge.call('ctx_within_git_tree', {'path': cur}))


def _gitignore_has_entry(existing_lines: set, entry: str) -> bool:
    return bool(_rust_bridge.call('ctx_gitignore_has_entry', {
        'existing_lines': list(existing_lines), 'entry': entry,
    }))


def _ensure_gitignored(root: str, entries, header: str) -> None:
    added = _rust_bridge.call('ctx_ensure_gitignored', {
        'root': str(root), 'entries': list(entries), 'header': header,
    })
    if added:
        logger.info('[Context] Added %s to %s', added, os.path.join(root, '.gitignore'))


def get_context_for_prompt(base_path=None, conv_id=None, *, include_guidance=True):
    with _lock:
        path = base_path or (None if conv_id else _state['path'])
    if conv_id:
        from lib.project_mod.config import get_conv_roots
        _roots_snapshot = get_conv_roots(conv_id)
    else:
        with _lock:
            _roots_snapshot = {rn: rs.copy() for rn, rs in _roots.items()}
    extra_roots = {rn: rs for rn, rs in _roots_snapshot.items()
                   if rs.get('path') != path}
    if not path:
        return None

    primary_name = None
    primary_is_ro = False
    for _rn, _rs in _roots_snapshot.items():
        if _rs.get('path') == path:
            if primary_name is None:
                primary_name = _rn
            if _rs.get('access') == 'ro':
                primary_is_ro = True
    primary_name = primary_name or os.path.basename(path)

    logger.debug('[Context] Building prompt for path=%s, extra_roots=%s',
                 path, list(extra_roots.keys()) if extra_roots else '[]')

    lat_class = None
    multiplier = None
    try:
        from lib.cross_dc import get_latency_class, get_timeout_multiplier
        lat_class = get_latency_class(path)
        if lat_class in ('slow', 'very_slow'):
            multiplier = float(get_timeout_multiplier(path))
    except Exception as e:
        logger.debug('[Indexer] cross_dc info unavailable: %s', e)

    rendered_guidance = ''
    if include_guidance:
        from lib.project_mod.instructions import read_root_guidance, render_guidance
        rule_rows = []
        for root in dict.fromkeys([path, *(rs['path'] for rs in extra_roots.values())]):
            rule_rows.extend(read_root_guidance(root))
        rendered_guidance = render_guidance(rule_rows)

    return _rust_bridge.call('ctx_build_prompt', {
        'path': path,
        'primary_name': primary_name,
        'primary_is_ro': primary_is_ro,
        'extra_roots': [
            [rn, rs['path'], rs.get('access') == 'ro']
            for rn, rs in extra_roots.items()
        ],
        'latency_class': lat_class,
        'timeout_multiplier': multiplier,
        'rendered_guidance': rendered_guidance,
        'journal_file': _JOURNAL_FILE,
    })
