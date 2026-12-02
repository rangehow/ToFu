#!/usr/bin/env python3
"""Minimal stdlib-only out-of-process JSON-RPC worker for `tofu-pyhost`.

Strictly isolates the two genuinely third-party Python boundaries per
`docs/RUST_REWRITE_EVIDENCE.md`:
  1. `documents`: C-bound Python document extractors/generators
     (`pymupdf`/fitz, `pymupdf4llm`, `python-pptx`, `python-docx`, `pdfplumber`, `pypdf`)
  2. `plugins`: third-party Python plugins (e.g., `plugins/tofu-trading` and
     `tofu.tools` entry points), strictly opt-in allow-listed per owner.

Protocol (`tofu.pyhost/v1`):
  - Reads one JSON object per line on stdin:
      {"protocol": "tofu.pyhost/v1", "id": 1, "owner_id": 7, "method": "...", "params": {...}}
  - Writes one JSON object per line on stdout:
      {"protocol": "tofu.pyhost/v1", "id": 1, "ok": true, "result": {...}}
      {"protocol": "tofu.pyhost/v1", "id": 1, "ok": false, "error": {"code": "...", "message": "..."}}
  - Exits cleanly with code 0 on stdin EOF.
  - Reads ZERO environment knobs (all configuration arrives via CLI args/params).
"""

from __future__ import annotations

import argparse
import importlib
import importlib.metadata
import importlib.util
import json
import os
from pathlib import Path
import sys
import traceback
from typing import Any

PROTOCOL_VERSION = "tofu.pyhost/v1"
DEFAULT_MAX_CHARS = 200_000


class WorkerError(Exception):
    """Structured error returned over `tofu.pyhost/v1`."""

    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code
        self.message = message


def _has_module(name: str) -> bool:
    try:
        return importlib.util.find_spec(name) is not None
    except Exception:
        return False


def _resolve_confined_path(
    workspace: Path | None,
    raw_path: str,
    *,
    must_exist: bool,
) -> Path:
    if not isinstance(raw_path, str) or not raw_path.strip():
        raise WorkerError("invalid_params", "path must be a non-empty string")
    candidate = Path(raw_path.strip())
    if workspace is not None:
        ws_real = workspace.resolve()
        if candidate.is_absolute():
            resolved = candidate.resolve()
        else:
            resolved = (ws_real / candidate).resolve()
        try:
            resolved.relative_to(ws_real)
        except ValueError as exc:
            raise WorkerError(
                "path_escape",
                f"path {raw_path!r} escapes owner workspace {str(ws_real)!r}",
            ) from exc
    else:
        resolved = candidate.resolve()
    if must_exist and not resolved.is_file():
        raise WorkerError("not_found", f"file not found: {raw_path}")
    return resolved


def _bounded_text(text: str, max_chars: int) -> tuple[str, bool]:
    limit = max(1, min(max_chars, 2_000_000))
    if len(text) <= limit:
        return text, False
    return text[:limit], True


# ── Document Handlers (`--mode documents`) ───────────────────────────────────


