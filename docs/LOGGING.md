# Logging and incident diagnostics contract

This document is the operating contract for Tofu's Rust logging streams and
diagnostics. Stream writers own their formats and rotation; the diagnostic
reader (`packages/tofu-front-rs/host/src/routes/logs/diagnose.rs`,
`packages/tofu-front-rs/host/src/routes/log_fingerprint.rs`) parses those
formats without depending on storage. Incident records conform to
`contracts/log_incident_v1.schema.json`; browser crash records conform to
`contracts/client_crash_v1.schema.json`.

Legacy streams such as `app.log`, `error.log` and `incident.jsonl` are read by
diagnostics when they exist on disk but are not written by the current Rust
service.

## Stream inventory

| Path | Producer | Format | Rotation & retention |
|---|---|---|---|
| `logs/server-manager.log` | `tofu-manager` lifecycle (`server_manager`) and supervisor HTTP door (`supervisor`) via `packages/tofu-manager/src/log.rs`; `tofu-ctl` restart lines (`tofu-ctl`) via `packages/tofu-cli/src/approval.rs` | `YYYY-MM-DD HH:MM:SS,mmm LEVEL [logger] message` (local time; `LEVEL` is `INFO`/`WARNING`/`ERROR`) | copy-truncate, 8 MiB active ceiling, 3 numbered backups |
| `logs/server-console.log` | `tofu-manager` console relay of `tofu-server` stdout/stderr (source `tofu-server`, `packages/tofu-manager/src/manager/spawn.rs`) and `tofu-engine` stdout/stderr (source `tofu-engine`, `packages/tofu-manager/src/resident.rs`) | `<manager prefix INFO [source]> <payload>`; payload bytes unchanged | copy-truncate, 32 MiB, 3 backups; never truncated at spawn |
| `logs/native-storage-host.log` | managed storage child (`tofu-db` or `tofu-sql-authority`) stdout/stderr, opened directly by the manager (`packages/tofu-manager/src/resident.rs`) | engine JSON records, UTC-Z text lines, or raw child stderr lines (formats below) | copy-truncate, 32 MiB, 3 backups; registered stream `native_storage_host`; never truncated at spawn |
| `logs/frontend.log` | browser console relay `POST /api/v4/logs/client` (`packages/tofu-front-rs/host/src/routes/client_log_relay.rs`) | `YYYY-MM-DD HH:MM:SS [LEVEL] frontend [tofu-front-host]: [rid:<id>] [client:<session>] <message>` | no rotation writer; 0600 file in 0700 directory; fsync of file, directory and parent; newest 200 entries per burst |
| `logs/audit.log` | `tofu-manager` storage-engine decisions (`packages/tofu-manager/src/native_engine.rs`) | JSONL `{"timestamp":"<UTC ISO-8601 Z>","event":"<name>",...}` | no rotation writer; diagnostics inventory counts it |
| `logs/lead-audit/lead-audit-YYYY-MM-DD.jsonl` | single lead-audit owner `tofu_manager::lead_audit::record` (`packages/tofu-manager/src/lead_audit.rs`) | compact JSONL `{"ts":<epoch ms>,"kind":"<kind>",...fields}` | today plus previous 7 local days (8 files); 0600 file in 0700 directory; `flock` append; pruned once per directory and day |
| `logs/llm-audit/llm-audit-YYYY-MM-DD.jsonl` | single outbound LLM audit owner `tofu_core_utils::llm_audit::record` (`packages/tofu-core-utils/src/llm_audit.rs`), called from `ResilientStreamingProvider::stream_with_policy`, `headless_text`, and `compat_llm` | compact secret-free JSONL (`ts`, `owner_user_id`, `process`, `caller`, `selection_reason`, `conversation_id`, `provider_id`, `logical_model`, `wire_model`, `status`, `http_status`, `error_kind`, token counts, `estimated_cost_usd`, `elapsed_ms`) | 30 UTC days; 0600 file in 0700 directory; `O_NOFOLLOW` + exclusive file lock append; pruned once per directory and UTC day; queried via `tofu inspect-llm` |
| `--log-file PATH` (optional) | `tofu-server` `Logger` (`packages/tofu-server/src/logging.rs`) | `ts=<epoch_secs> level=<DEBUG\|INFO\|WARN\|ERROR> event=<name> k=v ...` | none (explicit path, no rotation); the manager does not pass it, so server output reaches `server-console.log` through stderr |

### Line formats

