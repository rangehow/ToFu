# tofu-manager guidance

Sole lifecycle manager for Tofu. `supervisor.sh` launches `tofu-manager`
and uses `TOFU_MANAGER_BINARY` as the explicit binary override. The current
process boundaries are in `docs/ARCHITECTURE.md`.

- `packages/tofu-manager` is the single authority for lifecycle state, the
  supervisor HTTP protocol, `data/server-manager-state.json`, and
  `logs/server-manager.log`.
- Every refusal is decided before `stop_locked(.., keep_desired_running=true)`
  in `LifecycleManager::restart` (the commit point); after it, failures go to
  `replacement_failed` and the failure budget, never to a latch.
- Native Rust lifecycle policies: resource composition (`src/resource_policy.rs`,
  derived from `contracts/resource_policy_v1.json`), local placement
  (`src/local_placement.rs`), supervisor HTTP server (`src/http/`: 7 decomposed
  modules — `mod`, `config`, `wire`, `reload`, `quiescence_policy`,
  `quiescence_probe`, `tests`), lifecycle state machine (`src/manager/`: 12
  modules), storage contract identity, source-bound engine preparation and
  known-good retention/rollback deployment (`src/toml_lite.rs`,
  `src/native_engine.rs`, `src/certification.rs`, `src/runtime_binaries.rs`),
  log retention (`src/log_retention.rs`), lead audit (`src/lead_audit.rs`),
  process-owner exit records (`src/process_owner.rs`), and execution-plan drift
  checks (`src/execution_plan.rs`) all run natively in Rust. Only external
  frontend preparation (`tofu ctl prepare-frontend`) and resident host children
  (`src/resident.rs`) remain subprocess boundaries.
- `runtime_binaries.rs` prepares one committed runtime generation for every
  long-lived native process (`tofu-server`, `tofu-engine`, `tofu-sql-authority`)
  and hands its exact paths/digests to the resident plans. A published release
  is reused only when its manifest names the committed revision; otherwise a
  source restart rebuilds all components from that revision. Never restore a
  server-only build path.
- `resident.rs` starts native storage and independent execution children.
  It preserves the selected storage connection and recognizes old process
  records for draining. `TOFU_CORE_RS_BIN` overrides native execution discovery.
  Clean shutdown joins the process and waits for inherited lease references
  within the caller's drain deadline before retiring the record.
- Reload image selection (`src/http/reload.rs`, `http::select_reload_candidate`) is the one place
  that decides which `tofu-manager` image this process may `execve`. A
  `target/debug` candidate is never selectable unless the SERVING process is
  itself a dev host (`SelfImage` says debug build or debug path class) AND the
  operator set `TOFU_ALLOW_DEV_RELOAD=1`; unset refuses, and a serving release
  host refuses even when it is set. A requested generation no selectable
  candidate reports is refused by name
  (`reload-refused: no published candidate for generation <id>`), never
  satisfied with the first candidate on the ladder. The reply carries the
  refusal on `POST /reload` (409) and on `/health` `reload.lastRefusal` /
  `/status` `supervisorReload`, so a prover can see it without reading logs.
- Probing a candidate EXECUTES it (`http::probe_source_fingerprint`), so the
  answer is three-valued (`CandidateProbe`): reported this generation, reported
  another one (or no executable file at that rung), or unprobed. Only a probed
  non-match may count towards an absence: `ReloadRefusal::is_absence()` is the
  single predicate the `200` `reloading:false` no-op may rest on, and a
  `kind=unprobed` refusal names the path and the failure (`execve` refused —
  e.g. `ETXTBSY` while a publisher still holds the file open — a non-zero exit,
  or an answer that is not a generation). Never re-derive a fingerprint with a
  two-valued helper: `Option<String>` is how one failed measurement became "no
  candidate" and then "nothing to do".
- Every live reload names its requester (`src/reload_request.rs`). The requester
  is a CLOSED set on `POST /reload`: `requestedBy` is `api` (an explicit HTTP
  client — `tofu ctl reload`, `scripts/manager_activation.sh`), `ctl_ensure`
  (`ensure_manager_ready`: the implicit convergence an incidental `tofu`
  command performs), `supervisor_watch` or `drain` (reserved: no producer —
  there is no file watcher or watch loop in this process, and a drain-triggered
  restart restarts the WORKER under `POST /restart`), or `unknown`
  (absent/invalid/prose). The free-text `source` stays for provenance and never
  decides attribution. Before the exec the request is journaled to private
  `data/manager-reload-journal.json` (bounded history, 0600) with `requestId`,
  `candidate`+`candidateSha256`, `candidateMtimeMs`/`candidateAgeS` (how old
  the promoted bytes were) and `prevPath`/`prevSha`. `Server::new` reads it
  back, so `/health` and `/status` `reload.lastRequest` name the reload that
  CREATED the running image — a reload re-execs in place, so in-memory state
  cannot survive it. `reload.lastRequest` is `null` only when no reload was
  ever recorded; a reload nobody named reads `requestedBy: "unknown"`, never
  absent. That absence is the shape measured on 2026-12-13 22:16:03, when
  pid 3683 re-exec'd onto a release build written 25.8s earlier and `/health`
  answered `lastRefusal: null`. `reload_request::recorded(<source_root>)` is
  the receipt's reader for the journal.
- A plain build cannot promote bytes by itself: nothing watches the candidate
  paths (the accept loop polls the listener and the ownership sentinel only),
  so the sole producer of a live reload is `POST /reload`, and every in-repo
  poster is a `tofu` command or `scripts/manager_activation.sh`. What CAN
  promote a fresh build is an incidental `tofu` command whose
  `ensure_manager_ready` finds the serving generation behind the checkout's —
  hence `ctl_ensure` in the closed set, its requestId, its journal entry and
  the line it prints on the operator's terminal. Never reintroduce an
  unattributed promotion path.
- Threads: never size anything from the host; requests get a thread each.
  `resource_policy.rs` never reads CPU count; only evict-only `retention`
  defaults in `personal` mode consult memory and disk observations.
- Win32 kernel/process/fs/net/console/time primitives live in decomposed
  submodules under `src/win32/` (`mod`, `process`, `fs`, `net`, `console`,
  `time`); desktop windowing/DWM/dialog/URL-protocol chrome lives separately
  in `packages/tofu-desktop-shell/`.
- Worker leases (`src/manager/readiness_and_leases.rs`) and checkout ownership
  (`src/ownership.rs`, watching the native manager manifest) follow the exact
  lease and ownership contracts; kernel faults (`EDQUOT`, `TCP_NODELAY`) are
  verified with `parity_shim.c` (`LD_PRELOAD`).
- Verify with `cargo fmt -p tofu-manager -- --check`,
  `cargo clippy --locked --offline -p tofu-manager --all-targets -- -D warnings`,
  and `cargo test --locked --offline -p tofu-manager`.
