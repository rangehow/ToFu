> **Python retirement (2026-12-04).** Every tracked `.py`/`.pyi`/`.pyc`
> file and the Python test/build tooling were removed. The production server,
> manager, storage authority and execution host are Rust binaries. Commands
> below that call `python3`, `pytest`, `lane.py`, `git_land.py`,
> `debug/inspect_conversation.py` or `make test` with Python selection are
> historical; use `cargo test`, `cargo run`, `make` (Rust-only) and ordinary
> Git worktrees. Do not reintroduce a Python backend or Python test oracle.
> Use `tofu-land preview-landing --branch <branch>` to diagnose blockers.
> Use `tofu-project-cli land <branch> --into <checkout>` for native publication
> and `tofu-project-cli recover-landing` to resume an interrupted publication.
> A task that must land is complete when its verified source commit is in the
> destination branch. Confirm with `git merge-base --is-ancestor <source> <target>`.
> Keep ownership while a submission is pending. Follow the [native landing
> workflow](docs/modules/project_integration.md#landing-worktree-branches) to
> resolve conflicts and retry. Report a concrete blocker if publication requires
> owner action.

# Repository guidance

This file is the single source of repository-wide rules for every coding agent;
read it completely before changing code. Keep task quality as the primary
objective, then minimize model turns and raw context growth without weakening
verification.

- A platform Worker, or any task bound to its own task worktree (its start
  directory), works and commits there and saves with `integration_checkpoint`:
  workspace isolation refuses its writes to every other checkout, a lane
  included, and `scripts/lane.py` new/restore/use/save refuse inside it. Before
  editing, and again before saving, it merges the shared checkout's branch into
  that worktree when `git merge-base --is-ancestor <branch> HEAD` fails. The
  lane and `git_land.py` workflow below serves agents working in the shared
  checkout; `python3 scripts/lane.py remove <branch>` deletes a lane created by
  mistake that holds no work.
- Use isolated worktrees for sustained changes in a shared checkout. Never
  reset, clean, or replace the shared tree to prepare a task. When other
  (uncommitted or in-flight) work exists in the workspace, NEVER run
  workspace-destroying commands such as `git checkout --`, `git checkout
  <branch>`, `git switch`, `git restore`, `git stash`, `git reset --hard`,
  or `git clean`: they can silently discard concurrent edits. Create each worktree
  with `python3 scripts/lane.py new <branch>`: it creates the
  branch on a fast local disk, recycles a landed lane's checkout, and binds
  this conversation's project tools to the lane. Relative paths, the default
  search/find root and `run_command`'s start directory resolve there from the
  next tool call on; the shared checkout stays a read-only extra root, so an
  explicit absolute canonical path is mapped to the lane (use `ToFu:path` to
  read the shared copy). `python3 scripts/lane.py release` returns to the shared
  checkout, `lane.py use <branch>` binds an existing lane, and `lane.py status`
  shows the binding. A landing and every `lane.py new` sweep lanes whose branch
  is already on trunk: a clean checkout is recycled and its branch deleted;
  unmerged commits keep their checkout and are reported; unmerged working-tree
  bytes are saved at `refs/tofu/lanes/<branch>` and the checkout is kept for
  its writer (only `lane.py cleanup --force` recycles it after the save).
  `lane.py list` shows saved work and `python3 scripts/lane.py restore
  <branch>` recovers it. `lane.py cleanup` runs the sweep explicitly; the
  current checkout and a lane bound to a conversation are not swept
  automatically, so an active writer is never yanked. After every task round
  that wrote in a lane, its working tree is committed to the lane branch and
  the shared branch is merged forward; a sync conflict leaves the checkpoint
  and appears as a next-round `[Trunk sync]` advisory.
  Commits made in an isolated worktree
  never reach the current branch by themselves: the
  executing agent (the model — never the human user) must land them itself,
  immediately once the worktree work is finished and verified, not later and
  never as a hand-off: run `python3 scripts/git_land.py <branch>` from the
  shared checkout. Unlike `git merge`, it does not refuse when other writers
  have uncommitted edits in the same files; it carries those edits forward
  with a three-way merge, recycles a lane's clean checkout for the next lane
  and deletes the branch. It also sweeps every other lane whose branch is
  already on trunk (see the lane lifecycle above). Known generated outputs are rebuilt from merged
  sources; uncommitted sources and their outputs stay uncommitted. Do not
  reset generated files to unblock it. If it refuses, nothing was changed;
  follow its printed instruction (merge the current branch into the worktree
  branch to resolve a real conflict, or rerun after another writer's
  overlapping lines are committed). Landing uses fast in-memory ORT merge +
  sub-second structural checks + atomic delta publication (`protected_step` is
  held only during ~50ms publication, never during test runs; owner decision
  2026-11-30). Merged-result verification runs asynchronously in the
  Rust-backed Green Spine (`packages/tofu-workspace` `tofu-land`,
  `refs/tofu/verified`, inspectable via `python3 scripts/lane.py green`): it
  batches landed commits, CAS-advances `refs/tofu/verified` when green, and on
  a reproduced regression bisects in O(log N) over failing nodeids,
  auto-reverts only the culprit merge (`mainline=1`) while keeping siblings and
  live uncommitted edits intact, creates `repair/<branch>-<sha>`, and
  dispatches one repair Turn to the culprit's owner. Pass `--verify` only when
  explicitly requesting synchronous pre-publication verification. A retriable
  refusal — branch or generated-output conflict, overlapping uncommitted
  checkout bytes, index lock, or operation in progress — is recorded by the
  durable merge queue: the command prints `Queued ...` and exits 0. The queue
  retries when the branch or shared branch moves and sends the lane's
  conversation one automatic repair Turn with the printed steps. A permanent
  refusal changes nothing and exits 1.
  A `[Concurrent change]` notice means another conversation's unlanded work
  or a landing touches your files: read their change (the notice prints the
  command) and merge the current branch before verifying. A task is not
  complete once its verified source commit is in the destination branch.
  A queued or blocked submission still needs follow-through. Record the merge
  commit's first parent as the pre-integration backup in the final answer.
- Start unfamiliar work with one bounded discovery batch over the owning
  modules, contracts, tests, and current changes: use `rg`/`rg --files` and
  targeted ranges instead of repeatedly reading one file at a time. Do not
  dump the whole dirty worktree, full diffs, generated bundles, or large logs.
  On this host's FUSE mount, prefer `git ls-files` and `git grep` over `find`/
  `grep -r`: deep `find` walks intermittently return empty.
- Worktree environment: symlink `node_modules` from the shared checkout (it is
  gitignored); never run `npm install` in a worktree or under `data/`, which
  re-resolves the shared tree. Run Python tests with the project
  `.venv/bin/python3` explicitly whenever another environment (e.g. conda for
  `node`) is on `PATH`; its `python3` makes results invalid evidence. A task
  worktree's `.venv` is a bridge that resolves the shared checkout's packages;
  when `make test` reports missing declared `test` dependencies, run
  `make test-deps` (installs the `pyproject.toml` `test` extra into the shared
  environment), never an ad-hoc `pip install`. The
  command environment exports `PYTHONPATH=<shared checkout>`, so in a worktree
  a `/tmp` probe (or any script that does not put the worktree first on
  `sys.path`) imports the shared `lib`: prefix `PYTHONPATH=$PWD` and print
  `lib.__file__` before trusting the result. Put command scratch under
  `$TMPDIR` (`mktemp -d`), never at a fixed `/tmp/<name>` or beside the
  checkout: in a task checkout `$TMPDIR` is that checkout's own scratch,
  removed when its assignment is delivered or discarded. Under
  heavy host load, fixed test deadlines (test bundling, bundle canary) can
  expire: rerun those failures serially before attributing them to a change.
- Run Rust Cargo build/test/check/clippy locally in the owning crate. Owner
  decision 2026-11-27: “我们Rust不要采用远端构建了，以后就本地构建就好了。”
  This supersedes the old Hope/DolphinFS requirement and remote rerun rule.
  Follow `docs/RUST_BUILDS.md` for offline verification, the legacy entry's
  explicit refusals, and the still-pending source-bound post-build oracles.
  Do not delete another user's targets or caches, and do not treat a local
  test as deployment or provenance certification.
- New backend runtime code is Rust. Owner decision 2026-11-30: “I want all
  backend code added from now on to be Rust rather than Python.” Author each new
  backend owner, module, service, route surface, or durable-state authority in
  the existing Cargo workspace, through the phase that owns it. Do not add a new
  Python backend module or a second implementation/state authority for an
  existing owner. Python remains allowed for behavioral oracles, tests, fixtures
  and generators that verify or derive a Rust path, build/release and `debug/`
  inspection tooling, and thin glue at an already-declared boundary; name any
  exception in the change. `docs/MONOREPO.md` owns the decision;
  `docs/RUST_REWRITE_EVIDENCE.md` owns the phased parity gates. A big-bang
  rewrite stays rejected.
- Use `docs/README.md` as the first-hop map to the owning module and contract;
  `docs/catalog.json` is the machine-readable documentation inventory. Change
  the authority first, then derive generated clients and bundles. Edit
  retained browser code in `frontend/src/runtime/sections/`, never the
  generated `app-runtime.js`. Edit styles in
  `frontend/src/styles/{application,settings}/`, never generated files under
  `static/`.
- Repo-root local trees that are untracked on purpose (gitignored): `promo/`
  (marketing HTML/PNGs) and `codex/` (a local vendored Codex CLI checkout used
  for comparison/evaluation). Neither is a runtime dependency of tracked code:
  `packages/tofu-agent-runtime/` spawns a `codex` binary and scans
  `.codex/skills` by name only. Do not track or delete these trees.
- Generated Rust modules follow the package-local `generated_*.rs` (or
  `*_generated.rs` where the name predates the convention) prefix, never loose
  hand-mixed names in a crate root.
- Batch independent read-only inspections with the live tools' documented
  batching or parallel-call interface. Tool schemas, not repository examples,
  define the available names, arguments, and execution semantics. Return only
  evidence needed for the next judgment.
- Background long commands with `run_command(background=true)` when useful.
  The receipt and the tool description say whether the completion reaches you
  automatically: only a task that owns its conversation turn is woken with it.
  A swarm worker or other delegated run collects its handle with `poll` before
  it finishes; a leaf worker's `poll` and `kill` reach only the `bg_*` commands
  it started. A headless API request runs every command in the foreground. Use
  `poll` with a bounded wait only when no useful work remains. Never busy-poll
  or infer success from an absent session. Keep user progress updates within
  60 seconds.
- Add or update the smallest executable specification for the behavior, then
  use a test ladder: smallest relevant tests first, then neighboring contracts,
  then broad gates once the worktree is stable. Do not rerun an unchanged suite.
  Default Python development checks use `make test TESTS="tests/<owner>/..."`
  (or `.venv/bin/python3 scripts/verify.py run <paths>`); bare `make test` selects current changes
  and `make test-plan` explains them. Use direct pytest for case-level debugging
  or specialized markers; domain, coverage and release gates remain required.
  In a clean, committed lane, run final test files through
  `python3 -m lib.project_mod.landing_verification record <test files>` from
  that lane; it checks the committed revision and records the runs, so later
  verification of unchanged inputs reuses them.
  With concurrent writers, report that a full-suite result is a moving target.
- Update the owning current-state document with the change; delete superseded
  plans instead of leaving an archive beside authoritative documentation.
- Batch mechanical edits, but inspect and test semantic boundaries separately.
  Preserve fault injection, rollback, authority, and user-visible error behavior.
- Before finishing a tool-heavy task, run
  `python3 audit_codex_session.py <rollout.jsonl>` when a session path is
  available. Treat fewer calls as a win only when the same correctness checks
  and required evidence still pass.

# High-value entry points

- Server composition: `packages/tofu-server/`
- HTTP/SSE/WS front door: `packages/tofu-front-rs/host/`
- Resident task execution: `packages/tofu-execution-host/`
- Agent execution core: `packages/tofu-core-rs/`
- Conversation protocol: `contracts/conversation_sync_v3.yaml`
- API and event contracts: `docs/contracts/API_CONTRACT.md`,
  `docs/contracts/EVENTS.md`
- Durable state: `packages/tofu-db/` (native TofuDB) and
  `packages/tofu-sql-authority/` (SQL sidecar)
- Lifecycle manager and operator CLI: `packages/tofu-manager/` and
  `packages/tofu-cli/`
- Browser source: `frontend/src/`
- Architecture: `docs/ARCHITECTURE.md`

# Registering models

- Adding or changing a model must follow `docs/MODEL_REGISTRATION.md` and the
  shared `packages/tofu-model-routing/` admission boundary. Use maintained
  exact catalog rules first; if facts are missing, search official creator and
  provider documentation and submit evidence, release date, prices/units,
  context, capabilities, and explicit reasoning support/efforts/default/off
  behavior. If evidence is unavailable, report the gap; never invent values
  or bypass admission by writing runtime storage. Incomplete facts may be saved
  only as a non-callable draft through the shared admission boundary.

# Debugging with a conversation ID

When the user pastes a conversation ID (e.g. `mt18xr3wfs0rbq`, copied via the
sidebar copy-ID button / any `data-conv-id` attribute), the FIRST step is:

    tofu inspect-conversation <conv_id>

Do NOT hand-query sqlite or guess table names. The command is read-only and
reports in one pass the stores referencing the ID, full metadata, the
transcript (projected exactly like the server renders it), compaction
summaries/receipts, and matching log lines. Run
`tofu inspect-conversation --help` for its diagnostic limits and flags.

Storage has one selected authority: native TofuDB or the SQL Sidecar;
`TOFU_STORAGE_MODE` is retired. Preserve the configured native backend; never
switch stores to work around a failure. With no source flags the inspector
follows the configured backend: for SQLite it resolves the live fastpath; for
TofuDB it auto-discovers the running application's loopback API (configured
`PORT`, default 15000) and reads through the v4 conversation endpoints. Use
`--db` only for an explicitly verified offline SQLite override, `--api-url` to
target a different application. Backend selection and diagnostic limits live
in `docs/STORAGE.md`.