| Format | Shape | Written by |
|---|---|---|
| Manager | `YYYY-MM-DD HH:MM:SS,mmm LEVEL [logger] message` | `server-manager.log`; prefix stamped on every relayed console line |
| Server structured | `ts=<epoch_secs> level=<DEBUG\|INFO\|WARN\|ERROR> event=<name> k=v ...` | `tofu-server` stderr / `--log-file`; values with characters outside `[A-Za-z0-9._-/ :@+]` are JSON-quoted |
| Console relay | `YYYY-MM-DD HH:MM:SS,mmm INFO [tofu-engine\|tofu-server] <payload>` | `server-console.log`; a line already carrying a manager prefix is not stamped twice, and the payload is never rewritten |
| Engine JSON | `{"source":"tofu-db","timestamp":"YYYY-MM-DDTHH:MM:SS.mmm+00:00","level":"info\|warn\|error","target":"...","message":"..."}` | `packages/tofu-db/src/engine_log.rs`; lands in `native-storage-host.log` and `server-console.log` |
| UTC-Z text | `YYYY-MM-DDTHH:MM:SS(.mmm)?Z LEVEL [logger] message` | storage host text lines in `native-storage-host.log` |
| Legacy text | `YYYY-MM-DD HH:MM:SS [LEVEL] logger [thread]: message` | legacy `error.log` fallback |
| Frontend | `YYYY-MM-DD HH:MM:SS [LEVEL] frontend [tofu-front-host]: [rid:<id>] [client:<session>] <message>` | `frontend.log` |

## Rotation and retention

- `packages/tofu-manager/src/log_retention.rs` registers exactly three managed
  streams: `server_console` (`server-console.log`, 32 MiB, 3 backups),
  `server_manager` (`server-manager.log`, 8 MiB, 3 backups) and
  `native_storage_host` (`native-storage-host.log`, 32 MiB, 3 backups).
- Overrides are `TOFU_<STREAM>_LOG_MAX_BYTES` (clamped 1 MiB..1 GiB) and
  `TOFU_<STREAM>_LOG_BACKUPS` (clamped 1..64), where `<STREAM>` is the
  uppercase stream name (`TOFU_SERVER_CONSOLE_LOG_MAX_BYTES`,
  `TOFU_SERVER_MANAGER_LOG_BACKUPS`, `TOFU_NATIVE_STORAGE_HOST_LOG_MAX_BYTES`).
- Rotation is copy-truncate: when the active file exceeds its ceiling, the
  newest complete-line tail at most one ceiling long is copied to `.1` after
  numbered backups are shifted; the active file is then truncated to 0 under an
  exclusive `flock`. A trailing partial record is dropped, which can leave an
  empty `.1`.
- A backup whose last write falls on the current local day is never dropped:
  the numbered chain grows by one slot instead (`numbered_backup_slots`); older
  backups beyond the chain are removed on a later rollover.
- The manager maintains all three streams at startup, before every child spawn
  (`maintain_stream_log`) and every 900 s (`maintain_manager_logs`). A spawn
  stream-maintenance failure fails that spawn; a periodic maintenance failure is
  reported as a `server-manager.log` WARNING.
- Managed directories are `0700` and files `0600`; symlinks and non-regular
  targets are refused (`O_NOFOLLOW`). Existing permissive modes are tightened.
- `frontend.log` and `audit.log` have no rotation writer in this service.
  Diagnostics inventory counts every direct regular file in `logs/` against
  `TOFU_LOG_TOTAL_BUDGET_BYTES` / `TOFU_LOG_TOTAL_BUDGET_MB` (clamped
  64 MiB..16 GiB, default 1024 MiB) and reports `over_budget_bytes`.

## Data flow

```text
tofu-manager lifecycle / supervisor HTTP ──> logs/server-manager.log (+ stderr mirror)
tofu-ctl restart audit ────────────────────> logs/server-manager.log
tofu-server stdout/stderr ──> relay[tofu-server] ──> logs/server-console.log
tofu-engine stdout/stderr ──> relay[tofu-engine] ──> logs/server-console.log
tofu-db / tofu-sql-authority child stdio ──> logs/native-storage-host.log
browser console relay (POST /api/v4/logs/client) ──> logs/frontend.log
storage-engine decisions ──> logs/audit.log
manager + dispatch events ──> logs/lead-audit/lead-audit-YYYY-MM-DD.jsonl
outbound LLM dispatches (engine + server) ──> logs/llm-audit/llm-audit-YYYY-MM-DD.jsonl (read by `tofu inspect-llm`)
HTTP >= 400 response ──> bounded queue ──> Logger event(http.request_error) ──> stderr / --log-file
GET /api/v4/logs/diagnostics ──> reads logs/ (and data/log-maintenance-last.json) directly
```

