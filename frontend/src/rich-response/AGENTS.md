# Rich response and artifact presenters

`renderer.ts` owns typed rich-response rendering. `artifact-delivery.ts` and
`artifact-review.ts` are typed presenters mounted by the retained artifact
panel; keep preview markup outside the application document and release each
mount on close or version/library switch.

Artifact review consumes `api/artifact-review.generated.ts`, generated from
`contracts/artifact_review_v1.schema.json`. Its durable decisions belong to
`packages/tofu-front-rs/host/src/routes/artifacts.rs` and
`packages/tofu-front-rs/host/src/routes/turn_review.rs`, not presentation state
or task completion. `turn-review-outputs.ts` owns only mount-local declared-slot
and exact-version drafts; `mountTurnReview` reuses the same presenter from
`features/turn-review/`. Ordinary Turn behavior and execution context are
specified in `docs/contracts/ARTIFACT_REVIEW.md`. Turn invalidation borrows the
existing conversation observer. The shared presenter coalesces background reads,
fences them against explicit saves and defers application while input,
requirement or version drafts are active. No polling or implicit evidence
rebinding; verify `turn-review-live.test.ts`. Supporting facts load lazily
through the conversation API; preserve selected versions across refresh/conflict
and abort picker work with the review mount.

Run this directory's Vitest tests (`npm run test:unit`) and
`npm run check:frontend` for review changes.

Dynamic surfaces extend `contracts/rich_response_v1.schema.json`; regenerate via
`npm run generate:rich-response`. `layout.ts` composes stable block nodes;
`resource-client.ts` owns scoped, visible resource reads; `guidance-form.ts`
uses the existing Turn guidance adapter; `evidence-signature.ts` (eager) and
`evidence-presenter.ts` (lazy-loaded on evidence-bearing turns) own streaming
`[S#]` numbered citation chips, the Turn-level source-card strip and
right-docked Sources drawer backed by `TurnProjection.evidenceLedger`, and
inline `![[M1,M2]]` / automatic Turn media strips. Run
`surfaces.test.ts` and `evidence-presenter.test.ts` (`npm run test:unit`) and
`npm run check:frontend`.
