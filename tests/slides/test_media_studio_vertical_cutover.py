"""Vertical cutover verification for pure-Rust `packages/tofu-media-studio` + `lib/slides/` + `lib/motion_video/`.

Proves:
  1. Single-path Rust execution across all 39 cut-over modules (17 in `lib/slides/`
     and 22 in `lib/motion_video/`).
  2. Persistent `tofu-media-studio-cli jsonl` daemon reuse across sequential RPC calls.
  3. GC finalization lock safety: `_rust_bridge._lock` is NEVER held across
     `_JSON_DUMPS` or `_JSON_LOADS`, and zero `__del__` bridge methods exist.
  4. Zero dual pure-Python fallback markers in `lib/slides/**` and `lib/motion_video/**`,
     and zero new env knobs / `dict(os.environ)` in `lib/slides/_rust_bridge.py`.
  5. Direct CLI subcommand execution (`tofu-media-studio-cli <op> --json ...`).
  6. Fail-closed `RuntimeError` when `tofu-media-studio-cli` is missing or non-executable.
  7. End-to-end Rust-backed domain behavior across BOTH `lib/slides/` and `lib/motion_video/`.
  8. Standalone pure-Rust crate invariants (`[workspace]`, `#![forbid(unsafe_code)]`,
     MSRV 1.85, offline `Cargo.lock`, Design Principle 3 zero CPU-count caps,
     zero `pyo3`/`libpython`, and `ldd` zero `libpython` linkage).
"""

from __future__ import annotations

import json
from pathlib import Path
import re
import shutil
import subprocess

import pytest

from lib.slides import _rust_bridge

pytestmark = pytest.mark.unit

_REPO_ROOT = Path(__file__).resolve().parents[2]
_SLIDES_DIR = _REPO_ROOT / "lib" / "slides"
_MOTION_DIR = _REPO_ROOT / "lib" / "motion_video"
_CRATE_DIR = _REPO_ROOT / "packages" / "tofu-media-studio"

_SLIDES_CUTOVER_MODULES = (
    "lib/slides/contracts.py",
    "lib/slides/material.py",
    "lib/slides/coverage.py",
    "lib/slides/_creative_plan.py",
    "lib/slides/components.py",
    "lib/slides/richtext.py",
    "lib/slides/pptd.py",
    "lib/slides/motion.py",
    "lib/slides/patch.py",
    "lib/slides/review_context.py",
    "lib/slides/theme_ops.py",
    "lib/slides/render_html.py",
    "lib/slides/layout_qa.py",
    "lib/slides/pptx_qa.py",
    "lib/slides/export_pptx.py",
    "lib/slides/author.py",
    "lib/slides/recipe.py",
)

_MOTION_CUTOVER_MODULES = (
    "lib/motion_video/_srt.py",
    "lib/motion_video/_storyboard.py",
    "lib/motion_video/_timeline.py",
    "lib/motion_video/_shot_recipes.py",
    "lib/motion_video/_creative_plan.py",
    "lib/motion_video/_template.py",
    "lib/motion_video/_gates.py",
    "lib/motion_video/_quality.py",
    "lib/motion_video/_subtitle.py",
    "lib/motion_video/_fonts.py",
    "lib/motion_video/_assets.py",
    "lib/motion_video/_fill.py",
    "lib/motion_video/_continuity.py",
    "lib/motion_video/_audio_cues.py",
    "lib/motion_video/_concat.py",
    "lib/motion_video/_render.py",
    "lib/motion_video/_audio.py",
    "lib/motion_video/_runtime_assets.py",
    "lib/motion_video/_craft.py",
    "lib/motion_video/_recipe.py",
    "lib/motion_video/_scene_author.py",
    "lib/motion_video/engine.py",
)

_FORBIDDEN_FALLBACK_PATTERNS = (
    re.compile(r"\b_USE_RUST\b"),
    re.compile(r"\bRUST_ENABLED\b"),
    re.compile(r"\bUSE_RUST_BRIDGE\b"),
    re.compile(r"\bfallback_python\b"),
    re.compile(r"\b_PYTHON_FALLBACK\b"),
    re.compile(r"\b_FALLBACK_TO_PYTHON\b"),
    re.compile(r"\bTOFU_MEDIA_STUDIO_USE_RUST\b"),
    re.compile(r"\bTOFU_MEDIA_STUDIO_CLI\b"),
    re.compile(r"\bTOFU_SLIDES_USE_RUST\b"),
    re.compile(r"\bTOFU_MOTION_USE_RUST\b"),
)


def test_cutover_modules_use_rust_bridge_with_zero_dual_fallback():
    for rel in _SLIDES_CUTOVER_MODULES + _MOTION_CUTOVER_MODULES:
        src = (_REPO_ROOT / rel).read_text(encoding="utf-8")
        assert "_rust_bridge" in src, f"{rel} does not route through _rust_bridge"

    for root in (_SLIDES_DIR, _MOTION_DIR):
        for py_path in sorted(root.rglob("*.py")):
            src = py_path.read_text(encoding="utf-8")
            for pat in _FORBIDDEN_FALLBACK_PATTERNS:
                assert pat.search(src) is None, (
                    f"Forbidden dual-fallback marker {pat.pattern!r} found in {py_path}"
                )


