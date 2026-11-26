# Frontend experience baseline and failed-open recovery (2026-11-26)

Read-only measurement snapshot from the isolated task checkout. Host and
browser: Linux 6.8, Chromium `159.0.8154.6` launched through Playwright
1.62.0, local loopback server on this machine. Timings are diagnostics; the
tests assert state/work, never wall-clock thresholds.

## Reproduce

```sh
export PYTHONPATH=$PWD
export TOFU_E2E_EXECUTABLE_PATH=$HOME/.cache/ms-playwright/chromium_headless_shell-1255/chrome-headless-shell-linux64/chrome-headless-shell
export TOFU_FIRST_PAINT_OUTPUT=$PWD/.tmp-measure/first-paint
export TOFU_SWITCH_PAINT_OUTPUT=$PWD/.tmp-measure/switch-paint
export TOFU_SWITCH_PAINT_ITERATIONS=3
export TOFU_TURN_PIPELINE_OUTPUT=$PWD/.tmp-measure/turn-pipeline
export TOFU_LOAD_RECOVERY_OUTPUT=$PWD/.tmp-measure/load-recovery
.venv/bin/python3 -m pytest -q -s \
  tests/visual/test_visual_first_paint.py \
  tests/visual/test_visual_conversation_switch_paint.py \
  tests/visual/test_visual_turn_pipeline_performance.py \
  tests/visual/test_visual_conversation_load_recovery.py
```

`npm run build:frontend` must have published the graph first.

## Cold start (`first-paint.json`)

| metric | value |
|---|---:|
| first contentful paint | 656 ms |
| DOM content loaded | 658 ms |
| app-ready event | 1,089 ms |
| first synthetic transcript visible (wall) | 1.889 s |
| resources / transfer | 57 / 1.33 MB |

The main entry is 627.8 KiB gzip against its 630 KiB ceiling
(`scripts/build_frontend.mjs`), so this is not a bundle-budget regression.

## Conversation switch click → transcript paint (`switch-paint.json`, n=18)

| phase | surface p50 / p95 | DOM p50 / p95 | paint p50 / p95 | element paint p50 / p95 |
|---|---:|---:|---:|---:|
| cold | 22.6 / 31.7 ms | 214.9 / 235.8 ms | 228.6 / 259.7 ms | 239.9 / 280.1 ms |
| warm | 42.3 / 53.0 ms | 42.3 / 53.0 ms | 57.8 / 73.3 ms | 68.4 / 90.2 ms |

Cold `GET /sync` responses in the same samples: 44–116 ms to first byte,
46–128 ms to end, 25–103 KB encoded / 345 KB–1.15 MB decoded. The remaining
cold cost is client ingestion and commit, not the sidebar click (surface is
painted in 25 ms p50).

## Streaming first token and long-task updates (`turn-pipeline-*.json`)

Real TurnRuntime, scheduled controller, rich Markdown renderers and Surface,
with synthetic wire events.

| loaded Turns | hydration → first DOM | event → DOM p50 / p95 | 20-event burst |
|---:|---:|---:|---|
| 64 | 91.5 ms | 18.5 / 19.3 ms | 19.2 ms, 1 commit |
| 512 | 116.4 ms | 18.5 / 19.5 ms | 18.2 ms, 1 commit |
| 4,096 | 167.7 ms | 18.6 / 19.1 ms | 18.4 ms, 1 commit |

A long task's streamed content therefore reaches the DOM per event batch in
about 18–20 ms; a 20-event burst coalesces into one commit. The slower
background refreshes are separate owners: the background-activity chip polls
~3 s active / ~10 s idle (`frontend/src/runtime/sections/background-activity.js:26`)
and Swarm reconciliation polls every 20 s (`frontend/src/conversation/application/swarm-reconciliation-scheduler.ts:8`).

## Failed cold open: before → after

Same scenario: an owned conversation with an answer, the target's
`GET /sync` returning HTTP 503 `{"error":{"code":"database_unavailable",
"message":"Synthetic storage outage"}}`, then the route allowed to succeed
and a browser `online` event dispatched.

Before the change (real probe output):

```
AT 8 {'health': {'state': 'connecting', 'retryCount': 0, 'reason': 'hydrate'},
      'surface': 1, 'notice': '', 'toast': ''}
FAIL {'click': 2793.199999988079, 'seen': None, 'text': ''}
FAIL TEXT
```

The pane stayed empty; health stayed `connecting`; no retry was scheduled;
the only reason was a transient toast that had disappeared.

After (`load-recovery-after.json`):

```json
{"clickToFirstNoticeMs": 50.7, "clickToVisibleReasonMs": 50.8,
 "visibleReason": "无法打开此会话：Synthetic storage outage — 正在自动重试。",
 "syncRequestsBeforeRecovery": 3, "onlineToRenderedMs": 146.7,
 "wallSecondsAfterUnblock": 0.416, "pageErrors": []}
```

The fix is in `frontend/src/core/conversation-sync.ts:840`
(`scheduleSnapshotRetry`): a failed snapshot now retries even when the caller
asked for no live stream (`hydrate(false)`), publishes `recovering` instead of
re-entering `connecting` (`:524`), and the Surface shows a retry-backed health
state immediately (`frontend/src/conversation/presentation/conversation-view-model.ts:675`).
The banner carries the server's own reason through
`frontend/src/runtime/sections/main/main_conv_lifecycle.js:266` and
`frontend/src/runtime/sections/main/conversation_turn_store.js:1441`.

## Remaining gaps (not fixed here)

- A silently dead converse stream is not declared degraded until the
  contract's 37.5 s heartbeat grace (`contracts/conversation_sync_v3.yaml:28`);
  a clean close or browser `online` recovers in 50–147 ms, a silent stall
  does not. The user can read stale content as live for that window.
- Cold conversation open is still 229 ms p50 / 260 ms p95 to paint; the
  authoritative snapshot is 46–128 ms and the rest is client ingestion/commit.
- Startup is 1,089 ms to `app-ready` / 1.889 s to first transcript on
  loopback, with the main entry at 627.8 of 630 KiB gzip.
- Background activity and Swarm status poll at ~3/10 s and 20 s; they are not
  streamed like foreground content.
- `frontend/src/features/coordinator-task-deliverables.ts:202` renders a
  generic error plus Retry for every list failure (`:209`), including failures
  a retry cannot change; `frontend/src/features/world/journal.ts:52` drops the
  error kind, so `frontend/src/features/world/panel.ts:473` always says
  “暂时读不到” and offers Retry (`:474`). Both need a typed error carried into
  presentation.
- Settings channel status shows the durable `connected` account state without
  the live bridge state; `lib/router/watchdog/snapshot.py:186` already computes
  `can_send` and `send_refusal`, but `ChannelAccountView` has no such fields.
