#!/usr/bin/env python3
"""Fast visual workbench & LLM-readable UI inspector for Tofu.

Serves the repository root over an ephemeral loopback port (no Quart/storage
boot), mounts real production HTML/CSS/locales in designs/ui-lab/index.html
inside headless Chromium with CJK fontconfig, captures high-DPI screenshots,
and writes a structured JSON audit report (theme coherence, WCAG contrast,
duplicate chrome actions, mobile overflow, and CSS/HTML architecture debt).

Usage:
  .venv/bin/python3 designs/ui-lab/audit.py
  .venv/bin/python3 designs/ui-lab/audit.py --scenes shell-welcome,settings --themes tofu,dark
  .venv/bin/python3 designs/ui-lab/audit.py --out "$TMPDIR/ui-after" --compare "$TMPDIR/ui-before/audit.json"
"""
from __future__ import annotations

import argparse
import functools
import http.server
import json
import os
import re
import shutil
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from chromium_env import chromium_executable, ensure_chromium_env  # noqa: E402

DEFAULT_SCENES = (
    "shell-welcome",
    "shell-active",
    "settings",
    "settings-subpanels",
    "onboarding",
    "onboarding-api",
    "context-cards",
    "paper-empty",
    "world-empty",
)
DEFAULT_THEMES = ("tofu", "dark", "light")
MOBILE_SCENES = ("shell-welcome", "shell-active", "onboarding")


def _configure_cjk_fontconfig() -> str | None:
    """Ensure headless Chromium sees CJK fonts so Chinese UI never renders boxes."""
    if os.environ.get("FONTCONFIG_FILE") or not shutil.which("fc-list"):
        return os.environ.get("FONTCONFIG_FILE")
    prefixes = (sys.prefix, sys.base_prefix, os.environ.get("CONDA_PREFIX", ""))
    for prefix in dict.fromkeys(p for p in prefixes if p):
        conf = Path(prefix, "etc", "fonts", "fonts.conf")
        if not conf.is_file():
            continue
        env = {**os.environ, "FONTCONFIG_FILE": str(conf), "FONTCONFIG_PATH": str(conf.parent)}
        listed = subprocess.run(
            ["fc-list", ":lang=zh", "family"],
            env=env, capture_output=True, text=True, check=False,
        )
        if listed.returncode == 0 and listed.stdout.strip():
            os.environ["FONTCONFIG_FILE"] = env["FONTCONFIG_FILE"]
            os.environ["FONTCONFIG_PATH"] = env["FONTCONFIG_PATH"]
            return str(conf)
    return None


class _QuietHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, format: str, *args: object) -> None:  # noqa: A002
        return