class DocumentsHost:
    """Out-of-process document extractor/generator using C-bound Python libraries."""

    def __init__(self, owner_id: int, workspace: Path | None) -> None:
        self.owner_id = owner_id
        self.workspace = workspace

    def capabilities(self) -> dict[str, Any]:
        return {
            "mode": "documents",
            "owner_id": self.owner_id,
            "pid": os.getpid(),
            "libraries": {
                "pymupdf": _has_module("fitz"),
                "pymupdf4llm": _has_module("pymupdf4llm"),
                "python_pptx": _has_module("pptx"),
                "python_docx": _has_module("docx"),
                "pdfplumber": _has_module("pdfplumber"),
                "pypdf": _has_module("pypdf"),
            },
            "methods": [
                "health",
                "capabilities",
                "pdf.extract_text",
                "pdf.to_markdown",
                "pdf.metadata",
                "pptx.read",
                "pptx.create",
                "docx.read",
                "docx.create",
                "doc.extract",
            ],
        }

    def dispatch(self, method: str, params: dict[str, Any]) -> Any:
        if method in ("health", "capabilities"):
            return self.capabilities()
        if method == "pdf.extract_text":
            return self._pdf_extract_text(params)
        if method == "pdf.to_markdown":
            return self._pdf_to_markdown(params)
        if method == "pdf.metadata":
            return self._pdf_metadata(params)
        if method == "pptx.read":
            return self._pptx_read(params)
        if method == "pptx.create":
            return self._pptx_create(params)
        if method == "docx.read":
            return self._docx_read(params)
        if method == "docx.create":
            return self._docx_create(params)
        if method == "doc.extract":
            return self._doc_extract(params)
        raise WorkerError("unknown_method", f"unsupported documents method: {method}")

    def _page_indices(self, total_pages: int, params: dict[str, Any]) -> list[int]:
        raw_pages = params.get("pages")
        if isinstance(raw_pages, list) and raw_pages:
            indices: list[int] = []
            for p in raw_pages:
                if isinstance(p, int) and 1 <= p <= total_pages:
                    indices.append(p - 1)
            return indices
        start = int(params.get("start_page") or 1)
        end = int(params.get("end_page") or total_pages)
        start = max(1, min(start, total_pages)) if total_pages > 0 else 1
        end = max(start, min(end, total_pages)) if total_pages > 0 else 0
        return list(range(start - 1, end))

    def _pdf_extract_text(self, params: dict[str, Any]) -> dict[str, Any]:
        path = _resolve_confined_path(self.workspace, params.get("path", ""), must_exist=True)
        max_chars = int(params.get("max_chars") or DEFAULT_MAX_CHARS)
        if _has_module("fitz"):
            import fitz  # type: ignore[import-untyped]

            doc = fitz.open(str(path))
            try:
                total = len(doc)
                indices = self._page_indices(total, params)
                pages_out = []
                chunks = []
                for idx in indices:
                    page_text = doc[idx].get_text("text") or ""
                    pages_out.append({"page": idx + 1, "text": page_text})
                    chunks.append(page_text)
                joined, truncated = _bounded_text("\n\n".join(chunks), max_chars)
                meta = {str(k): str(v) for k, v in (doc.metadata or {}).items() if v is not None}
                return {
                    "backend": "pymupdf",
                    "path": str(path),
                    "page_count": total,
                    "pages": pages_out,
                    "text": joined,
                    "truncated": truncated,
                    "metadata": meta,
                }
            finally:
                doc.close()
        if _has_module("pdfplumber"):
            import pdfplumber  # type: ignore[import-untyped]

            with pdfplumber.open(str(path)) as pdf:
                total = len(pdf.pages)
                indices = self._page_indices(total, params)
                pages_out = []
                chunks = []
                for idx in indices:
                    page_text = pdf.pages[idx].extract_text() or ""
                    pages_out.append({"page": idx + 1, "text": page_text})
                    chunks.append(page_text)
                joined, truncated = _bounded_text("\n\n".join(chunks), max_chars)
                return {
                    "backend": "pdfplumber",
                    "path": str(path),
                    "page_count": total,
                    "pages": pages_out,
                    "text": joined,
                    "truncated": truncated,
                    "metadata": {},
                }
        if _has_module("pypdf"):
            from pypdf import PdfReader  # type: ignore[import-untyped]

            reader = PdfReader(str(path))
            total = len(reader.pages)
            indices = self._page_indices(total, params)
            pages_out = []
            chunks = []
            for idx in indices:
                page_text = reader.pages[idx].extract_text() or ""
                pages_out.append({"page": idx + 1, "text": page_text})
                chunks.append(page_text)
            joined, truncated = _bounded_text("\n\n".join(chunks), max_chars)
            return {
                "backend": "pypdf",
                "path": str(path),
                "page_count": total,
                "pages": pages_out,
                "text": joined,
                "truncated": truncated,
                "metadata": {},
            }
        raise WorkerError(
            "dependency_missing",
            "no PDF library installed (expected pymupdf/fitz, pdfplumber, or pypdf)",
        )

    def _pdf_to_markdown(self, params: dict[str, Any]) -> dict[str, Any]:
        path = _resolve_confined_path(self.workspace, params.get("path", ""), must_exist=True)
        max_chars = int(params.get("max_chars") or DEFAULT_MAX_CHARS)
        if _has_module("pymupdf4llm"):
            import pymupdf4llm  # type: ignore[import-untyped]

            raw_pages = params.get("pages")
            page_list = (
                [int(p) - 1 for p in raw_pages if isinstance(p, int) and p >= 1]
                if isinstance(raw_pages, list) and raw_pages
                else None
            )
            md = pymupdf4llm.to_markdown(str(path), pages=page_list)
            bounded, truncated = _bounded_text(md or "", max_chars)
            return {
                "backend": "pymupdf4llm",
                "path": str(path),
                "markdown": bounded,
                "truncated": truncated,
            }
        extracted = self._pdf_extract_text(params)
        return {
            "backend": f"{extracted['backend']}-fallback",
            "path": extracted["path"],
            "markdown": extracted["text"],
            "truncated": extracted["truncated"],
        }

    def _pdf_metadata(self, params: dict[str, Any]) -> dict[str, Any]:
        path = _resolve_confined_path(self.workspace, params.get("path", ""), must_exist=True)
        if _has_module("fitz"):
            import fitz  # type: ignore[import-untyped]

            doc = fitz.open(str(path))
            try:
                dims = [
                    {
                        "page": idx + 1,
                        "width": float(page.rect.width),
                        "height": float(page.rect.height),
                    }
                    for idx, page in enumerate(doc)
                ]
                meta = {str(k): str(v) for k, v in (doc.metadata or {}).items() if v is not None}
                return {
                    "backend": "pymupdf",
                    "path": str(path),
                    "page_count": len(doc),
                    "metadata": meta,
                    "pages": dims,
                }
            finally:
                doc.close()
        if _has_module("pypdf"):
            from pypdf import PdfReader  # type: ignore[import-untyped]

            reader = PdfReader(str(path))
            return {
                "backend": "pypdf",
                "path": str(path),
                "page_count": len(reader.pages),
                "metadata": {
                    str(k): str(v) for k, v in (reader.metadata or {}).items() if v is not None
                },
                "pages": [],
            }
        raise WorkerError("dependency_missing", "no PDF library installed")

    def _pptx_read(self, params: dict[str, Any]) -> dict[str, Any]:
        if not _has_module("pptx"):
            raise WorkerError("dependency_missing", "python-pptx is not installed")
        from pptx import Presentation  # type: ignore[import-untyped]

        path = _resolve_confined_path(self.workspace, params.get("path", ""), must_exist=True)
        prs = Presentation(str(path))
        slides_out = []
        for idx, slide in enumerate(prs.slides, start=1):
            title = ""
            if slide.shapes.title is not None and slide.shapes.title.has_text_frame:
                title = slide.shapes.title.text.strip()
            texts = []
            tables = []
            for shape in slide.shapes:
                if shape.has_text_frame:
                    t = shape.text_frame.text.strip()
                    if t:
                        texts.append(t)
                if shape.has_table:
                    rows = []
                    for row in shape.table.rows:
                        rows.append([cell.text.strip() for cell in row.cells])
                    tables.append(rows)
            notes = ""
            if slide.has_notes_slide and slide.notes_slide.notes_text_frame is not None:
                notes = slide.notes_slide.notes_text_frame.text.strip()
            slides_out.append(
                {
                    "index": idx,
                    "title": title,
                    "texts": texts,
                    "tables": tables,
                    "notes": notes,
                }
            )
        return {
            "backend": "python-pptx",
            "path": str(path),
            "slide_count": len(slides_out),
            "slides": slides_out,
        }

    def _pptx_create(self, params: dict[str, Any]) -> dict[str, Any]:
        if not _has_module("pptx"):
            raise WorkerError("dependency_missing", "python-pptx is not installed")
        from pptx import Presentation  # type: ignore[import-untyped]

        path = _resolve_confined_path(self.workspace, params.get("path", ""), must_exist=False)
        path.parent.mkdir(parents=True, exist_ok=True)
        slides_spec = params.get("slides")
        if not isinstance(slides_spec, list) or not slides_spec:
            raise WorkerError("invalid_params", "pptx.create requires non-empty slides array")
        prs = Presentation()
        for spec in slides_spec:
            if not isinstance(spec, dict):
                continue
            title_text = str(spec.get("title") or "")
            bullets = spec.get("bullets") or []
            body_text = str(spec.get("body") or "")
            notes_text = str(spec.get("notes") or "")
            layout_idx = 1 if (bullets or body_text) else 0
            layout = prs.slide_layouts[min(layout_idx, len(prs.slide_layouts) - 1)]
            slide = prs.slides.add_slide(layout)
            if slide.shapes.title is not None and title_text:
                slide.shapes.title.text = title_text
            if (bullets or body_text) and len(slide.placeholders) > 1:
                tf = slide.placeholders[1].text_frame
                first = True
                if body_text:
                    tf.text = body_text
                    first = False
                for item in bullets:
                    if first:
                        tf.text = str(item)
                        first = False
                    else:
                        p = tf.add_paragraph()
                        p.text = str(item)
            if notes_text:
                slide.notes_slide.notes_text_frame.text = notes_text
        prs.save(str(path))
        return {
            "backend": "python-pptx",
            "path": str(path),
            "slide_count": len(prs.slides),
            "bytes": path.stat().st_size,
        }

    def _docx_read(self, params: dict[str, Any]) -> dict[str, Any]:
        if not _has_module("docx"):
            raise WorkerError("dependency_missing", "python-docx is not installed")
        import docx  # type: ignore[import-untyped]

        path = _resolve_confined_path(self.workspace, params.get("path", ""), must_exist=True)
        max_chars = int(params.get("max_chars") or DEFAULT_MAX_CHARS)
        doc = docx.Document(str(path))
        paragraphs = [p.text for p in doc.paragraphs if p.text.strip()]
        tables = []
        for tbl in doc.tables:
            tables.append([[cell.text.strip() for cell in row.cells] for row in tbl.rows])
        text, truncated = _bounded_text("\n\n".join(paragraphs), max_chars)
        return {
            "backend": "python-docx",
            "path": str(path),
            "paragraph_count": len(paragraphs),
            "paragraphs": paragraphs,
            "tables": tables,
            "text": text,
            "truncated": truncated,
        }

    def _docx_create(self, params: dict[str, Any]) -> dict[str, Any]:
        if not _has_module("docx"):
            raise WorkerError("dependency_missing", "python-docx is not installed")
        import docx  # type: ignore[import-untyped]

        path = _resolve_confined_path(self.workspace, params.get("path", ""), must_exist=False)
        path.parent.mkdir(parents=True, exist_ok=True)
        doc = docx.Document()
        title = str(params.get("title") or "").strip()
        if title:
            doc.add_heading(title, level=0)
        blocks = params.get("blocks") or []
        if isinstance(blocks, list):
            for blk in blocks:
                if isinstance(blk, str):
                    doc.add_paragraph(blk)
                    continue
                if not isinstance(blk, dict):
                    continue
                btype = str(blk.get("type") or "paragraph")
                text = str(blk.get("text") or "")
                if btype == "heading":
                    level = max(1, min(int(blk.get("level") or 1), 9))
                    doc.add_heading(text, level=level)
                elif btype == "bullet":
                    doc.add_paragraph(text, style="List Bullet")
                elif btype == "table":
                    rows = blk.get("rows") or []
                    if isinstance(rows, list) and rows and isinstance(rows[0], list):
                        cols = max(len(r) for r in rows if isinstance(r, list))
                        if cols > 0:
                            table = doc.add_table(rows=len(rows), cols=cols)
                            for r_idx, row in enumerate(rows):
                                for c_idx, val in enumerate(row[:cols]):
                                    table.cell(r_idx, c_idx).text = str(val)
                else:
                    doc.add_paragraph(text)
        paragraphs = params.get("paragraphs") or []
        if isinstance(paragraphs, list):
            for item in paragraphs:
                if isinstance(item, str):
                    doc.add_paragraph(item)
                elif isinstance(item, dict) and item.get("text") is not None:
                    doc.add_paragraph(str(item.get("text")))
        doc.save(str(path))
        return {
            "backend": "python-docx",
            "path": str(path),
            "bytes": path.stat().st_size,
        }

    def _doc_extract(self, params: dict[str, Any]) -> dict[str, Any]:
        path = _resolve_confined_path(self.workspace, params.get("path", ""), must_exist=True)
        ext = path.suffix.lower()
        if ext == ".pdf":
            return self._pdf_extract_text(params)
        if ext == ".pptx":
            return self._pptx_read(params)
        if ext == ".docx":
            return self._docx_read(params)
        max_chars = int(params.get("max_chars") or DEFAULT_MAX_CHARS)
        raw = path.read_text(encoding="utf-8", errors="replace")
        bounded, truncated = _bounded_text(raw, max_chars)
        return {
            "backend": "text",
            "path": str(path),
            "text": bounded,
            "truncated": truncated,
        }


