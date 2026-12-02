# Tofu UI Lab — Fast LLM-Debuggable Visual Workbench

A pure-frontend visual workbench and inspection harness for Tofu's production stylesheets, shell markup, and declarative surfaces. Unlike full-stack browser tests, UI Lab requires **no Python server boot** and captures every core surface across all 3 themes (`tofu`, `dark`, `light`) plus narrow mobile (`390×844`) in ~3–5 seconds.

## Quick start

```bash
# Capture all core surfaces + emit structured audit.json
.venv/bin/python3 designs/ui-lab/audit.py

# Target specific scenes/themes and compare against a saved baseline
.venv/bin/python3 designs/ui-lab/audit.py \
  --scenes shell-welcome,settings,onboarding,world-empty \
  --themes tofu,dark,light \
  --out "$TMPDIR/ui-lab-after" \
  --compare "$TMPDIR/ui-lab-before/audit.json"
```

## Available scenes (`?scene=...&theme=tofu|dark|light&lang=zh|en`)

- `shell-welcome` — Main shell (Sidebar + Topbar + Welcome + Composer empty state)
- `shell-active` — Active conversation reading + populated Composer bar
- `settings` — Settings modal (`#settingsModal.open`) across all themes
- `onboarding` — First-run setup wizard (`#onboardingModal.open`) on desktop & mobile
- `paper-empty` — Paper Reader empty landing state
- `world-empty` — Office World empty state & HUD bar

## What `scripts/ui_inspect.py` checks automatically

1. **Theme coherence**: flags bright/light modals (`lum > 0.35`) when `data-theme="dark"`.
2. **WCAG contrast**: alpha-composites real browser paints up the ancestor chain and flags controls below `4.5:1`.
3. **Duplicate controls**: flags repeated visible button labels inside the same chrome region (`topbar`, `sidebar`, `composer`).
4. **Layout overflow**: checks `scrollWidth <= innerWidth + 1` on both desktop and `390px` mobile.
5. **Architecture debt telemetry**: reports `static/styles.css` & `static/settings.css` budget usage, `[data-theme=...]` override count outside `00-design-tokens.css`, `!important` count, and `data-surface` provenance coverage.