class _ReuseServer(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


def _start_static_server(directory: Path) -> tuple[_ReuseServer, str]:
    handler = functools.partial(_QuietHandler, directory=str(directory))
    server = _ReuseServer(("127.0.0.1", 0), handler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, f"http://127.0.0.1:{port}"


def _measure_architecture_debt(repo_root: Path) -> dict:
    styles_css = repo_root / "static/styles.css"
    settings_css = repo_root / "static/settings.css"
    index_html = repo_root / "index.html"

    theme_overrides = 0
    important_count = 0
    raw_hex_non_token = 0
    for css_path in (repo_root / "frontend/src/styles").rglob("*.css"):
        if css_path.name.endswith(".generated.css"):
            continue
        text = css_path.read_text(encoding="utf-8", errors="ignore")
        important_count += len(re.findall(r"!important\b", text))
        if css_path.name != "00-design-tokens.css":
            theme_overrides += len(re.findall(r"\[data-theme=", text))
            raw_hex_non_token += len(re.findall(r"#[0-9a-fA-F]{3,8}\b", text))

    runtime_dir = repo_root / "frontend/src/runtime/sections"
    rt_files = list(runtime_dir.rglob("*.js")) if runtime_dir.is_dir() else []
    surfaces_dir = repo_root / "frontend/src/surfaces"
    surface_dirs = sorted(p.name for p in surfaces_dir.iterdir() if p.is_dir()) if surfaces_dir.is_dir() else []

    app_runtime = repo_root / "frontend/src/runtime/app-runtime.js"
    return {
        "stylesCssBytes": styles_css.stat().st_size if styles_css.is_file() else 0,
        "stylesCssBudget": 1_500_000,
        "settingsCssBytes": settings_css.stat().st_size if settings_css.is_file() else 0,
        "settingsCssBudget": 300_000,
        "appRuntimeJsBytes": app_runtime.stat().st_size if app_runtime.is_file() else 0,
        "indexHtmlLines": index_html.read_text(encoding="utf-8").count("\n") if index_html.is_file() else 0,
        "themeOverridesOutsideTokens": theme_overrides,
        "importantCount": important_count,
        "rawHexOutsideTokens": raw_hex_non_token,
        "retainedRuntimeJsFiles": len(rt_files),
        "retainedRuntimeBytes": sum(p.stat().st_size for p in rt_files),
        "declarativeSurfaces": surface_dirs,
    }


def run_audit(
    *,
    out_dir: Path,
    scenes: tuple[str, ...],
    themes: tuple[str, ...],
    lang: str,
    include_mobile: bool,
) -> dict:
    t0 = time.monotonic()
    out_dir.mkdir(parents=True, exist_ok=True)
    ensure_chromium_env()
    cjk_conf = _configure_cjk_fontconfig()
    server, origin = _start_static_server(ROOT)

    from playwright.sync_api import sync_playwright

    captures: list[dict] = []
    try:
        with sync_playwright() as pw:
            exe = chromium_executable()
            launch_kwargs = {"args": ["--no-sandbox", "--disable-gpu"]}
            if exe:
                launch_kwargs["executable_path"] = exe
            browser = pw.chromium.launch(**launch_kwargs)
            ctx = browser.new_context(viewport={"width": 1440, "height": 900}, device_scale_factor=2)
            page = ctx.new_page()
            page.emulate_media(reduced_motion="reduce")

            jobs: list[tuple[str, str, int, int, str]] = []
            for scene in scenes:
                for theme in themes:
                    jobs.append((scene, theme, 1440, 900, f"{scene}-{theme}.png"))
            if include_mobile:
                for scene in scenes:
                    if scene in MOBILE_SCENES:
                        jobs.append((scene, "tofu", 390, 844, f"{scene}-mobile-tofu.png"))

            for scene, theme, w, h, filename in jobs:
                page.set_viewport_size({"width": w, "height": h})
                url = f"{origin}/designs/ui-lab/index.html?scene={scene}&theme={theme}&lang={lang}"
                page.goto(url, wait_until="domcontentloaded")
                page.wait_for_function("document.body.dataset.labReady === '1'", timeout=10000)
                page.wait_for_timeout(120)
                shot_path = out_dir / filename
                page.screenshot(path=str(shot_path))
                report = page.evaluate("window.__tofuLabInspect()")
                report["screenshot"] = str(shot_path)
                captures.append(report)

            browser.close()
    finally:
        server.shutdown()
        server.server_close()

    elapsed_s = round(time.monotonic() - t0, 2)
    all_warnings = []
    for cap in captures:
        prefix = f"{cap['scene']}[{cap['theme']}@{cap['viewport']['width']}]"
        if cap.get("horizontalOverflow"):
            all_warnings.append(f"{prefix}: HORIZONTAL_OVERFLOW ({len(cap.get('overflowNodes', []))} nodes)")
        for dup in cap.get("duplicateButtons", []):
            all_warnings.append(f"{prefix}: DUPLICATE_BUTTON in {dup['zone']}: '{dup['label']}'")
        for w in cap.get("warnings", []):
            all_warnings.append(f"{prefix}: {w}")

    result = {
        "elapsedSeconds": elapsed_s,
        "cjkFontconfig": cjk_conf,
        "architecture": _measure_architecture_debt(ROOT),
        "warningCount": len(all_warnings),
        "warnings": all_warnings,
        "captures": captures,
    }
    (out_dir / "audit.json").write_text(json.dumps(result, ensure_ascii=False, indent=2), encoding="utf-8")
    return result


def _print_summary(report: dict, compare_path: Path | None) -> None:
    arch = report["architecture"]
    print(f"UI Lab audit completed in {report['elapsedSeconds']}s ({len(report['captures'])} captures)")
    print(f"  styles.css:   {arch['stylesCssBytes']:,} / {arch['stylesCssBudget']:,} B")
    print(f"  settings.css: {arch['settingsCssBytes']:,} / {arch['settingsCssBudget']:,} B")
    print(f"  app-runtime:  {arch['appRuntimeJsBytes']:,} B (eager)")
    print(f"  CSS debt:     {arch['themeOverridesOutsideTokens']} [data-theme] overrides, {arch['importantCount']} !important, {arch['rawHexOutsideTokens']} raw hex")
    print(f"  Surfaces:     {arch['declarativeSurfaces'] or '(none yet)'}")
    print(f"  Warnings:     {report['warningCount']}")
    for w in report["warnings"]:
        print(f"    - {w}")

    if compare_path and compare_path.is_file():
        prev = json.loads(compare_path.read_text(encoding="utf-8"))
        parch = prev.get("architecture", {})
        print("\nDelta vs baseline:")
        for key, label in (
            ("stylesCssBytes", "styles.css bytes"),
            ("settingsCssBytes", "settings.css bytes"),
            ("appRuntimeJsBytes", "app-runtime.js bytes"),
            ("themeOverridesOutsideTokens", "[data-theme] overrides"),
            ("importantCount", "!important count"),
            ("rawHexOutsideTokens", "raw hex (non-token)"),
        ):
            if key in parch:
                diff = arch[key] - parch[key]
                sign = "+" if diff > 0 else ""
                print(f"  {label:24s}: {parch[key]:,} -> {arch[key]:,} ({sign}{diff:,})")
        wdiff = report["warningCount"] - prev.get("warningCount", 0)
        sign = "+" if wdiff > 0 else ""
        print(f"  {'warnings':24s}: {prev.get('warningCount', 0)} -> {report['warningCount']} ({sign}{wdiff})")


def main() -> None:
    parser = argparse.ArgumentParser(description="Tofu UI Lab visual audit")
    parser.add_argument("--out", default="", help="Output directory (default: $TMPDIR/tofu-ui-lab)")
    parser.add_argument("--scenes", default=",".join(DEFAULT_SCENES), help="Comma-separated scenes")
    parser.add_argument("--themes", default=",".join(DEFAULT_THEMES), help="Comma-separated themes")
    parser.add_argument("--lang", default="zh", choices=("zh", "en"))
    parser.add_argument("--no-mobile", action="store_true")
    parser.add_argument("--compare", default="", help="Previous audit.json to diff against")
    parser.add_argument("--fail-on-warnings", action="store_true")
    args = parser.parse_args()

    out_dir = Path(args.out) if args.out else Path(tempfile.gettempdir()) / "tofu-ui-lab"
    scenes = tuple(s.strip() for s in args.scenes.split(",") if s.strip())
    themes = tuple(t.strip() for t in args.themes.split(",") if t.strip())

    report = run_audit(
        out_dir=out_dir,
        scenes=scenes,
        themes=themes,
        lang=args.lang,
        include_mobile=not args.no_mobile,
    )
    _print_summary(report, Path(args.compare) if args.compare else None)
    print(f"Artifacts: {out_dir}")
    if args.fail_on_warnings and report["warningCount"] > 0:
        sys.exit(1)


if __name__ == "__main__":
    main()
