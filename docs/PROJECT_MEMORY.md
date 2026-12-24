# Portable Repo-Native Project Memory

Schema authority: [`contracts/project_memory_v1.schema.json`](../contracts/project_memory_v1.schema.json).
Pure-Rust domain owner: `packages/tofu-memory/src/project_memory/mod.rs` (with `compaction.rs` and `portable.rs`).

## Problem, decision, and alternatives

**Problem:** Project Coordinator conversations run for months and accumulate architectural decisions, rejected alternatives, domain rules, and operational lessons inside session-scoped context ledgers (`EpisodeBlock` / `EraBlock` / `RuleBoard`) and local database namespaces (`owner_memory_v1` without per-project isolation). Moving Tofu to another server, starting a fresh Coordinator session, switching models, or collaborating with external agents (Claude Code, Codex, OpenCode, Cursor, Antigravity) loses that memory because native backups couple host credentials/paths and external agents cannot read TofuDB binaries. Meanwhile, deleting or editing distilled memories lacked tombstones and owner protection, risking ghost resurrection during compaction or sync.

**Decision:** Invert authority for project-scoped memory so the project workspace's open Markdown tree `.tofu/memory/` is the **single write authority**, while TofuDB (`tofu-harness-index`) serves as a rebuildable hybrid BM25+HNSW retrieval projection scoped strictly by `project_uid`:

```text
<project_root>/
├── AGENTS.md                  # Optional 1-hop pointer to .tofu/memory/INDEX.md & STATE.md
└── .tofu/memory/
    ├── manifest.json          # Host-independent project_uid, revision, content_digest, sync watermarks
    ├── INDEX.md               # Deterministically generated 1-hop directory (never hand-edited)
    ├── STATE.md               # Structured live handoff state (objective, focus, open threads, blockers, compaction snapshot)
    ├── RULES.md               # Durable project-wide rules synced with Coordinator RuleBoard
    ├── tombstones.json        # Content-free deletion & resurrection guards (id + source_fingerprints)
    ├── decisions/*.md         # Architectural & product ADRs (what + why + rejected alternatives)
    ├── lessons/*.md           # Verified operational lessons and pitfalls
    ├── context/*.md           # Domain mental models, module boundaries, terminology
    ├── digests/*.md           # Era / milestone rollups distilled from online compaction
    └── .trash/*.md            # Soft-deleted items retained for one-click restore until purged
```

**Alternatives rejected:**
- Keeping `owner_memory_v1` in TofuDB as authority with one-way import from disk (changes never write back to the repo, external edits are ignored, and server migration loses project memory).
- Exporting raw database backups (couples OAuth credentials, host paths, and unrelated projects).
- Running a second LLM extraction pass on every turn (redundant cost when online compaction already seals structured `EpisodeBlock` and `EraBlock` payloads).
- Hard-deleting files without tombstones (online compaction backfill or bundle import resurrects memories the owner deleted).

## Lifecycle, update, delete, and owner protection

1. **Optimistic concurrency (Revision CAS):** Every card carries `revision >= 1` and `content_sha256`; mutations accept `expected_revision` and fail closed on stale revisions (`Conflict`).
2. **Explicit lifecycle states:** `active`, `superseded` (keeps audit trail with `superseded_by` and `invalidated_at`; excluded from active search by default), `disproved` (explicitly refuted), and `deleted`.
3. **Soft-delete + Tombstone + Restore + Hard Purge:**
   - Default `delete` moves the file to `.tofu/memory/.trash/<id>.md` and records `{id, source_fingerprints, deleted_by, deleted_at, reason, purged: false}` in `tombstones.json`.
   - Active folders and `INDEX.md` stay completely clean for humans and external agents, while `restore` brings the exact card back.
   - `tombstones.json` prevents online compaction, legacy backfill, and older bundle imports from resurrecting deleted items.
   - `purge` permanently erases `.trash/<id>.md` bytes while preserving the content-free tombstone (unless `forget_tombstone=true` is explicitly supplied by the owner).
