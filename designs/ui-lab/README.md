# Tofu UI Lab — Fast LLM-Debuggable Visual Workbench

UI Lab exercises production stylesheets, shell markup and declarative surfaces in Chromium. It captures all three themes (`tofu`, `dark`, `light`) and selected mobile views (`390×844`). The Node runner serves fixtures on loopback without a live backend.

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
- `modals-parity` — Native Memory dialog, search and footer action on desktop and mobile
- `paper-progress` — A blocked research task with an expanded quote and an untested hypothesis, using synthetic data
- `settings` — Settings modal (`#settingsModal.open`) across all themes
- `onboarding` — First-run setup wizard (`#onboardingModal.open`) on desktop & mobile
- `paper-empty` — Paper Reader empty landing state
- `world-empty` — Office World empty state & HUD bar

## What `scripts/ui_lab_audit.mjs` checks automatically

The old Memory scene looked for markup removed from the initial shell.
An absent modal silently produced a screenshot of the welcome page. Every
default scene now requires its named probes, and a mismatched scene or theme
fails capture. The Memory and paper progress fixtures use an in-memory Vite
build of the real dialog host, translations and tool card registry. Keeping a
second HTML version of these components would let the fixtures drift again.
The expanded paper card is centered in the conversation for capture. Hit
testing at the quote and falsifier detects occlusion by the mobile composer.
The search check measures the localized placeholder against the input's
available text width. On mobile the toolbar gives search a separate row and
lets tabs and footer controls wrap.

1. **Theme coherence**: flags bright/light modals (`lum > 0.35`) when `data-theme="dark"`.
2. **WCAG contrast**: alpha-composites real browser paints up the ancestor chain and flags controls below `4.5:1`.
3. **Duplicate controls**: flags repeated visible button labels inside the same chrome region (`topbar`, `sidebar`, `composer`).
4. **Layout overflow**: checks `scrollWidth <= innerWidth + 1` on both desktop and `390px` mobile.
5. **Architecture debt telemetry**: reports `static/styles.css` & lazy settings CSS budget usage, `[data-theme=...]` override count outside `00-design-tokens.css`, `!important` count, and `data-surface` provenance coverage.