The storage refusal path does not depend on the storage authority running: the
diagnostic report is built from the directory and returns even when storage is
unavailable.

## Structured records

### HTTP request errors

`finalize_response` in `packages/tofu-front-rs/host/src/lib.rs` emits exactly
one record for every HTTP response with status >= 400 (status 101 is skipped)
through the `RequestErrorLog` trait. Fields:

| Field | Value |
|---|---|
| `request_id` | the request's id (`X-Request-Id`) |
| `method` | HTTP method |
| `route` | published route pattern from `crate::authz::operation_for`, else the request path |
| `status` | numeric status |
| `error_code` | handler cause when attached (`ResponseErrorMeta`), else status fallback (`bad_request`, `unauthorized`, `permission_denied`, `not_found`, `method_not_allowed`, `conflict`, `payload_too_large`, `upgrade_required`, `rate_limited`, `internal_error`, `service_unavailable`, `http_error`) |
| `error_kind` | handler kind (`storage`, `http`, ...), else `client` (< 500) / `server` (>= 500) |
| `error_message` | handler cause or status reason, credential shapes redacted by the shared `redact_text` rule, bounded to 512 characters |
| `dropped_since_last` | present only when the queue had dropped records since the last accepted one |

- `packages/tofu-front-rs/host/src/routes/envelopes.rs` attaches the real cause
  to error responses whose public body is static or redacted
  (`v4_problem_with_extensions`, `attach_error_cause`, `v4_storage_problem`,
  `native_storage_error_response`); the public body never carries that cause.
- `packages/tofu-server/src/logging.rs` `request_error_log` installs a bounded
  non-blocking queue (capacity 1024) from `packages/tofu-server/src/composition.rs`.
  Request threads only `try_send`; a full queue counts drops and the next
  accepted record carries `dropped_since_last`. One receiver task writes
  `http.request_error` through `Logger.event` at `WARN` (< 500) or `ERROR`
  (>= 500), so the line reaches stderr (relayed to `server-console.log` as
  `... INFO [tofu-server] ts=... level=... event=http.request_error ...`) and
  the optional `--log-file`.

### Worker correlation records

Both worker records are written to `tofu-engine` stderr as
`tofu-engine serve: <key=value line>`, so they land in `server-console.log`
prefixed `... INFO [tofu-engine]`.

| Event | Emitter | Fields |
|---|---|---|
| `worker.deferred` | `packages/tofu-core-rs/src/engine/serve/execute_job.rs` (Turn still `running`, worker job deferred) | `owner`, `assignment_id`, `attempt_id`, `conversation_id`, `turn_id`, `task_id`, `target_state` (`suspended`), `wake_queued=no`, `reason=none`, `error_detail=none`, `cancellation=none` |
| `worker.settled` | `packages/tofu-core-rs/src/engine/tools/coordination_runtime.rs` (settlement/orphan classification) | same correlation fields, `target_state` (mapped status), `wake_queued=yes\|no`, plus structured `reason`, `error_detail`, `cancellation` |

Both are built from `WorkerSettlementTrace`/`worker_settlement_trace`, so a
deferred attempt joins its settlement by the same ids.

- `reason` is the settlement's structured code: `completed` for completion,
  the closed-set cancellation cause (for example `coordinator_cancel`,
  `planned_restart`, `superseded`, `user_stop`, `budget`) for cancellation,
  else the structured `error_detail` code (for example `quota_exhausted`,
  `restarted`, `orphaned_no_live_worker`, `storage_unavailable`) and finally
  the mapped target state.
- `error_detail` and `cancellation` are identifier tokens or closed-set causes
  taken from `ParentWakeContext`; a free-form provider error or caller
  cancellation note is never copied into the trace (`none` in the line and
  `null` in `WorkerSettlementTrace::record()`), so the trace line cannot leak
  prose or split into forged records.

`engine.turn_control` is emitted by control frames
(`packages/tofu-core-rs/src/engine/resident/control_server.rs`) and engine
control tools (`packages/tofu-core-rs/src/engine/tools/conversation_supervision.rs`,
`packages/tofu-core-rs/src/engine/tools/coordination_runtime.rs`) through
`TurnControlRecord::log_line` in `packages/tofu-core-rs/src/engine/cancel_cause.rs`:

```text
tofu-engine serve: event=engine.turn_control owner=<owner> method=<method> task_id=<task> actor_conversation=<conv> actor_turn=<turn> actor_tool=<tool> reason_kind=<kind>
```

- `actor` is runtime-derived: the registered Turn's conversation/turn (empty
  when the task is not registered) plus the control-frame or tool name.
- `reason_kind` is one of the closed `CANCEL_CAUSES` set: `coordinator_cancel`,
  `superseded`, `user_stop`, `budget`, `unspecified`. `normalize_cause` refuses
  an unknown cause naming the allowed set. Legacy control reasons map through
  `control_cause_and_note`: `user_abort`/`human_stop`/`stop`/`interrupt`/
  `conversation_aborted_by_user`/`user_command_interrupt`/
  `control_conversation_stop` → `user_stop`, `dag_abort` →
  `coordinator_cancel`, anything else → `unspecified`.
- The caller's prose stays a separate `note`, never the cause; no placeholder
  `human` author is written.

### Engine and supervisor records

- `packages/tofu-db/src/engine_log.rs` emits one JSON object per line on stderr
  with fixed keys `source` (`tofu-db`), `timestamp` (RFC 3339 UTC with
  milliseconds, `+00:00`), `level` (`info`/`warn`/`error`), `target`, `message`.
  Refused storage requests use `target=request_error` and carry `operation`,
  `code`, `retryable`, `correlation_id`, `message`. Completed authority holds
  of at least one second emit `authority_hold` with `operation`, `elapsed_ms`,
  `phases`, `stages` and commit shape (`docs/RESOURCE_CONTROL.md`); the
  record's `timestamp` marks the hold's end.
- Manager supervisor HTTP audit events are `server-manager.log` INFO lines
  `[audit] <event> {...}` (events include `supervisor_reload_requested`,
  `supervisor_reload_refused`, `deferred_restart_gate`,
  `lifecycle_control_refused`; `packages/tofu-manager/src/http/quiescence_probe.rs`).
- Failed Turn attempts emit one single-line engine stderr record
  `tofu-engine serve: attempt <attempt_id> settled with error owner=<id> conversation_id=<id> turn_id=<id> task_id=<id> model=<id> kind=<kind> finish_reason=<finish> [detail=<bounded redacted single-line excerpt>]`
  (`packages/tofu-core-rs/src/engine/serve/execute_job.rs`), relayed to
  `server-console.log`. Carrying whole `conversation_id`, `turn_id`, `task_id`,
  and `attempt_id` lets `tofu inspect-conversation` match failed attempts
  directly, and collapsing newlines keeps multiline upstream payloads on one
  record.
- Failed tool calls emit one structured engine stderr line
  `tofu-engine serve: event=tool.failed owner=<id> conversation_id=<id> task_id=<id> attempt_id=<id> turn_id=<id> round=<n> llm_round=<n> tool=<name> call_id=<id> [parent_call_id=<id>] [program_call_id=<id>] [operation_id=<id>] status=<error|rejected> [effect_state=<state>] [workspace=<path>] [duration_ms=<ms>] error_chars=<n> [error_truncated=yes] error="<bounded redacted excerpt>"`
  (`packages/tofu-core-rs/src/engine/tool_diagnostics.rs`, emitted from
  `session.rs` for top-level calls and child `tool_complete` events). Plain
  cancellation (`status=aborted`) is not logged. The excerpt is one line,
  credential-shape redacted with the shared `redact_text` rule, and bounded to
  512 characters; a failed `run_command` logs only its status markers
  (`[Command timed out]`, `[exit code: ...]`, ...) and never its stdout/stderr
  body. The full tool result remains in the Turn transcript, keyed by
  `conversation_id`/`turn_id`/`call_id`. Parent ids correlate a failed gateway
  child (`execute`/`execute_tools`/`execute_program`) with its outer call.
- When an attempt binds a workspace root that is missing or not a directory,
  the engine emits one `tofu-engine serve: event=workspace.unavailable owner=<id>
  conversation_id=<id> task_id=<id> attempt_id=<id> turn_id=<id>
  workspace=<path> reason=<os error or not_a_directory>` line
  (`packages/tofu-core-rs/src/engine/serve/execute_job.rs`) before the first
  model round. Tool errors such as `workspace root unavailable (<path>): ...`
  name the same path, so the attempt line and later `tool.failed` line join on
  whole ids and workspace.