def test_rust_bridge_introduces_zero_new_env_knobs_and_zero_del():
    src = (_SLIDES_DIR / "_rust_bridge.py").read_text(encoding="utf-8")
    assert "os.environ" not in src
    assert "os.getenv" not in src
    assert "TOFU_MEDIA_STUDIO_" not in src
    assert "def __del__" not in src


def test_persistent_jsonl_daemon_reused_across_calls():
    info1 = _rust_bridge.call("version", {})
    assert info1["crate"] == "tofu-media-studio"
    assert info1["pure_rust"] is True
    gen1 = _rust_bridge.daemon_generation()
    assert gen1 >= 1

    health = _rust_bridge.call("health", {})
    assert health["ok"] is True
    assert health["pure_rust"] is True
    info2 = _rust_bridge.call("version", {})
    assert info2 == info1
    assert _rust_bridge.daemon_generation() == gen1


def test_gc_finalization_lock_safety_never_holds_lock_across_json_codecs(monkeypatch):
    """`_lock` must only protect pipe I/O & daemon lifecycle, NEVER JSON encode/decode."""
    real_dumps = _rust_bridge._JSON_DUMPS
    real_loads = _rust_bridge._JSON_LOADS
    observed = {"dumps_called": 0, "loads_called": 0}

    def checked_dumps(*args, **kwargs):
        assert _rust_bridge._lock.locked() is False, (
            "_rust_bridge._lock was held while encoding JSON request"
        )
        observed["dumps_called"] += 1
        return real_dumps(*args, **kwargs)

    def checked_loads(*args, **kwargs):
        assert _rust_bridge._lock.locked() is False, (
            "_rust_bridge._lock was held while decoding JSON response"
        )
        observed["loads_called"] += 1
        return real_loads(*args, **kwargs)

    monkeypatch.setattr(_rust_bridge, "_JSON_DUMPS", checked_dumps)
    monkeypatch.setattr(_rust_bridge, "_JSON_LOADS", checked_loads)

    res = _rust_bridge.call("health", {})
    assert res["ok"] is True
    assert observed["dumps_called"] >= 1
    assert observed["loads_called"] >= 1


def test_fail_closed_when_cli_binary_missing():
    missing = "/nonexistent/path/to/tofu-media-studio-cli-missing"
    try:
        _rust_bridge.set_cli_bin(missing)
        with pytest.raises(RuntimeError, match="not executable"):
            _rust_bridge.resolve_cli_bin()
        with pytest.raises(RuntimeError, match="not executable"):
            _rust_bridge.call("version", {})
    finally:
        _rust_bridge.set_cli_bin(None)

    assert _rust_bridge.call("version", {})["pure_rust"] is True


def test_direct_cli_subcommands():
    cli_bin = _rust_bridge.resolve_cli_bin()

    ver_flag = subprocess.run(
        [cli_bin, "--version"], capture_output=True, text=True, check=True,
    )
    assert ver_flag.stdout.strip().startswith("tofu-media-studio-cli ")

    def run_op(op: str, payload: dict) -> object:
        proc = subprocess.run(
            [cli_bin, op, "--json", json.dumps(payload)],
            capture_output=True, text=True, check=True,
        )
        return json.loads(proc.stdout)

    assert run_op("version", {})["pure_rust"] is True
    assert run_op("health", {})["ok"] is True

    # Slides CLI ops
    size = run_op("slides_contracts_normalise_size", {"size": "1280x720"})
    assert size == [1280, 720]

    rt = run_op("slides_richtext_parse", {
        "text": "Hello <b>Rust</b>",
        "base_style": {"fontSize": 24, "color": "#111111"},
    })
    assert isinstance(rt, list) and len(rt) == 1
    assert rt[0]["runs"][1]["text"] == "Rust"
    assert rt[0]["runs"][1]["bold"] is True

    # Motion CLI ops
    srt_res = run_op("motion_srt_parse", {
        "text": "1\n00:00:00,000 --> 00:00:03,500\nOpening line\n",
    })
    assert srt_res["dropped"] == 0
    assert len(srt_res["entries"]) == 1
    assert srt_res["entries"][0]["text"] == "Opening line"

    catalog = run_op("motion_shot_recipe_catalog", {})
    assert isinstance(catalog, list) and len(catalog) >= 5

    cap = run_op("motion_template_on_screen_capacity", {
        "width": 1080, "height": 1440, "font_px": 76,
    })
    assert isinstance(cap, int) and cap > 0