Runtime facts that shortcut diagnosis:

- Tasks run in two processes: the API host (`tofu-server`) and the resident
  execution host (`tofu-execution-host`). Process-local state
  (steers, background-command registries, idle checks, swarm sessions) does
  not cross them; an API route that must reach it uses the private execution
  control (`lib/tasks_pkg/command_control_runtime.py`). Locate a task's
  process (`py-spy dump --nonblocking <pid>`) and read both processes' logs
  before blaming a tool. Search logs with `rg -a`.
- Logs name a shell command by `cmd_bytes`/`cmd_sha256` and its `conv=`/
  `call=` ids, never its text (docs/LOGGING.md, "Commands are logged by
  identity"): grep the call id, and read the text in the transcript
  (`tofu inspect-conversation --tools` prints each round's `call=`).
- Restart and lifecycle outcomes are recorded only in
  `logs/server-manager.log`; a browser-initiated restart cannot report them.
- A merged fix is live only after the owning process restarts; storage also
  needs a matching engine build (`serverctl_pkg.native_engine.source_fingerprint`).
  Compare the running build with the merged source before concluding a fix
  failed.

- A project's persistent toolchains (TeX Live, a Python/conda env, a CLI) live in
  its root `tofu.toolchains.json`: location on persistent storage (never `/tmp`),
  PATH entries, variables and the install recipe. Every `run_command` of that
  project and every Worker gets them automatically; never source an `env.sh` or
  install tools per task. See `docs/PROJECT_TOOLCHAINS.md`. A lead delegates work
  whose defects a self-check misses (papers, data, claims, references) with
  `delegate_project_work`'s `review`: independent reviewer Workers re-audit until
  every role passes or reports an impasse, and the lead only polls the returned
  review_loop_id. See `docs/PROJECT_COORDINATION.md`, "Review loops".

# Tool and harness quality

The harness — model-facing tools, the scripts under `debug/` and `scripts/`, MCP
servers, tool schemas and descriptions, and this guidance — is part of the
product, not a fixed backdrop. A defect you hit while doing a task is evidence
about that harness, and fixing it is part of the job. Same principle as
`docs/AGENT_CAPABILITY_GUIDE.md`: fix the chassis, not the caller.

- Track incidental findings while you work: tool, exact invocation, expected vs
  observed, and whether the task result was affected. Never silently route
  around a defect — name the workaround and its residual risk in the final
  answer.
- Reproduce it without the task's context before blaming the tool. Misuse, a
  stale assumption, or a documented limitation is not a defect; say which it
  was and continue.
- Fix it before finishing the task when the defect can corrupt a task result,
  or when the fix is local, testable in the existing ladder, and changes no
  public contract or schema. Add the failing specification first, keep the
  harness fix as its own commit, and state the fix plus its verification in the
  final answer.
- Fix the mechanism, not only the instance: the missing validation, vague
  error, misleading tool description, or absent guardrail that allowed the
  defect to happen.
- Never encode a workaround as the contract: no caller-side fallback for a tool
  that should be fixed, no test asserting the buggy behavior, no document
  sentence that makes the defect the intended API.
- Report instead of fixing when the change crosses an authority or contract,
  spans owners, or would displace the user's task. Give the finding, the
  smallest proposed fix, and what you did not verify.
- The task stays primary. Do not turn a delivery into a harness project, do not
  "optimize" tools you merely found inelegant, and stop when a fix outgrows the
  small-local rule above. A defect reported once and hit again is no longer
  report-only: record it as a project memory and fix it or escalate with a
  concrete proposal.

# Design principles (standing constraints)

Five long-term product constraints govern every change in this repo.

1. **Single-user performance now, enterprise multi-user later.** Do not build
   multi-tenancy features yet, but never hardcode single-user assumptions into
   core logic. Preserve evolution seams:
   - Data access goes through a repository/ownership layer; user/tenant
     identity is an explicit parameter, not a module-level global.
   - Authn/authz decisions belong at one middleware boundary, default deny.
   - Storage stays swappable (TofuDB / SQLite / Postgres); no SQL dialect or filesystem
     path assumptions leak outside the storage layer.
   - Request handlers stay stateless; session state lives in declared stores
     with explicit lifecycles.
   - Any new "there is exactly one user" shortcut is architecture debt: avoid
     it, or flag it explicitly in the change with a TODO(enterprise) marker.

2. **Code is written for language models to read, not humans.**
   - Explicit over implicit: self-describing names, no magic, no hidden
     conventions; module boundaries stay sharp.
   - Single source of truth: contracts and schemas are defined once and are
     machine-readable (docs/contracts/API_CONTRACT.md, docs/contracts/EVENTS.md); everything else
     is derived or generated.
   - Discoverability: stable directory semantics; each module header states
     its responsibility, entry points, and dependencies so a model can locate
     the right context in one hop.
   - Decisions leave traces: record the "why" in the owning authority doc
     under `docs/`; completed work lives in Git history (see `docs/README.md`).
     A non-trivial decision names its Problem, Decision, and Alternatives
     considered; a record with no defeated alternative invites re-litigation.
     Tests serve as executable specifications.
   - Lifecycle, concurrency, subprocess, and teardown work follows
     `docs/DEFENSIVE_PATTERNS.md`.
   - Small, verifiable increments following the test ladder above.
   - All Tofu-owned outbound networking uses the shared network authority
     (`docs/NETWORK.md`). New subscriptions, SDK clients and integrations
     inherit its proxy/bypass, route-health and recovery policy; never add
     another domain-local route selector or blind request retry loop.

3. **Hardware never limits work.** Owner decision 2026-10-24; a fixed policy,
   not a tuning opportunity (`docs/RESOURCE_CONTROL.md`, "Hardware never
   limits work"). CPU count, affinity/cgroup CPU quota, memory capacity or
   headroom, process RSS and cgroup pressure never size, cap, queue, refuse,
   shrink, recycle or kill user work. Do not reintroduce probe-derived worker
   or task ceilings, memory-headroom or RSS refusals, worker recycling,
   memory-driven capacity shrinking, per-profile worker formulas, or "server
   busy / at capacity" errors for local capacity, however well-intentioned.
   - Every launch setting declares a class in
     `contracts/resource_policy_v1.json`: `unlimited` (admission, concurrency
     and fan-out; always `runtime_guards.UNLIMITED`); `fixed` (idle-reuse
     hints of demand-driven pools, retry budgets, deadlines), a
     hardware-independent constant; only evict-only `retention` (caches, TTLs,
     logs, replay windows, disk budgets) may follow the launch probe.
   - Executors start every accepted job. Memory exhaustion is left to the
     operating system; best-effort cache relief never blocks work.
   - Durable user state is distinct from reconstructible transport/cache data;
     reclaim the latter, never weaken durability or silently delete the former.
   - Heavy optional capabilities load lazily or run behind a worker boundary
     so they never tax startup or idle.
   - A change that affects persistent growth or retention includes a
     measurement and updates the owning operations contract.
   - `tests/meta/test_hardware_never_limits_work.py` is the executable form of
     this rule. Changing it requires a new explicit owner decision recorded in
     the authority doc, never an agent's judgment.

4. **Find commonality before adding machinery.** Chat, Goal and
   specialized deliverables reuse the existing invocation, coordination, Turn
   projection and rendering owners. Modes vary prompts, capabilities, actor
   policy and graph paths, not model/tool loops or presentation state machines.
   Inspect the common owner first; extend it with explicit policy ports where
   needed, and remove redundant paths with behavioral parity tests. Synthetic
   users never inherit human authorization, except through the owner's
   audited, revocable, standing delegation (owner decision 2026-11-06;
   standing form 2026-11-25: the leads act, never speak, for the owner;
   `docs/ROUTER.md` R9), and domain-specific verification,
   learning and durable settlement remain explicit rather than flattened away.

5. **Optimizations add no tuning hyperparameters.** Owner decision
   2026-10-28. An optimization wins by doing less or smarter work: a better
   algorithm or data structure, batching, exact caching with explicit
   invalidation, lazy loading, or deleting redundant paths. It never adds a
   knob that constrains what the product does or how well it does it: no
   magic thresholds, caps, quotas, top-k or result counts, truncation sizes,
   sampling rates, heuristic cutoffs, batch/window/debounce intervals, extra
   timeouts or retry counts, and no new env var, setting or feature flag
   introduced to tune, gate or "safely" limit the change.
   - A constant is acceptable only when something outside the optimization
     defines it: an external protocol, provider or API limit, or a
     correctness/liveness contract (deadline, retry budget) recorded in its
     owning contract. Define it once, named after that source.
   - If the gain exists only at a tuned value, it is not an optimization:
     find the structural fix or leave the code unchanged.
   - Removing an existing arbitrary knob is itself a valid optimization.

Keep this file short and stable; detailed rationale and audit results live in
docs/ (see docs/ENTERPRISE_EVOLUTION.md).

# Directory guidance

- A nested `AGENTS.md` augments this file for its subtree; the closest file is
  the operational map for that code. Do not repeat root-level invariants in
  child files.
- Add or revise a child guide when a directory gains a distinct owner,
  source-of-truth, generated boundary, or verification path. Keep durable
  product behavior in the referenced contract or domain document, not here.
- The canonical filename is uppercase `AGENTS.md`; do not add per-agent copies
  such as `CLAUDE.md`.
- Generated, vendored, runtime, and user-data trees do not receive local
  guidance. In particular, do not add guides under `static/`, `dist/`,
  `build/`, `uploads/`, `data/`, `logs/`, dependency caches, `.tofu*`, or
  evaluation workdirs; edit and document their source owner instead.