4. **Owner protection:** Items or rules with `owner_locked: true` (or `trust: "owner-stated"` or `deleted_by: "owner"`) cannot be overwritten, deleted, or resurrected by automated agents or compaction; agents must propose a new item or ask the owner.
5. **Fail-closed secret gate:** All writes pass through `tofu_memory::redact::secret_findings` before touching disk. Any credential or token shape is refused.
6. **Code-anchor staleness & Git blob OID revalidation:** `related_paths` (always repo-relative), SHA-256 digests, and exact pure-Rust Git blob OIDs (`git_blob:<40-hex>` on `repo_file` anchors) are evaluated via `ProjectMemoryStore::check_item_staleness()` / `check_items_staleness()` / `check_items_staleness_source_only()` / `revalidate_anchors()` / `maintain_and_revalidate()`, sharing one canonical-root resolution, ancestor symlink check, and process-wide exact `(dev, ino, len, mtime, ctime)` racy-git-safe digest cache (never hashing unchanged files repeatedly). On Turn startup, `memory_index.rs` caches parsed `.tofu/memory/<kind>/*.md` cards incrementally per card `FileStamp` (ignoring non-memory repo edits), ranks candidates via BM25/hybrid search first, and hydrates `stale_anchors` lazily via `check_items_staleness_source_only()` only on the final top-K matched hits (skipping non-source build/log/runtime artifact paths via the shared `is_non_source_artifact_path` classifier so legacy artifact anchors never block Turn startup). Drifted non-owner-locked `inferred` cards receive `stale_anchor:` markers during revalidation and clear automatically if restored while leaving `owner_locked` cards strictly untouched.
7. **Zero-KV-cache-break skill auto-activation & structural card boundaries:** `packages/tofu-core-rs/src/engine/memory_index.rs` indexes enabled skills (`name`, `description`, `triggers`/`keywords`, `paths`/`globs`) inside an exact `FileStamp`-invalidated `tofu_harness_index::HybridIndex` and expands matching skills into **Layer-4 `<system_turn_context>`** without requiring manual `$skill-id`, keeping Layers 1–3 100% byte-strict for KV-cache prefix reuse. Complete-card and complete-section structural boundaries with explicit `read_file` overflow pointers (`.tofu/memory/<kind>/<id>.md` / `SKILL.md`) replace mid-sentence character clipping.
8. **Autonomous post-turn / post-compaction lesson distillation & 3× graduation drafts:** `packages/tofu-core-rs/src/engine/memory_distill.rs` deterministically extracts high-signal procedural lessons (build/test/lint error→fix tool sequences, explicit human user corrections excluding synthetic harness notices such as `[SYSTEM:...]`, `[Worker ...]`, `[Mid-reply ...]`, and newly discovered verified build/test commands) with zero extra LLM calls, excludes non-source build/runtime/log/worktree paths (`target/`, `logs/`, `data/`, `.tofu/`, `node_modules/`, `dist/`, `build/`, `uploads/`, `static/vite/`) and compacted ledger stub artifacts (`[L1 ArgStub:`, `_l1_omitted_bytes`, `_recall_hint`, `recall_span(seq_start=`) from crystallization and code anchoring, consolidates them through `consolidate_memory_write` into `review_state: "pending"` cards anchored to `related_paths` + Git blob OIDs, and materializes reviewable `.tofu/memory/graduations/<id>/{SKILL.md,AGENTS_SNIPPET.md}` drafts once a lesson reaches `recurrence_count >= 3` (`enabled: false`, `draft: true`). Standalone `CodingWithSearch` and `Full` profiles enable `.tofu/memory/` + skills automatically while keeping `MinimalCoding` 100% hermetic.

## Online compaction and live Coordinator integration

