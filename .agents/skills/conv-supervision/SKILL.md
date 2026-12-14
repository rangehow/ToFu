---
name: conv-supervision
description: Supervise, inspect, answer, steer, launch, and revive multiple concurrent ToFu conversations using the five standard conversation primitives (built-in LLM tools inside ToFu or `tofu conv` CLI from external agents like agy, codex, or claude code).
---

# ToFu Multi-Conversation Supervision

Turn any authenticated ToFu conversation or external coding agent (`agy`, `codex`, `claude code`) into a zero-polling supervisor across all conversations belonging to the same owner.

Contract & architecture reference: [`contracts/conversation_supervision_v1.schema.json`](../../../contracts/conversation_supervision_v1.schema.json) and [`docs/ROUTER.md`](../../../docs/ROUTER.md).

## 1. The 5 Standard Primitives

| Primitive | Inside ToFu (built-in tool) | External agent (`tofu conv` CLI) | Purpose |
|---|---|---|---|
| **1. Snapshot** | `conversations_snapshot` | `tofu conv snapshot --json` / `tofu conv list` | Single-call batch state of all owned conversations (`run_state`, pending `ask_human` / `request_user_decision` verbatim questions + options, active jobs/bg commands, `state_sig`). Eliminates N+1 polling. |
| **2. Tail** | `conversation_tail` | `tofu conv tail <ID> --turns 6 --json` | Low-token precision view of recent turns, tool summaries, exact blocking point, and full pending questions. |
| **3. Create** | `conversation_create` | `tofu conv create --title ... --project-path ... --message ... --json` | Create and immediately dispatch a new conversation in one call (supports `--idempotency-key`). |
| **4. Intervene** | `conversation_intervene` | `tofu conv send\|steer\|answer\|resume\|stop <ID> ... --json` | Audited, idempotent intervention: `follow_up`, `steer`, `answer` (directly resolves pending `ask_human` / `request_user_decision` and resumes seamlessly), `resume` (revives stalled/crashed runs), `stop`/`abort`. |
| **5. Watch** | `conversation_watch` | `tofu conv watch --events waiting_for_user,stalled,failed,completed --json` | Zero-polling event-driven wakeup on state transitions (`waiting_for_user`, `stalled`, `failed`, `completed`). |

## 2. 10-Second Super-Lead Playbook

1. **Take one batch snapshot** — never loop `get_conversation` one-by-one:
   - In ToFu: `conversations_snapshot(active_only=true)`
   - In CLI: `tofu conv snapshot --active-only --json`
2. **Arm event-driven watch instead of sleeping/polling**:
   - In ToFu: `conversation_watch(action="subscribe", conv_ids=["*"])` — you wake automatically when any watched conversation enters `waiting_for_user`, `stalled`, `failed`, or `completed`. (Use `timer_manage` only as an optional periodic safety net.)
   - In CLI: `tofu conv watch --once --json` (blocks on SSE until the next state transition with zero polling).
3. **Inspect only what needs attention**:
   - If `run_state == "waiting_for_user"`: read `pending_questions` right from the snapshot (or call `conversation_tail(conversation_id=B)` for surrounding context).
   - If `run_state == "stalled"` or `"failed"`: call `conversation_tail(conversation_id=B, turns=6)` to inspect `blocking_point` and `last_error`.
4. **Act with explicit `reason` and `idempotency_key`**:
   - **Answer a pending question directly (zero human popup friction)**:
     - Tool: `conversation_intervene(conversation_id=B, action="answer", guidance_id="hg_...", message="Option 1: use Rust native path", reason="Matches repo Rust-only invariant", idempotency_key="ans-b-1")`
     - CLI: `tofu conv answer <B> "Option 1: use Rust native path" --guidance-id hg_... --reason "Matches repo Rust-only invariant" --idempotency-key ans-b-1 --json`
   - **Correct an off-track running conversation**:
     - Tool: `conversation_intervene(conversation_id=B, action="steer", message="Do not touch static/; edit frontend/src/ instead.", reason="Prevent generated asset edit")`
     - CLI: `tofu conv steer <B> "Do not touch static/; edit frontend/src/ instead." --reason "Prevent generated asset edit" --json`
   - **Revive a crashed/stalled conversation**:
     - Tool: `conversation_intervene(conversation_id=B, action="resume", reason="Stalled after engine restart")`
     - CLI: `tofu conv resume <B> --reason "Stalled after engine restart" --json`
   - **Launch a parallel worker conversation**:
     - Tool: `conversation_create(title="Fix auth tests", project_path="/path/to/repo", initial_message="Run auth tests and fix regressions.")`
     - CLI: `tofu conv create --title "Fix auth tests" --project-path /path/to/repo --message "Run auth tests and fix regressions." --json`
5. **Diff via `state_sig`**: compare `state_sig` across patrol snapshots to ignore unchanged conversations cleanly.

## 3. Built-In Guardrails & Escalation

- **Same-owner isolation**: all calls stay strictly inside the authenticated owner's boundary (`401`/`404` on foreign resources).
- **Persistent audit**: every `create` and `intervene` automatically records `actor_conv_id`, `target_conv_id`, `action`, `reason`, `guidance_id`, and `outcome`.
- **Anti-loop protection**: self-control (`self_control_forbidden`) and reverse/cyclic control (`supervision_cycle_forbidden`) are rejected automatically; `TaskWorkerL2` workers cannot supervise other conversations.
- **When to escalate to the human owner**: answer routine engineering/workflow questions autonomously, but escalate destructive, irreversible, external-facing, or spending decisions to the owner instead of answering on their behalf.
