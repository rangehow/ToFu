# Tofu UI Lab — Fast LLM-Debuggable Visual Workbench

A pure-frontend visual workbench and inspection harness for Tofu's production stylesheets, shell markup, and declarative surfaces. Unlike full-stack browser tests, UI Lab requires **no Python server boot** and captures every core surface across all 3 themes (`tofu`, `dark`, `light`) plus narrow mobile (`390×844`) in ~3–5 seconds.

## Quick start

```bash
# Capture all core surfaces + emit structured audit.json (pure Node + headless Chromium CDP)
npm run audit:ui -- --fail-on-warnings

# Target specific scenes/themes and compare against a saved baseline
npm run audit:ui -- \
  --scenes shell-welcome,shell-active,agent-harness,modals-parity,settings,onboarding \
  --themes tofu,dark,light \
  --out "$TMPDIR/ui-lab-after" \
  --compare "$TMPDIR/ui-lab-before/audit.json" \
  --fail-on-warnings
```

## Available scenes (`?scene=...&theme=tofu|dark|light&lang=zh|en`)

- `shell-welcome` — Main shell (Sidebar + Topbar + Welcome + Composer empty state)
- `shell-active` — Active conversation reading + populated Composer bar
- `agent-harness` — Active Agent Harness stream phase, tool approval card, guidance question card, and stacked connectivity banners
- `harness-execution` — Multi-round tool execution card, local tool search grid, inline code execution, unified code diff, human-guidance choices/textarea, and log-clean banner
- `command-palette` — Unified `⌘K` Command Palette (`dialog.cp-dialog`) across themes
- `shortcuts-help` — Keyboard Shortcuts Reference (`⌘/`, `dialog.sh-dialog`) using `ui/lit.ts`
- `modals-parity` — Memory modal + modal primary CTA parity across themes
- `settings` — Settings modal (`#settingsModal.open`) across all themes
- `onboarding` — First-run setup wizard (`#onboardingModal.open`) on desktop & mobile
- `paper-empty` — Paper Reader empty landing state
- `world-empty` — Office World empty state & HUD bar

## What `scripts/ui_lab_audit.mjs` checks automatically

1. **Theme coherence**: flags bright/light modals (`lum > 0.35`) when `data-theme="dark"`.
2. **WCAG contrast**: alpha-composites real browser paints up the ancestor chain and flags controls below `4.5:1`.
3. **Duplicate controls**: flags repeated visible button labels inside the same chrome region (`topbar`, `sidebar`, `composer`).
4. **Layout overflow**: checks `scrollWidth <= innerWidth + 1` on both desktop and `390px` mobile.
5. **Architecture debt telemetry**: reports `static/styles.css` & `static/settings.css` budget usage, `[data-theme=...]` override count outside `00-design-tokens.css`, `!important` count, and `data-surface` provenance coverage.
