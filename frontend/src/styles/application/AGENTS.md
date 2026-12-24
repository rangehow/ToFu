# Application Stylesheet Sections (`frontend/src/styles/application/`)

`manifest.json` defines the explicit cascade order for `static/styles.css` (`sections`) and demand-loaded feature stylesheets (`deferredSections`, statically imported by their owning TypeScript feature entry). Never hand-edit `static/styles.css`; run `npm run generate:styles && npm run check:styles`.

## Domain-to-File Map

| Prefix | Domain | Key Files & Ownership |
| --- | --- | --- |
| `00` | Design tokens & theme palettes | `00-design-tokens.css` (index 0 in `manifest.json`; single token authority for `dark`, `light`, `tofu`) |
| `01` | Core shell, sidebar, topbar, message chrome, brand badge | `01-shell-navigation.css`, `01-workspace-dock.css`, `01-message-surfaces.css`, `01-conversation-review.css`, `01-brand-icon.css` (model/provider badge box + fill; critical because the badge also renders where the Settings sheet is not loaded) |
| `02` | Composer, model picker, update modal, image gen, inspector | `02-composer-*.css`, `02-model-picker-layout.css`, `02-update-*.css`, `02-image-*.css`, `02-inspector-*.css` (deferred) |
| `03`–`04` | Rich response surfaces + Paper Reader (deferred) | `03-rich-*.css`, `03-data-chart.css` (critical); `03-paper-*.css`, `03-pdf-reader.css`, `04-paper-reader-themes.css` (deferred via `features/paper.ts` / `pdf-reader.ts`) |
| `05`–`07` | Preset/model dropdown, modals, file changes, cost tags, onboarding | `05-paper-report-media.css`, `06-file-changes-settings-shell.css`, `07-cost-tags.css` (critical); `05-cost-popover.css`, `05-paper-report-studio.css`, `07-settings-providers-onboarding.css` (deferred via `features/settings.ts` & `surfaces/onboarding/index.ts`) |
| `08` | Swarm execution cards, agent rounds, dialogs, timers | `08-swarm-*.css`, `08-app-dialogs.css`, `08-timer-panels.css` |
| `09` | Tool terminals, approvals, diffs, guidance questions | `09-tool-*.css`, `09-command-*.css`, `09-guidance-question.css` |
| `10` | Project workspace + Light theme overrides | `10-project-*.css`, `10-light-*.css` |
| `11`–`13` | Tofu warm theme overrides (minimal; prefer tokens in `00`) | `11-tofu-theme-foundation.css`, `12-tofu-theme-project-controls.css`, `13-tofu-theme-composer-tools.css` |
| `14`–`17` | Memory, branches, mobile sheets, My Day, compaction | `14-memory-shell.css` + `14-memory-panel.css` (deferred), `15-queue-mobile-my-day.css`, `16-my-day-context-indicators.css`, `16-my-day-goals.css` (deferred), `17-compaction-background-activity.css` |
| `18`–`22` | Artifacts, Project Brain, Plan Mode, Local Knowledge, mobile brand | `18-artifacts-knowledge-library.css` (critical), `18-artifacts-panel.css` (deferred via `features/artifacts.ts`), `19-project-brain.css` (deferred), `21-local-knowledge-plan-mode.css` (critical Plan card), `21-local-knowledge.css` (deferred via `features/settings/knowledge-tab.ts`), `22-shell-mobile-brand.css` |
| `23`–`25` | Turn reading system, Context Rail, Paper Preview (deferred), Conversation Bar | `23-reading-*.css`, `23-turn-reading-system.css`, `24-paper-preview-*.css` (deferred), `25-conversation-bar.css` |
| `27`–`30` | World Office (deferred), Boot splash, UI Kit | `27-world-office.css` (deferred), `28-boot-splash.css`, `30-ui-kit.css` (strict token-only `.ui-*` kit) |
| `31`–`42` | Modern feature modules & shell polish | `31-folder-settings.css`, `32-agent-sidebar-dock.css`, `33-project-coordination.css` (deferred), `34-working-facts.css` (deferred), `35-global-router.css`, `36-lead-*.css` (deferred), `38-devices*.css`, `39-shell-polish.css` (tail calm-editorial polish + connectivity banners), `40-welcome-studio-launchpad.css`, `41-commercial-gate.css` (deferred) |

## Authoring Rules

- New feature styles belong either in a colocated `frontend/src/surfaces/<name>/surface.css` or in `deferredSections` imported by their lazy TS entry — do not grow critical `static/styles.css` unnecessarily.
- Consume `00-design-tokens.css` variables exclusively (`npm run check:styles` rejects raw hex/rgba colors and raw px layout values).
- Never duplicate or shadow `.topbar`, `.input-box`, `.send-btn`, or `.modal` inside `11`/`12`/`13-tofu-theme-*.css` — fix the semantic token in `00-design-tokens.css` or adjust the single owner in `39-shell-polish.css`.