# ── Third-Party Plugin Host (`--mode plugins`) ───────────────────────────────


class PluginsHost:
    """Out-of-process opt-in third-party Python plugin host (`TOOL_PLUGINS.md`)."""

    def __init__(
        self,
        owner_id: int,
        allow_plugins: list[str],
        plugin_dirs: list[str],
        plugin_modules: list[str],
    ) -> None:
        self.owner_id = owner_id
        self.allow_plugins: set[str] = {p.strip() for p in allow_plugins if p.strip()}
        self.plugin_dirs = [Path(d).resolve() for d in plugin_dirs if d.strip()]
        self.plugin_modules: dict[str, str] = {}
        for spec in plugin_modules:
            if "=" in spec:
                name, target = spec.split("=", 1)
                if name.strip() and target.strip():
                    self.plugin_modules[name.strip()] = target.strip()
        self._plugins: dict[str, dict[str, Any]] = {}
        self._tools: dict[str, dict[str, Any]] = {}
        self._loaded = False

    def _ensure_loaded(self) -> None:
        if self._loaded:
            return
        self._loaded = True
        for pdir in self.plugin_dirs:
            if pdir.is_dir() and str(pdir) not in sys.path:
                sys.path.insert(0, str(pdir))
        # 1. Explicit module specs (`--plugin-module name=/path/to/plugin.py` or `pkg.mod`)
        for plugin_name in sorted(self.plugin_modules):
            if plugin_name not in self.allow_plugins:
                continue
            target = self.plugin_modules[plugin_name]
            self._load_explicit_module(plugin_name, target)
        # 2. Installed entry points (`tofu.tools`) strictly filtered by `allow_plugins`
        try:
            eps = importlib.metadata.entry_points(group="tofu.tools")
        except Exception:
            eps = []
        for ep in sorted(eps, key=lambda e: (str(e.name), str(e.value))):
            if ep.name not in self.allow_plugins or ep.name in self._plugins:
                continue
            try:
                fn = ep.load()
                self._register_from_callable(ep.name, fn, source=f"entry_point:{ep.value}")
            except Exception as exc:
                self._plugins[ep.name] = {
                    "name": ep.name,
                    "loaded": False,
                    "error": f"{type(exc).__name__}: {exc}",
                    "tools": [],
                }

    def _load_explicit_module(self, plugin_name: str, target: str) -> None:
        try:
            path = Path(target)
            if path.is_file():
                spec = importlib.util.spec_from_file_location(f"tofu_pyhost_plugin_{plugin_name}", path)
                if spec is None or spec.loader is None:
                    raise RuntimeError(f"unable to load plugin module from {target}")
                mod = importlib.util.module_from_spec(spec)
                spec.loader.exec_module(mod)
            else:
                mod = importlib.import_module(target)
            register_fn = getattr(mod, "register_pyhost_tools", None) or getattr(mod, "register", None)
            if callable(register_fn):
                self._register_from_callable(plugin_name, register_fn, source=target)
            else:
                self._plugins[plugin_name] = {
                    "name": plugin_name,
                    "loaded": True,
                    "source": target,
                    "tools": [],
                }
        except Exception as exc:
            self._plugins[plugin_name] = {
                "name": plugin_name,
                "loaded": False,
                "error": f"{type(exc).__name__}: {exc}",
                "tools": [],
            }

    def _register_from_callable(self, plugin_name: str, register_fn: Any, *, source: str) -> None:
        registered_names: list[str] = []

        def _add_tool(spec: Any, **_kw: Any) -> None:
            if isinstance(spec, dict):
                name = str(spec.get("name") or "").strip()
                handler = spec.get("handler")
                description = str(spec.get("description") or "")
                parameters = spec.get("parameters") or {"type": "object", "properties": {}}
                read_only = bool(spec.get("read_only", False))
            else:
                name = str(getattr(spec, "name", None) or getattr(spec, "key", "")).strip()
                handler = getattr(spec, "handler", None)
                description = str(getattr(spec, "description", ""))
                parameters = getattr(spec, "parameters", None) or {
                    "type": "object",
                    "properties": {},
                }
                read_only = bool(getattr(spec, "read_only", False))
            if not name or not callable(handler):
                return
            qualified = f"plugin__{plugin_name}__{name}"
            entry = {
                "plugin": plugin_name,
                "name": name,
                "qualified_name": qualified,
                "description": description,
                "parameters": parameters,
                "read_only": read_only,
                "handler": handler,
            }
            self._tools[qualified] = entry
            self._tools[name] = entry
            registered_names.append(name)

        register_fn(_add_tool)
        self._plugins[plugin_name] = {
            "name": plugin_name,
            "loaded": True,
            "source": source,
            "tools": registered_names,
        }

    def capabilities(self) -> dict[str, Any]:
        self._ensure_loaded()
        return {
            "mode": "plugins",
            "owner_id": self.owner_id,
            "pid": os.getpid(),
            "allow_plugins": sorted(self.allow_plugins),
            "loaded_plugins": sorted(
                name for name, meta in self._plugins.items() if meta.get("loaded")
            ),
            "tools_count": len({v["qualified_name"] for v in self._tools.values()}),
            "methods": ["health", "capabilities", "plugins.list", "plugins.call"],
        }

    def dispatch(self, method: str, params: dict[str, Any]) -> Any:
        self._ensure_loaded()
        if method in ("health", "capabilities"):
            return self.capabilities()
        if method == "plugins.list":
            seen: set[str] = set()
            tools_out = []
            for entry in self._tools.values():
                q = entry["qualified_name"]
                if q in seen:
                    continue
                seen.add(q)
                tools_out.append(
                    {
                        "plugin": entry["plugin"],
                        "name": entry["name"],
                        "qualified_name": q,
                        "description": entry["description"],
                        "parameters": entry["parameters"],
                        "read_only": entry["read_only"],
                    }
                )
            return {
                "owner_id": self.owner_id,
                "allow_plugins": sorted(self.allow_plugins),
                "plugins": self._plugins,
                "tools": sorted(tools_out, key=lambda t: t["qualified_name"]),
            }
        if method == "plugins.call":
            plugin = str(params.get("plugin") or "").strip()
            tool = str(params.get("tool") or "").strip()
            arguments = params.get("arguments")
            if arguments is None:
                arguments = {}
            if not isinstance(arguments, dict):
                raise WorkerError("invalid_params", "arguments must be a JSON object")
            if not plugin and tool.startswith("plugin__"):
                parts = tool.split("__", 2)
                if len(parts) == 3:
                    plugin, tool = parts[1], parts[2]
            if not plugin:
                raise WorkerError("invalid_params", "plugins.call requires plugin name")
            if plugin not in self.allow_plugins:
                raise WorkerError(
                    "plugin_not_allowed",
                    f"plugin {plugin!r} is not in owner allow-list",
                )
            if not tool:
                raise WorkerError("invalid_params", "plugins.call requires tool name")
            qualified = f"plugin__{plugin}__{tool}"
            entry = self._tools.get(qualified)
            if entry is None:
                raise WorkerError(
                    "tool_not_found",
                    f"tool {tool!r} is not registered by plugin {plugin!r}",
                )
            try:
                result = entry["handler"](arguments, {"owner_id": self.owner_id, "plugin": plugin})
            except TypeError:
                result = entry["handler"](arguments)
            if isinstance(result, dict) and "output" in result:
                return {
                    "plugin": plugin,
                    "tool": tool,
                    "output": str(result["output"]),
                    "is_error": bool(result.get("is_error", False)),
                }
            if isinstance(result, str):
                return {"plugin": plugin, "tool": tool, "output": result, "is_error": False}
            return {
                "plugin": plugin,
                "tool": tool,
                "output": json.dumps(result, ensure_ascii=False),
                "is_error": False,
            }
        raise WorkerError("unknown_method", f"unsupported plugins method: {method}")


