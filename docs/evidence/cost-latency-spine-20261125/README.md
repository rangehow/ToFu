# Cost/latency spine — frozen baseline (2026-11-25)

Evidence for the measurement spine delivered by `scripts/cost_latency_spine.py`
(contract: `docs/LLM_COST_OPTIMIZATION.md`, "Measurement spine: before/after
numbers"). These files are a read-only snapshot; the live SQLite authority keeps
changing, so quote these numbers rather than re-running the same window later.

Files:

- `baseline.json` — the full report document the run produced (`--save`).
- `baseline.txt` — the same run printed for humans.
- `comparison.txt` — a two-window `--base-since/--base-until` run, showing the
  delta plus the quality-gate block.

## Sources

- Turn projections: `/mnt/rangehow/github-recovery-2026-11/ToFu/data/tofu.db`,
  table `storage_conversation_turns` (opened `mode=ro`). Turn-native rows begin
  at 2026-11-24 11:27:28 local; earlier history survives only in rotated logs
  and has no per-Turn token metering.
- Application logs: `/mnt/rangehow/github-recovery-2026-11/ToFu/logs/app.log*`
  (four rotations, 2026-11-24 09:55 → run time, no overlap).

## Command (baseline)

```sh
cd <checkout>
PYTHONPATH=$PWD .venv/bin/python3 scripts/cost_latency_spine.py \
  --since '2026-11-24 12:00:00' --until '2026-11-25 22:00:00' \
  --db /mnt/rangehow/github-recovery-2026-11/ToFu/data/tofu.db \
  --logs --logs-dir /mnt/rangehow/github-recovery-2026-11/ToFu/logs \
  --save docs/evidence/cost-latency-spine-20261125/baseline.json
```

## Baseline window: 2026-11-24 12:00:00 → 2026-11-25 22:00:00 (local, half-open)

3,483 metered API rounds over 88 metered assistant Turns. Cost is the recorded
per-round projection price (`cost.costUsd`, `lib/pricing`, USD); latency is the
round's `stream_elapsed_ms`.

| category | n | input | cached | output | cost USD | p50 ms | p95 ms | cache hit |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `conversation.turn_initial` | 86 | 10,320,318 | 6,725,265 | 198,283 | 2.1997 | 13,848 | 143,422 | 65.2% |
| `agent.tool_round` | 3,381 | 937,382,479 | 914,860,323 | 3,655,416 | 30.6618 | 12,557 | 56,748 | 97.6% |
| `agent.continuation_round` | 16 | 4,329,659 | 3,719,552 | 207,658 | 1.0746 | 148,684 | 173,684 | 85.9% |
| `translation` | 1,127 | unavailable | unavailable | 46,927 (62 rows) | unavailable | 1,720.5 | 19,945.1 | unavailable |
| `title_generation` | 0 | — | — | — | — | — | — | — |
| `compaction` | 0 | — | — | — | — | — | — | — |
| `daily_report` | 5 | unavailable | unavailable | unavailable | unavailable | unavailable | unavailable | unavailable |

By lane: chat 1,967 rounds / $22.3927 / p50 13,399 ms; coordinator 186 rounds /
$3.0889 / p50 18,383 ms; worker 1,330 rounds / $8.4545 / p50 11,095 ms.

By model: `hy4` 938 rounds / $25.0432 / p50 19,215 ms; `qwen4-max` 211 rounds /
$4.5105 / p50 14,545 ms; `deepseek-v4.1-flash` 732 rounds / $2.1204 / p50
10,016 ms; `deepseek-v4.1-flash-1017` 1,602 rounds / $2.2620 / p50 11,319 ms.
The fleet, not one model, explains the price: `hy4` alone is 74% of Turn cost.

Quality gate (Turn outcomes by creation time): chat 23/28 settled completed
(82.1%), coordinator 44/69 (63.8%), worker 14/15 (93.3%). Provider retries
7/3,381 tool rounds, 2/86 initial rounds, 1/16 continuation rounds; zero
empty-output rounds.

Scope cross-check: `■ DONE` task lines over the same window are 146 (111 priced)
and sum to ¥450.950 = $62.286 at `DEFAULT_USD_CNY_RATE` 7.24, while the
Turn-projection total is $33.9361. Task lines include translation, compaction,
title and daily-report work that a settled Turn cannot attribute; the report
prints both instead of blending them.

## Two-window comparison (mechanics)

`comparison.txt` compares 2026-11-24 12:00–23:59 with 2026-11-25 00:00–22:00.
It is not a like-for-like optimization claim: the model mix changed between the
windows (`hy4` + `qwen4-max` before; `deepseek-v4.1-flash*` added after). The
spine shows that directly — `hy4` cost $23.6333 → $1.4099 (-94.0%) on 892 → 46
rounds — and the new models report `unavailable (no evidence on base)` instead
of a fabricated zero. That is the point: a delta is only interpretable next to
its sample counts and model mix.

Both files are snapshots of a live authority. Turns still settling between two
runs can move a category slightly (the two runs above were launched back to
back and their model rows add up exactly: 892 + 46 = 938). Read each table from
its own file; do not mix rows across files.

## What stays unavailable (and what would meter it)

Printed by every run; see `docs/LLM_COST_OPTIMIZATION.md` for the ownership.

- Compaction/summary: the window records 2 `[Compact] Force-compact
  TRIGGERED` events (compaction ran), but `[CompactUsage]`
  (`lib/tasks_pkg/compaction/_compaction_usage.py:113`) emitted no row and
  `merge_compaction_usage_into_total` (`:119`) folds those tokens into the
  owning Turn. Persist the compaction usage ledger on the Turn projection
  separately.
- Translation: `output_tokens` on 62/1,127 dispatches; `dispatch_total` latency
  for 1,127; no input tokens and no price. Add `prompt_tokens` to
  `response_usage` in `lib/llm/diagnostic_timing.py` (or log a per-call price).
- Title generation: no `[TitleGen]` row in the window (auto-titles did not run).
  Its line has prompt/completion tokens and elapsed but no cached count; cost
  would be an upper bound. Log `cache_read_tokens` in
  `lib/conversations/title_gen.py`.
- Daily report: 5 requests logged, no usage. Log the completion usage in
  `lib/daily_report/conversations.py`.

## Reproduce

```sh
PYTHONPATH=$PWD .venv/bin/python3 -m pytest -q tests/diagnostics/test_cost_latency_spine.py
```

The unit suite proves the classification, the unavailable-not-zero rule, the
percentile convention, the delta math and the quality ratios without touching
the live database or logs.