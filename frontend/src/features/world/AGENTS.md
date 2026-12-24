# World / Lead Office Feature (`frontend/src/features/world/`)

Parent guide: [`../AGENTS.md`](../AGENTS.md).

## Scope

Interactive Lead Office ("World") surface built atop the shared canvas engine
in `../office-game/engine/`, projecting live Global Router, Project Leads,
Watchdog, delegated Workers (including `failed` workers), Attention items, and
exact-invalidation daily payroll/cost facts.

## 1-hop entry points

- `app.ts` — top-level World mount, lifecycle, and panel/drawer coordination.
- `live.ts` — real-time `router/office` 6-family diff projection, PushHub subscription, and coalesced hint refresh.
- `model.ts`, `actors.ts`, `scene.ts`, `art.ts` — desk/room state model and 8 Hz emphasis canvas rendering.
- `panel.ts`, `drawers.ts`, `brief.ts`, `attention.ts`, `payroll.ts` — project detail panel, Attention Center desk integration, and daily payroll view.

## Invariants

- Zero fixed-interval polling: refreshes are driven exclusively by PushHub invalidation frames.
- Keep static alarm/decision canvas emphasis on `BEAT_MS` (8 Hz), never 60–144 Hz full repaints.

## Verification

```sh
npx vitest run frontend/src/features/world/
make test-frontend
```