### Failure surfacing

A failed log write/append/rotation is never silently discarded; each line names
the target path and OS error. The rows marked "once per episode" reset on the
next successful write; other rows are emitted for each failed operation.

| Failure | Diagnostic (channel) |
|---|---|
| `server-manager.log` append fails | stderr `manager log append failed path=<path> error=<os error>`, once per episode (`packages/tofu-manager/src/log.rs`) |
| console relay thread spawn or pipe read fails | `server-manager.log` WARNING `console relay source=<source> stage=<spawn\|read> path=<path> error=<error>` (`packages/tofu-manager/src/resident.rs`) |
| console relay append per line fails | WARNING `console relay source=<source> could not append to <path>: <error>`; the pipe keeps draining |
| `audit.log` append fails | WARNING `audit log append failed path=<path> event=<event>: <error>` (`packages/tofu-manager/src/native_engine.rs`) |
| delegated-history append fails | `tofu-engine serve: ... delegated history append failed path=<path> action=<action>: <error>` |
| engine readiness line write fails | `tofu-engine serve: failed writing readiness line: <error>` |
| `tofu-server` Logger file write fails | stderr `event=log.write_failed path=<path> error=<error>`, once per episode (`packages/tofu-server/src/logging.rs`) |
| backup shift fails during rotation | wrapped `remove oldest log backup <path>: <error>` / `rename log backup <src> to <dst>: <error>`; rotation aborts before the active log is truncated |
| stream maintenance fails | `lifecycle log maintenance failed for stream=<name> path=<path>: <error>` (WARNING from the manager) or a spawn failure |
| log directory/file is not a private regular target | `log root is not a direct directory: <path>` / `log target is not a regular file: <path>` |
| browser relay append fails | fsync errors for file, directory and parent surface as an error; the endpoint returns a failed receipt instead of acknowledging (`packages/tofu-front-rs/host/src/routes/client_log_relay.rs`) |

## Durable lead-audit stream

One compact JSONL stream, `logs/lead-audit/lead-audit-YYYY-MM-DD.jsonl`, one
file per local day, owned by `packages/tofu-manager/src/lead_audit.rs`
(`record(kind, fields, logs_dir)`, called by the manager and by
`packages/tofu-front-rs/host/src/project_dispatch_service/dispatch_events.rs`).
Each record is `{"ts": <epoch ms>, "kind": "<kind>", ...fields}`. Writes use
mode `0600` in a `0700` directory with an exclusive `flock`, are best effort
(never raise, return `false` on error, callers ignore the result), and prune
files older than today plus the previous 7 local days once per directory and
day. Kinds emitted by the current Rust service:

| `kind` | Emitter | Fields |
|---|---|---|
| `restart_outcome` | `tofu-manager` (`packages/tofu-manager/src/manager/state.rs`, `packages/tofu-manager/src/manager/reconcile.rs`): each settled restart and the first readiness | settled restart: `outcome` (`refused`/`retrying`/`deferred`/`spawned`/`paused`), `message`, `settledAt`, plus the `lastRestart` fields (`uncleanCloses`, worker pid/process start); first readiness: `outcome=ready`, `pid`, `source`, `bootSeconds`, `secondsSinceRequest` |
| `scheduler.task` | `sweep_due_router_scheduler_tasks_at` (`packages/tofu-front-rs/host/src/project_dispatch_service.rs`), once per due scheduler task | `owner`, `task_id`, `taskType`, `occurrence` (`@once:...` or `YYYY-MM-DDTHH:MM`), `outcome` (`executed`/`skipped`/`claim-refused`/`record-write-failed`), `reasonCode` (e.g. `wake_dispatched`, `wake_steered`, `wake_queued`, `wake_noop`, `watchdog_state_unchanged`, `watchdog_no_attention`, `claim_not_granted`, `record_write_failed`), `success`, `reason`, `targetConv` (null when absent), `wakeKey` (null when absent), `recordError` when a record/update write failed, `stateDigest` on Watchdog periodic reviews (stored state fingerprint) |
| `watchdog.review` | same sweep, once per idle project board included in a Watchdog review that actually wakes Watchdog (unchanged non-actionable states skip with only a `scheduler.task` record) | `owner`, `projectPath`, `conversationId`, `actionable` (dangling + orphaned + ready), `recheckable`, `revivable`, `danglingDecision`, `orphanedDispatch`, `readyToDispatch`, `recheckableExternalWait`, `taskCount`, `taskKeyCount`, `boardRevision`, `openSignals`, `stateDigest` |
| `coordinator.wake` | `record_coordinator_wake_attempt` / `dispatch_events::record_coordinator_wake` at every `wake_coordinator` call site in `tofu-front-host` (DAG transition effects, scheduler sweep, owner revive), once per attempt | `owner`, `projectPath`, `targetConv`, `wakeKey`, `outcome` (`dispatched`/`steered`/`queued`/`noop`/`error`), `reason` (e.g. `dag_all_terminal`, `watchdog_review`, `portfolio_review`, `commitment_due`, `scheduled_target`, `owner_revive`), `error` when the attempt failed |