def test_end_to_end_rust_backed_slides_and_motion_modules(tmp_path):
    # Slides domain modules
    from lib.slides import contracts, layout_qa, patch, pptd, render_html, richtext, theme_ops

    assert contracts.normalise_slide_size("1280x720") == (1280, 720)
    paras = richtext.parse_rich_text("<p>Line 1</p><p><b>Bold</b></p>", {"fontSize": 24})
    assert len(paras) == 2
    assert paras[1].runs[0].bold is True

    raw_page = {
        "pageType": "title",
        "background": {"type": "solid", "color": "#FFFFFF"},
        "elements": [
            {
                "elementId": "el_title",
                "elementType": "text",
                "bounds": [80, 140, 800, 120],
                "content": {"text": "Rust Deck"},
                "style": {"fontSize": 40, "bold": True, "color": "#111111"},
            }
        ],
    }
    page_obj = pptd.Page(
        path="pages/1.page",
        page_type="title",
        background={"type": "solid", "color": "#FFFFFF"},
        elements=raw_page["elements"],
        raw=raw_page,
    )
    deck_obj = pptd.Deck(
        title="Rust Deck",
        size=(1280, 720),
        theme={"palette": {"bg": "#FFFFFF", "ink": "#111111", "accent": "#2563EB"}},
        pages=[page_obj],
        root=str(tmp_path),
    )
    changes, errors = patch._apply_ops(deck_obj, raw_page, [
        {"op": "set_text", "target": "el_title", "text": "Updated Rust Deck"},
    ])
    assert errors == [] and len(changes) == 1
    assert raw_page["elements"][0]["content"]["text"] == "Updated Rust Deck"
    page_obj.elements = raw_page["elements"]

    assert pptd.validate_deck(deck_obj) == []
    html_pages = render_html.render_deck_html(deck_obj)
    assert len(html_pages) == 1 and "Updated Rust Deck" in html_pages[0][1]
    repairs = layout_qa.relayout_repairs(raw_page, [], page_height=720)
    assert isinstance(repairs, dict)
    assert isinstance(theme_ops.PALETTE_SLOTS, (tuple, list, frozenset, set))

    # Motion-video domain modules
    from lib.motion_video import (
        _audio_cues,
        _creative_plan,
        _fonts,
        _gates,
        _quality,
        _shot_recipes,
        _srt,
        _storyboard,
        _subtitle,
        _template,
        _timeline,
    )

    entries = _srt.parse_srt(
        "1\n00:00:00,000 --> 00:00:04,000\nFirst spoken line.\n\n"
        "2\n00:00:04,000 --> 00:00:08,500\nSecond spoken line.\n"
    )
    assert len(entries) == 2
    assert _srt.total_span(entries) == (0.0, 8.5)

    scenes = _storyboard.build_storyboard(entries)
    assert len(scenes) >= 1
    assert _gates.check_storyboard(scenes, (0.0, 8.5)) == []

    _creative_plan.normalise_film_plan(scenes)
    assert _shot_recipes.shot_contract_errors(scenes) == []
    assert len(_shot_recipes.SHOT_RECIPES) >= 5

    _timeline.normalise_timeline_contract(scenes)
    assert _timeline.timeline_contract_errors(scenes) == []

    scene_html = _template.render_scene_html(scenes[0], width=1080, height=1440, duration=4.0)
    assert _template.is_template_composition(scene_html) is True
    assert _gates.check_composition_html(scene_html) == []
    assert _fonts.has_cjk_text("<div>你好世界</div>") is True
    assert _quality.is_regression("authored_rich", "template") is True

    style = _subtitle.SubtitleStyle(1080, 1440, font_name="Sans")
    ass_text, warnings = _subtitle.build_ass([(0.0, 3.0, "Hello Rust subtitles")], 1080, 1440, style=style)
    assert "PlayResX: 1080" in ass_text and isinstance(warnings, list)

    tpl = _audio_cues.audio_plan_template()
    assert tpl["version"] == _audio_cues.AUDIO_CONTRACT_VERSION


def test_standalone_rust_crate_invariants_and_zero_libpython():
    cargo_toml = (_CRATE_DIR / "Cargo.toml").read_text(encoding="utf-8")
    assert "[workspace]" in cargo_toml
    assert 'name = "tofu-media-studio"' in cargo_toml
    assert 'name = "tofu-media-studio-cli"' in cargo_toml
    assert 'rust-version = "1.85"' in cargo_toml
    assert 'unsafe_code = "forbid"' in cargo_toml
    for forbidden in ("pyo3", "cpython", "libpython", "num_cpus", "available_parallelism"):
        assert forbidden not in cargo_toml
    assert (_CRATE_DIR / "Cargo.lock").is_file()

    lib_rs = (_CRATE_DIR / "src" / "lib.rs").read_text(encoding="utf-8")
    assert "#![forbid(unsafe_code)]" in lib_rs

    for rs_path in sorted((_CRATE_DIR / "src").rglob("*.rs")):
        src = rs_path.read_text(encoding="utf-8")
        assert "unsafe {" not in src
        assert "available_parallelism" not in src
        assert "num_cpus" not in src

    cli_bin = _rust_bridge.resolve_cli_bin()
    if shutil.which("ldd"):
        ldd = subprocess.run(["ldd", cli_bin], capture_output=True, text=True, check=False)
        assert "python" not in ldd.stdout.lower(), f"Unexpected libpython linkage: {ldd.stdout}"
