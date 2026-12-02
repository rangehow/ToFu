"""lib/memory/storage — file I/O, frontmatter, and CRUD facade."""

from lib.log import get_logger

logger = get_logger(__name__)

from ._dirs import (  # noqa: E402,F401
    GLOBAL_MEMORY_DIR, GLOBAL_MEMORY_SUBDIR, LEGACY_PROJECT_MEMORY_SUBDIR,
    MIN_DESCRIPTION_LENGTH, PROJECT_MEMORY_SUBDIR, PROJECT_SKILLS_SUBDIR,
    SERVER_GLOBAL_MEMORY_SUBPATH, SERVER_GLOBAL_SKILLS_SUBPATH,
    _PROJECT_ROOT, _ensure_dir, _get_global_memory_dir, _iter_roots,
    _migrate_one_root_globals, _migrate_project_flat_memories,
    _migrate_server_store_packages, _migrated_roots, _server_data_dir,
    _server_global_memory_dir, _server_global_skills_dir,
    resolve_skills_dir, resolve_target_dir, run_storage_migrations,
)
from ._frontmatter import (  # noqa: E402,F401
    _FM_RE, _build_frontmatter, _coerce_str_list, _extract_package_metadata, _parse_frontmatter,
)
from ._files import (  # noqa: E402,F401
    _check_memory_eligible, _list_memories_in_dir, _list_skill_packages_in_dir,
    _make_memory_id, _memory_from_file, _write_memory_file, is_active_lesson,
)
from ._crud import (  # noqa: E402,F401
    MemoryRevisionConflict, clear_memories, create_memory, delete_memory,
    get_eligible_memories, get_enabled_memories, get_memory, has_eligible_memories,
    iter_eligible_memories, iter_lesson_records, list_all_memories, list_memories,
    load_eligible_memories, merge_memories, resident_eligible_memories,
    supersede_memory, toggle_memory, update_memory, verify_memory,
)

__all__ = [
    'GLOBAL_MEMORY_DIR', 'GLOBAL_MEMORY_SUBDIR', 'PROJECT_MEMORY_SUBDIR', 'MIN_DESCRIPTION_LENGTH',
    'SERVER_GLOBAL_MEMORY_SUBPATH', 'LEGACY_PROJECT_MEMORY_SUBDIR',
    'PROJECT_SKILLS_SUBDIR', 'SERVER_GLOBAL_SKILLS_SUBPATH',
    'list_all_memories', 'list_memories', 'get_memory', 'get_enabled_memories',
    'get_eligible_memories', 'has_eligible_memories', 'iter_eligible_memories',
    'iter_lesson_records', 'load_eligible_memories', 'resident_eligible_memories',
    'is_active_lesson', 'MemoryRevisionConflict', 'create_memory', 'update_memory',
    'supersede_memory', 'verify_memory', 'delete_memory', 'clear_memories',
    'merge_memories', 'toggle_memory', 'resolve_target_dir', 'resolve_skills_dir',
    'run_storage_migrations',
]
