# Paper reader ownership

## Map

`pdf-reader.ts` owns PDF resources, viewport geometry and `03-pdf-reader.css`.
`reader-controls.ts` owns navigation/search/outline and the three shared
`24-paper-preview-{shell,controls,responsive}.css` sheets.
`preview-panel.ts` owns chat split/focus/drawers and the seven preview detail
sheets. Paper, chat preview and Research import these same component owners.
`project-overview-client.ts`, `project-paper-presenter.ts`, `project-bridge.ts`,
`project-paper-showcase.ts` (with `03-paper-project-showcase.css`), and
`fast-read-guide.ts` own automatic paper-project detection rendering,
multi-paper classification (real papers vs revisions vs auxiliary `.tex`),
`#/world` / Project Coordinator showcase cards, bidirectional Project ↔ Paper
Mode deep-link handoffs, the Paper Mode Fast-Read Guide rail, and inline LaTeX
source inspection. `guide-prose.ts` and `03-paper-guide-prose.css` own shared
excerpt translation, original-text display, and lazy KaTeX typesetting.
The style manifest names the direct importer of every deferred sheet.

Keep optional CSS on this actual module graph; an outer Paper-only entry would
omit Research. Feature activation awaits the existing cached module transaction
so CSS failure cannot construct an unstyled component on a later attempt.
Frozen legacy sheets are exact copies; migrate through tokens when editing.

The report presenter imports `report-article/index.ts`: typed final-article
decoration and host-owned interactions; its child guide names each owner.
Report-runtime releases those scopes on Paper exit.

`push-transport.ts` also owns Podcast/Video task observation: replay cursor,
one read per lifetime, push wakeups, retry sequence and poll/activity timers.
Media runtimes inject only event/snapshot/terminal projection; the retained
presenters own no scheduling fields. Library and session teardown import the
media disposers directly. Start with `task-observation.test.ts` and the compiled
media runtime/UX specs; keep the UX fault-injection probes on this shared owner.

`report-events.ts` owns typed stream initialization and event projection through
explicit view/publication ports. `report-runtime.ts` owns start, polling, push
attachment and cleanup through the shared `push-transport.ts` sequence/lifecycle
owner. The retained presenter only supplies the view adapter; remove that bridge
when its view/publication owners migrate. Audit cards and reading-time estimates stay in the presenter. Primary
completion can precede worker exit: follow the shared `workerActive`
observation and reconcile body snapshots through `report-events.ts` so late
addenda survive polling. Teardown still releases the exact view's subscription.
Report/title adoption projects confirmed server state locally without writing
unrelated library fields. Completion metadata belongs to
`report-article/metadata.ts`. Event projection keeps active-view identity;
article painting reconciles both event and snapshot updates. Deepen imports the
same owner after its existing source/lifecycle fence.

## Verification

Run `npm run check:styles`, `npm run typecheck:modules`, co-located Vitest
suites (`task-observation.test.ts`, `npm run test:unit`), `npm run check:frontend`,
and `make test-visual` for production Vite CSS/bundle delivery.