Earlier kinds (`authority_refusal`, `turn_trace_summary`, `turn_trace_rounds`,
`round_prep_timing`, `owner_delegation_action`, `model_switch`) are not emitted
by the current Rust service; readers ignore unknown `kind` values.

## Diagnostics endpoint

`GET|HEAD /api/v4/logs/diagnostics` (`packages/tofu-front-rs/host/src/routes/logs/diagnose.rs`)
requires the `admin` scope (401 without a principal, 403 without `admin`). It
never touches storage.

| Parameter | Range / default |
|---|---|
| `window_hours` | `0.05..=720`, default `24` |
| `max_items` | `1..=100`, default `20` |
| `max_bytes` | `4096..=131072`, default `32768` |
| `request_id`, `conversation_id`, `task_id`, `trace_id` | optional selectors, trimmed to 128 characters |

Invalid numeric or out-of-range input returns 400. The response is a bounded
JSON report (`ETag` / conditional GET supported):

| Key | Contents |
|---|---|
| `schema_version` | `1` |
| `generated_at`, `scope` | UTC report time; window, selectors, requester, `include_all_users`, `max_output_bytes` |
| `summary` | `source` (`incident_journal`, `managed_log_fallback`, or `error_log_fallback`), `storage_independent: true`, `bytes_scanned`, `physical_checkpoints`, `occurrences`, `unique_fingerprints`, `returned_fingerprints`, `invalid_lines`, `scan_truncated`, `scan_read_errors`, `correlation_occurrences` (null for text fallbacks) |
| `incidents` | fingerprint rollups: `fingerprint`, `level`, `logger`, `template`, `exception`, `source`, `event`, `count`, `checkpoints`, `sample`, `first_seen`, `last_seen`, `age_seconds`, `correlations` |
| `timeline` | newest incident checkpoints (at most `min(20, max_items)`) |
| `inventory` | `total_bytes`, `budget_bytes`, `over_budget_bytes`, `file_count`, `largest_files` (top 16), `unmanaged_files` (up to 24), `insecure_managed_count`, `insecure_managed_files` (non-`0600` managed files, up to 24) |
| `maintenance` | mirror of `data/log-maintenance-last.json` when present (counts and first 10 errors), else `{}` |
| `policy` | `schema_version`, `stream_count: 24`, `total_budget_bytes` |
| `action_hints`, `evidence_paths`, `truncated` | bounded hints and the scanned file paths |

### Scan and fallback order

1. `incident.jsonl` and its numeric rotations are read first when present.
   Each line must be a JSON object conforming to
   `contracts/log_incident_v1.schema.json`; `occurrence_delta` is clamped to
   `1..=1_000_000_000`, persisted `fingerprint` wins, and selectors/user
   filters apply.
2. When no selectors are set, no incident bucket matched, and the requester
   may see all users, the reader falls back to the managed streams the Rust
   service writes, in order: `native-storage-host.log`, `server-manager.log`,
   `server-console.log`, then legacy `error.log` (each with its numeric
   `.<n>` rotation family). `source` becomes `managed_log_fallback` when a
   Rust stream produced records, else `error_log_fallback`.
3. The fallback pass shares the 8 MiB scan budget with the journal pass; when
   parsed journal lines produced no in-window buckets and consumed the whole
   budget (for example a stale rotation), the budget is reset once for the
   live managed streams. A budget filled by unparseable bytes does not reset
   it. The reset never clears `scan_truncated`, which means retained source
   bytes were omitted, not that a producer dropped events.
4. Results sort by level (desc), count (desc), last seen (desc), fingerprint
   (asc). `evidence_paths` lists the files actually read in order.

### Fingerprint formats

