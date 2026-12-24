# Conversation Presentation Layer (`frontend/src/conversation/presentation/`)

Parent guide: [`../AGENTS.md`](../AGENTS.md). Child guide: [`view-model/AGENTS.md`](view-model/AGENTS.md).

## Scope

Pure, stateless TypeScript view-model builders, turn block classifiers,
live-phase formatters, tool-payload normalizers, and disclosure policies shared
by classic conversation rendering and declarative Lit surfaces.

## 1-hop entry points

- `conversation-view-model.ts` & `view-model/` — canonical Turn-to-block projection.
- `lead-signal-classification.ts` — classifies internal Lead/Watchdog wakes, silent turns, and `[END_TURN]` control tokens for 1-row disclosure cards.
- `live-phase.ts` & `conversation-activity.ts` — compact live tool/model/retry activity summaries for sidebar and Lead cards.
- `tool-payload-values.ts`, `execution-gateway.ts`, `program-activity.ts` — shared tool round & PTC/gateway presentation helpers.
- `grouped-turn-layout.ts`, `context-note-presentation.ts`, `failure-receipt.ts`, `code-highlight.ts`, `diff-highlight.ts`.
- Generated: `tool-result-surfaces.generated.ts`, `agent-machine-tokens.generated.ts` (never hand-edit).

## Verification

```sh
npx vitest run frontend/src/conversation/presentation/
make test-frontend
```