- **Real-time online compaction hook (`packages/tofu-core-rs/src/engine/ledger_runtime.rs`):** When `ResidentCompactionWorker` commits `turn.compaction.seal_episode` or `turn.compaction.seal_era` for a Coordinator session (`ProjectCoordinatorL1`, `AttendedCoordinator`, `GlobalRouterL0`), it deterministically crystallizes `pinned_decisions` + `rejected_alternatives` into `decisions/` (`trust: "inferred"`, `review_state: "pending"`), `EraBlock` summaries into `digests/`, and `unresolved_threads` into `STATE.md`'s `compaction_snapshot` section — with zero extra LLM calls, idempotent `source_fingerprint` deduplication, ledger-stub contamination filtering, and full tombstone/owner-lock enforcement.
- **Bidirectional `rule_board` sync:** Coordinator `rule_board` mutations mirror into `.tofu/memory/RULES.md` (refusing to overwrite/remove `owner_locked` rules), and new Coordinator sessions seed their initial context and `RuleBoard` from `.tofu/memory/RULES.md`.
- **Online Lead backfill:** `turn.compaction.load_slice(kind="archive_snapshot")` reads an already-running Coordinator's existing `RuleBoard`, sealed `EpisodeBlock`s, and `EraBlock`s in one read-only query. Both automatic first-turn bootstrap (bounded, fail-soft) and explicit `sync` (via Lead tool, HTTP API, UI button, or CLI) populate `.tofu/memory/` for already-online Leads without resetting their conversation.
- **Authority-gated, KV-cache-friendly injection (2026-12-23):** **Problem:** injecting the full on-disk `.tofu/memory/INDEX.md` verbatim into Layer 1 dumped hundreds of unreviewed `[pending-review]` auto-distilled cards and historical `Digest` rollups (>200 KB / ~75K tokens) onto Round 1 of every conversation, diluting attention and accelerating compaction/rate limits. **Decision:** `build_project_memory_turn1_snapshot` injects clean `RULES.md` entries (excluding ledger-stub-contaminated rules) and `ProjectMemoryStore::render_turn1_index_markdown()`, which gates Layer 1 strictly by semantic authority (`ReviewState::Confirmed` durable `Decision`/`Lesson`/`Context` cards only, zero arbitrary size/count caps), appending a 1-line pointer that omitted `Pending` candidates and `Digest` rollups remain searchable on demand via `project_memory` and Layer-4 hybrid BM25+HNSW recall (`build_turn_tail_injection`), wrapped as untrusted reference data (`docs/ROUTER.md` R9). **Alternatives rejected:** truncating `INDEX.md` with an arbitrary byte or top-K cap (violates Design Principle 5 and drops confirmed durable entries alongside noise).
- **Scoped Coordinator tool:** `project_memory` (`read`, `list`, `record`, `update`, `supersede`, `delete`, `restore`, `state`, `rule`, `sync`) is exposed to Coordinators while keeping them dispatch-only for source code; L2 Workers stay read-only.

## Portability and cross-agent interoperability

- **Git-native server migration:** Clone the repo on the new server and register the project — Tofu detects `.tofu/memory/manifest.json` (`project_uid`), rebuilds the local `tofu-harness-index` projection from disk, and cold-starts the new Coordinator with full `STATE.md` + `RULES.md` + `INDEX.md`.
- **Portable archive bundle (`tofu.project_memory_bundle.v1`):** `tofu project-memory export` / `import` and `/api/v4/project/memory/{export,import}` transfer `.tofu/memory/` as a SHA-256-verified, host-independent, secret-free JSON package with tombstone-aware idempotent merge.
- **External agent interop:**
  - `AGENTS.md` 1-hop link (`tofu project-memory init-agents-link`) lets Claude Code, Codex, Cursor, OpenCode, and Antigravity read `.tofu/memory/` directly with zero Tofu runtime dependency.
  - `tofu-agent-runtime` (`HandoffSummary::from_project_memory_dir`) projects `STATE.md`, `RULES.md`, and `INDEX.md` into Codex / ACP sessions automatically.
  - `tofu project-memory mcp --project <path>` exposes a local stdio MCP server (`memory_search`, `memory_get`, `memory_list`, `memory_state`, `memory_propose`) for external IDE/CLI agents.

## Hybrid search, 3× graduation UI, and digest reminders

- **Hybrid retrieval in Memory modal:** `frontend/src/api/endpoint-registry/memory.ts` exposes `search()` (`GET /api/v4/memory/search`) and `promote()` (`POST /api/v4/memory/{memory_id}/promote`). `frontend/src/features/memory/panel.ts` and `frontend/src/surfaces/memory-dialog/index.ts` execute live server-side BM25+HNSW+RRF search across titles and full bodies (rendering BM25/Vector badges and highlighted snippets), surface `recurrence_count` and `promoted_to` status from `packages/tofu-front-rs/host/src/routes/memory/flat_crud.rs`, add a **Promotable (≥3×)** filter tab, and provide one-click graduation to Skill, Work Rule, or Project Rule.
- **Proactive digest flywheel:** `packages/tofu-front-rs/host/src/project_dispatch_service.rs` (`run_proactive_digest_task`) collects active unpromoted ≥3× memories and feeds them into `packages/tofu-channels-router/src/router/digest.rs` and `packages/tofu-channels-router/src/channels/reporting.rs` (`ProgressDigest::with_memory_graduations`), prompting owners on scheduled digests without repeating unchanged state.

## Verification

```sh
cargo test --locked --offline -p tofu-memory
cargo test --locked --offline -p tofu-db --lib ledger_ops
cargo test --locked --offline -p tofu-core-rs
cargo test --locked --offline -p tofu-front-host
cargo test --locked --offline -p tofu-cli
cargo test --locked --offline -p tofu-agent-runtime
make test-frontend
```