- Template normalization (`normalize_template` in
  `packages/tofu-front-rs/host/src/routes/log_fingerprint.rs`) takes the first
  line of a record, drops `[mailbox-correlation ...]` and
  `[coalesced N identical occurrences; window_total=N]` prefixes, replaces
  quoted strings longer than 80 characters with `'<payload>'`, then rewrites
  URLs → `<url>`, paths with two or more segments → `<path>`, UUIDs → `<uuid>`,
  hex runs of 6+ characters → `<hex>`, digits → `<n>`, collapses whitespace
  and truncates to 200 characters.
- Exception signature: when the text contains `Traceback (most recent call
  last)`, the last frame becomes `basename:function` and a trailing exception
  token ending in `Error`, `Exception`, `Warning`, `Exit`, `Interrupt`,
  `Timeout`, `Fault`, `Abort` or `Killed` becomes `Type`; the signature is
  `Type@file:func` (missing halves render `?`).
- Fingerprint: first 16 lowercase hex characters of SHA-1 over
  `"<level>|<logger>|<template>|<exception_signature>"`. Display text is
  `<template>` or `<template> [<signature>]`. Levels normalize to `DEBUG`,
  `INFO`, `WARNING`, `ERROR`, `CRITICAL`. Journal entries without a stored
  `fingerprint` are recomputed from `level`, `logger` and `sample` (or
  `template`).
- Parsers (`parse_header_line`, `parse_json_log_line` in
  `packages/tofu-front-rs/host/src/routes/log_fingerprint.rs`) accept the
  legacy, manager, server-structured, UTC-Z and engine-JSON layouts listed
  above; a non-header line continues the previous multi-line record. Console
  relay envelopes (`INFO [tofu-server|tofu-engine|tofu-db] <payload>`) unwrap
  inner server-structured levels, engine JSON records, and `tofu-engine`
  `settled with error` / `panicked at` lines so they rank at their true
  `ERROR`/`WARNING` severity instead of `INFO`.
- Samples and templates are bounded (2,000 characters during extraction, 700
  in the bucket, 500/240 in output; template 300, exception 160/200); report
  size fitting drops timeline entries, inventory lists, incident samples,
  incidents (down to 3, then 2, then 1), maintenance detail and hints, setting
  `truncated: true`.

### Inventory stream families

`DIAG_POLICY_STREAMS` (24 entries) maps file names to inventory families:
`app.log`, `access.log`, `error.log`, `vendor.log`, `frontend.log`,
`desktop_client_diag.log`, `incident.jsonl`, `audit.log`, `server-console.log`,
`server-manager.log`, `native-storage-host.log`, `supervisor_tofu.log`,
`supervisor-watchdog.log`, `watchdog.log`, `storage-postgresql.log`,
`raw_sse_anomaly.log`, `raw_sse.log`, `cgroup_pressure.log`, `faulthandler.log`,
`tofu_faulthandler_*.log`, `desktop.log`, `desktop-agent.log`, `adapter.log`,
`supervisor-server.log`. A matching `.<digits>` suffix is the same family;
other direct files are reported as `unmanaged`. Symlinks are never counted or
followed.

## Other log routes

| Route | Behavior |
|---|---|
| `GET|HEAD /api/v4/logs/aggregates` | Owner-required, fail-open: runs storage `log_aggregate.query` (`level`, `sort` = `count`/`last_seen`/`level`, `limit` 1..500 default 100, `q` ≤ 100 chars); storage failure returns `{items: [], unavailable: true}` |
| `GET|HEAD /api/v4/logs/digest` | Owner-required; storage aggregate plus a baseline at `data/config/log_digest_baseline.json` (top 5,000 fingerprints, interval from the snapshot policy). When storage is unavailable it falls back to `diagnose_logs_native` (`unavailable: true`, `fallback: "incident_journal"`); non-admin callers get only their own structured incidents and no inventory, maintenance, policy, evidence paths or scan counters |
| `POST /api/v4/logs/client` | Browser console relay: validates the `{session, url, entries}` envelope (unknown top-level fields and non-string session/url rejected), redacts credential shapes, collapses CR/LF, keeps the newest 200 entries of a burst, message ≤ 1,000 chars/session ≤ 16, and acknowledges only after fsync of file, directory and parent |
| `POST /api/v4/logs/clean` | Pure stateless 7-pass log-noise cleaning pipeline; no log I/O |

## Operator workflow

- Tail the live streams with `tofu ctl logs` (default worker
  `server-console.log`; `--manager` for `server-manager.log`; `--front-door`,
  `-n/--lines`, `-f/--follow`).
- Start broad investigations with the bounded diagnostics endpoint:

```text
GET /api/v4/logs/diagnostics?window_hours=24&max_items=20&max_bytes=32768
GET /api/v4/logs/diagnostics?request_id=<id>
GET /api/v4/logs/diagnostics?conversation_id=<id>
GET /api/v4/logs/diagnostics?task_id=<id>
GET /api/v4/logs/diagnostics?trace_id=<id>
```

- When storage is healthy and the question is one conversation, read the
  durable transcript first: `tofu inspect-conversation <conversation_id>` (it
  also matches log lines by whole ids; see
  `docs/contracts/CONVERSATION_DIAGNOSTICS.md`).
- `tofu ctl support-bundle` collects logs (including manager/console/error/
  incident files when present) under its own export policy.

## Browser crash capture

`frontend/src/core/page-crash-journal.ts` keeps an alive marker in
`sessionStorage` and breadcrumbs (latest `browser.main_thread_stall`,
uncaught errors, console errors, environment; never payloads or page text);
`frontend/src/core/page-crash-origin.ts` publishes one origin record held by
a Web Lock so any later tab can report an unclean exit; the page names
`Reporting-Endpoints: crash-reporting="api/v4/client/browser-reports"` and
`window.crashReport` keys for Chrome crash reports. Stall evidence is owned by
`frontend/src/core/browser-responsiveness-monitor.ts` and reaches
`frontend.log` through the console relay.

`POST /api/v4/client/crash-report` and `POST /api/v4/client/browser-reports`
(`packages/tofu-front-rs/host/src/routes/client_support.rs`) validate strictly
against `contracts/client_crash_v1.schema.json`, refuse malformed input with
400 and bodies over 1 MiB (`maxBodyBytes`) with 413, drop other report types and
other origins without retry, stamp the authenticated owner, and append one
`tofu.client-crash/v1` JSON line to `client-reports.jsonl` under the report
store directory (`data/client_reports/`, or `TOFU_CLIENT_REPORTS_DIR`). Segments
rotate at 4 MiB, 8 kept (`packages/tofu-front-rs/host/src/routes/mobile.rs`).
`GET /api/v4/mobile/client-report` lists stored reports (admin scope). The
Watchdog signal producer referenced by older notes is not composed; a crash
report is recorded by this owner.

## Raw archives are reclaimed oldest-first

Raw archives (`packages/tofu-db/src/raw_archive.rs`) are reconstructible
diagnostic evidence, not durable user state. A live `raw_archive.put` that
would exceed a ceiling reclaims the oldest archives in the same transaction
before inserting: the conversation's own at `MAX_RAW_ARCHIVES_PER_CONVERSATION`
(1,792), the Attempt's own by its index for the per-Attempt stored-byte budget,
the owner's by the owner age index at `MAX_RAW_ARCHIVES_PER_OWNER` (65,536),
and for bytes the owner's oldest bodies by the owner body age index. At most
`MAX_RAW_ARCHIVES_RECLAIMED_PER_PUT` (64) archives retire per put and legacy
index backfill advances at most `MAX_RAW_ARCHIVE_AGE_BACKFILL_ROWS_PER_PUT`
(512) rows per put. The tenant byte budget is
`MAX_RAW_ARCHIVE_TENANT_BUDGET_BYTES` (4 GiB). Whatever is still exceeded keeps
the prior refusal or body scrub (placeholder reasons `quota_exhausted` /
`attempt_limit`); replays and offline restores never reclaim. See
`docs/STORAGE_TOFUDB.md` for the storage contract.

## Adding a diagnostic

- Route new records through an existing owner: `tofu-server` uses its `Logger`
  (`event` with structured fields), the engine writes `tofu-engine serve: ...`
  lines or `engine_log` JSON to stderr, the manager uses `mlog!`/`slog!`, and
  durable lead telemetry uses `tofu_manager::lead_audit::record`. Do not add a
  private log file handler or a new log family.
- Log whole conversation, task, attempt and tool-call ids as `key=value`
  fields; never a shortened prefix. Tag the record with a stable `event=` name.
- Do not log request/response bodies, prompts, credentials, cookies, provider
  keys or raw command text; log sizes, counts, hashes, status codes, operation
  names and identifiers instead.
- Redact credential shapes with the shared `redact_text` rule and bound
  messages (HTTP error records: 512 characters).
- Keep diagnostic emission best-effort: a diagnostic write or failure must
  never change a business result or propagate an error, and every failed
  write/rotation names its path and OS error once per episode.