def _write_response(payload: dict[str, Any]) -> None:
    line = json.dumps(payload, ensure_ascii=False, separators=(",", ":"))
    sys.stdout.write(line + "\n")
    sys.stdout.flush()


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Out-of-process JSON-RPC worker for tofu-pyhost")
    parser.add_argument("--mode", choices=("documents", "plugins"), required=True)
    parser.add_argument("--owner-id", type=int, required=True)
    parser.add_argument("--workspace", default="")
    parser.add_argument("--allow-plugin", action="append", default=[])
    parser.add_argument("--plugin-dir", action="append", default=[])
    parser.add_argument("--plugin-module", action="append", default=[])
    args = parser.parse_args(argv)

    if args.owner_id <= 0:
        sys.stderr.write("tofu-pyhost worker: --owner-id must be positive\n")
        return 2

    workspace = Path(args.workspace).resolve() if args.workspace else None
    host: DocumentsHost | PluginsHost
    if args.mode == "documents":
        host = DocumentsHost(args.owner_id, workspace)
    else:
        host = PluginsHost(
            args.owner_id,
            args.allow_plugin,
            args.plugin_dir,
            args.plugin_module,
        )

    for raw_line in sys.stdin:
        stripped = raw_line.strip()
        if not stripped:
            continue
        req_id: Any = None
        try:
            msg = json.loads(stripped)
            if not isinstance(msg, dict):
                raise WorkerError("invalid_request", "request must be a JSON object")
            req_id = msg.get("id")
            proto = msg.get("protocol")
            if proto is not None and proto != PROTOCOL_VERSION:
                raise WorkerError(
                    "protocol_mismatch",
                    f"expected protocol {PROTOCOL_VERSION!r}, got {proto!r}",
                )
            req_owner = msg.get("owner_id")
            if req_owner is not None and int(req_owner) != args.owner_id:
                raise WorkerError(
                    "owner_scope_mismatch",
                    f"worker is isolated to owner {args.owner_id}, refusing owner {req_owner}",
                )
            method = str(msg.get("method") or "").strip()
            params = msg.get("params")
            if params is None:
                params = {}
            if not isinstance(params, dict):
                raise WorkerError("invalid_params", "params must be a JSON object")
            if method == "shutdown":
                _write_response(
                    {
                        "protocol": PROTOCOL_VERSION,
                        "id": req_id,
                        "ok": True,
                        "result": {"shutting_down": True, "pid": os.getpid()},
                    }
                )
                return 0
            result = host.dispatch(method, params)
            _write_response(
                {
                    "protocol": PROTOCOL_VERSION,
                    "id": req_id,
                    "ok": True,
                    "result": result,
                }
            )
        except WorkerError as err:
            _write_response(
                {
                    "protocol": PROTOCOL_VERSION,
                    "id": req_id,
                    "ok": False,
                    "error": {"code": err.code, "message": err.message},
                }
            )
        except Exception as exc:
            sys.stderr.write(traceback.format_exc())
            sys.stderr.flush()
            _write_response(
                {
                    "protocol": PROTOCOL_VERSION,
                    "id": req_id,
                    "ok": False,
                    "error": {
                        "code": "worker_exception",
                        "message": f"{type(exc).__name__}: {exc}",
                    },
                }
            )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
