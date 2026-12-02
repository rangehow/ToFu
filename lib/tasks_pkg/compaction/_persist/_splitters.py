"""Format-aware per-tool splitters for oversized tool results (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._constants import _PERSIST_PREVIEW_CHARS
from lib.tasks_pkg.compaction._persist._helpers import _VERT_BLOCK_RE
from lib.tasks_pkg.persist_registry import register as _register_label

logger = get_logger(__name__)


def _execute_split_plan(plan: dict | None, tool_label: str, persist_dir: str) -> str | None:
    if not plan:
        return None
    index_lines = list(plan["headerLines"])
    files_written = 0
    for item in plan["items"]:
        filepath = str(item["filepath"])
        try:
            with open(filepath, "w", encoding="utf-8") as f:
                f.write(str(item["body"]))
            files_written += 1
            _register_label(filepath, str(item["tool"]), str(item["label"]))
        except Exception as e:
            logger.warning("[Persist] Failed to write split file %s: %s", filepath, e)
            continue
        index_lines.extend(item["indexLines"])
    if files_written < 2:
        return None
    logger.info(
        "[Persist] %s split into %d files in %s", tool_label, files_written, persist_dir
    )
    return "\n".join(index_lines)


def _persist_web_search_split(
    content: str, persist_dir: str, safe_id: str
) -> str | None:
    """Split web_search results into per-result files."""
    vert_blocks = _VERT_BLOCK_RE.findall(content)
    plan = _rust_bridge.call(
        "persist_plan_web_search",
        {
            "content": content,
            "persist_dir": persist_dir,
            "safe_id": safe_id,
            "relocate_vert": bool(vert_blocks),
        },
    )
    if not plan:
        return None
    index_lines = list(plan["headerLines"])
    files_written = 0
    for item in plan["items"]:
        filepath = str(item["filepath"])
        try:
            with open(filepath, "w", encoding="utf-8") as f:
                f.write(str(item["body"]))
            files_written += 1
            _register_label(filepath, str(item["tool"]), str(item["label"]))
        except Exception as e:
            logger.warning("[Persist] Failed to write split file %s: %s", filepath, e)
            continue
        authority = str(item.get("authority") or "")
        _auth_line = f'\n    Authority: {authority}' if authority else ''
        index_lines.append(str(item["indexHead"]) + _auth_line + str(item["indexTail"]))
        if item.get("previewLine"):
            index_lines.append(str(item["previewLine"]))
    if files_written < 2:
        return None
    logger.info(
        "[Persist] web_search split into %d files in %s", files_written, persist_dir
    )
    return "\n".join(index_lines)


def _persist_search_files_split(
    content: str, persist_dir: str, safe_id: str
) -> str | None:
    """Split search_files results by source file into per-file result files."""
    plan = _rust_bridge.call(
        "persist_plan_search_files",
        {"content": content, "persist_dir": persist_dir, "safe_id": safe_id},
    )
    return _execute_split_plan(plan, "search_files", persist_dir)


def _persist_find_files_split(
    content: str, persist_dir: str, safe_id: str
) -> str | None:
    """Split batch ``find_files`` results into per-search files."""
    plan = _rust_bridge.call(
        "persist_plan_find_files",
        {"content": content, "persist_dir": persist_dir, "safe_id": safe_id},
    )
    return _execute_split_plan(plan, "find_files", persist_dir)


def _persist_fetch_url_split(
    content: str, persist_dir: str, safe_id: str
) -> str | None:
    """Split batch ``fetch_url`` results into per-URL files."""
    plan = _rust_bridge.call(
        "persist_plan_fetch_url",
        {"content": content, "persist_dir": persist_dir, "safe_id": safe_id},
    )
    return _execute_split_plan(plan, "fetch_url", persist_dir)


def _generate_web_search_preview(content: str) -> str:
    """Generate a compact structured preview of web_search results."""
    return str(
        _rust_bridge.call(
            "persist_web_search_preview",
            {"content": content, "preview_chars": int(_PERSIST_PREVIEW_CHARS)},
        )
    )
