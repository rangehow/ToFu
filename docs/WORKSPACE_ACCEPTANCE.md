# Workspace acceptance evidence

Problem: a completed task, delivered workspace, or merged candidate did not
identify what had actually been checked. An old successful command could be
mistaken for evidence about a new source revision or changed acceptance rule.
Decision: project the real Git gate's version-bound result alongside execution
and delivery status. Ordinary workspace publication remains independent of
release checks; no test is re-executed merely to construct this projection.

`contracts/workspace_acceptance_v1.schema.json` is the wire authority.
`packages/tofu-project/src/workspace_meta.rs` validates and projects the
persisted evidence. The record
binds the base commit, target commit/tree, workspace checkpoint, checker digest,
time, and two explicit checks: built-in validation and the configured project
command. Command text, output, credentials and local paths do not enter the
public receipt. Version 1 identifies the checker protocol, not a task verdict.

Only successful real checks on the immutable candidate can produce a verified
candidate. Built-in-only checks remain unverified for project acceptance. A
missing, malformed or legacy receipt is unverified. A failed gate is failed.
Changing the checkpoint or configured command makes previous evidence stale;
unreadable current policy cannot produce a verified projection. History remains
attached to its original version. The record says nothing about uncommitted
canonical edits, ignored dependencies, deployment, or correctness beyond the
configured checks. It is not human acceptance or a signature/trust chain.

The validation command runs in the existing private checkout. If it changes
tracked candidate source, even exit zero cannot certify the original candidate.
Console claims never override the observed process exit. Transient preparation,
checker or policy failures retain the ordinary gate failure behavior.

Records live in the existing owner-scoped workspace origin as
`acceptanceRecord`, before candidate publication or explicit adoption proceeds.
A failed evidence write cannot publish an unrecorded verified candidate.
Checkpoint identity is checked by the existing publication owner; replay and
visibility remain with that owner. SQLite and native TofuDB use the same named
storage operation. No second journal, worker, retry loop or approval grant is
introduced. Caller-supplied origin provenance cannot create a structured record.

The native `GET /api/v4/project/integration/status` reads the authenticated
owner's workspace and event records, Git refs, and working-tree evidence for
the same project. The integration center shows the checked revision and both
check outcomes independently of task and workspace state. When a registered
checkout cannot be scanned, the response carries `dirty.scanned: false`.
Registration verifies that the writer is a distinct checkout registered to the
same Git repository. The selected authority reserves the work ID and checkout
ownership together. A repeat of the same registration returns its current
state, including any later checkpoint. Discard parks the existing work item
in storage and preserves its Git and workspace evidence.
The explicit Prune action delegates stale worktree metadata cleanup to Git.
Existing and locked checkouts retain their registrations, and stored workspace
receipts stay available.
Managed creation places the writer under the server's data directory and
records the exact checkout and starting commit before Git materializes it.
A retry can adopt an already materialized checkout with the same intent.
Successful registration retires that intent and leaves storage as the owner
of the work ID and checkout binding.
A checkpoint captures the writer through a private index and pins the result
under the existing work-item ref. The authority compares the whole registered
workspace snapshot before recording the new checkpoint. A definite stale
receipt restores the accepted pin. When an acknowledgement is uncertain, the
pin and ref history keep the Git objects reachable for recovery.
A local SHA-1 fixture measured one 141-byte reflog entry for the initial pin.
Repeating the identical pin added zero bytes. Git's configured reflog expiry
governs retention of the prior pins.

Submit captures the writer's latest content. Submit and Retry enter the exact
checkpoint and a resident `project-integration` job in one storage transaction.
An idempotency key names a submission. A fresh Retry can create a new
generation for a quarantined checkpoint. The worker proves the job's owner,
checkpoint, workspace generation and live lease on every storage transition.
Each project has one active candidate update and the Git repository lease
surrounds preparation, verification and the ref update.

The worker applies the registered base-to-checkpoint changes to the candidate
with Git's three-way merge. A merge conflict, failed project command or absent
required project command quarantines the checkpoint. The project command runs
as a single executable with literal arguments in a private Git checkout. Its
arguments can reference the exact `{base}`, `{target}` and `{workspace}`.
The integration gate has a ten-minute liveness deadline. A passing command that changes tracked candidate
sources also quarantines the checkpoint. Built-in checks cover protected
paths, Git's whitespace and conflict-marker checks, changed JSON syntax and
changed JavaScript syntax when Node.js is available. A semantic code or
configuration delta requires the configured project command.

Submit, Retry and stable promotion use the latest enabled Project Brain
checker definitions for the project. Each checker receives the same verified
Git revision in the private checkout and records a versioned Project Brain
result. A failed checker, a changed tracked source or a change to the enabled
definitions during verification stops publication.

The worker pins the verified Git object and records the exact candidate intent
before updating the ref. An interrupted worker can finish the same intent or
settle the already-applied target from Git ancestry. A changed repository that
cannot prove either condition keeps its pending evidence. After confirmed
settlement, the worker removes the temporary ref. The workspace keeps the
single accepted receipt, with the original checkpoint and verified target.
The same worker transport and lifecycle serve both database authorities.

Reconcile HEAD checks the committed canonical history from a clean checkout.
It advances the candidate through a fast-forward or a verified merge and
reports conflicts before publishing. Stable promotion requires a fast-forward
and explicit acknowledgment when the canonical and candidate histories diverge.
It uses the configured stable command or falls back to the integration
command. Both operations retain the canonical working tree and publish the
exact checked Git target and evidence together in a ref transaction.
Git's configured reflog expiry governs historical ref evidence.

Delivered or merged rows without records remain visibly unverified. Acceptance
is scoped to the recorded candidate; it does not turn working-tree delivery
into a gated operation. Artifact/research/creative acceptance remains with its
own evaluator and is not inferred from these Git facts.

Alternatives rejected: parsing “tests passed” from model/output text creates
false evidence; re-running every test during automatic delivery delays ordinary
workspace publication; treating any completed stage or syntax check as whole
task acceptance invents coverage; a new acceptance database duplicates the
workspace authority. Tests exercise actual Git/process execution, source and
criterion changes, unknown records, owner isolation and storage faults, plus
the built application at both languages and desktop/mobile widths.

Resource boundary: each workspace retains one latest structured receipt in its
existing origin metadata, not an additional evidence history. Existing storage
command receipts and retention still apply. A 60-sample warm local fixture
measured 499 compact JSON bytes per record, evidence commit p95 1.28 ms (SQLite)
and 0.96 ms (TofuDB), and projection p95 0.18 ms per populated row. Gate recording
adds a target-tree lookup; immutable-source validation adds a Git diff. The
lookup alone measured 10–15 ms p95 on this host. These are isolated diagnostics,
not task throughput or end-to-end latency claims. No new resident workers,
unbounded cache, automatic delivery gate, or startup probe is introduced.
