//! Deterministic chaos/soak harness for the project coordination layer.
//!
//! What this exercises (all in-process, all seeded, zero real wall clock):
//! concurrent sessions on one project, worker cancellation mid-flight, restart
//! between stages, duplicate/reordered effect delivery, retries on one
//! idempotency key, graveyard-accurate clock jumps (backwards and forwards),
//! DAG revision changes, redline parking and owner-timeout resolution.
//!
//! Why in-process interleaving instead of OS threads: the coordination owners
//! under test ([`tofu_project::dag_pump`], [`tofu_project::topology_tracker`])
//! are synchronous functions over an explicit `now_ms` and a `&mut` node map.
//! Every ordering they can observe is therefore an *interleaving* of calls, not
//! a memory race. A seeded single-threaded interleaving explores that space
//! exactly and reproducibly; threads would only add non-determinism without
//! reaching any state the interleaver cannot.
//!
//! # Invariants
//!
//! Each is asserted after every single action, from observed state only.
//!
//! | Name | Contract |
//! |---|---|
//! | `I1_NO_PANIC` | No owner call panics; every refusal is a typed, non-empty error |
//! | `I2_SLOT_CEILING` | Live (slot-holding) workers never exceed the offered slots |
//! | `I3_IDEMPOTENT_SPAWN` | One live worker per node; a spawn key is never re-usable across nodes |
//! | `I4_LANDING_EXACTLY_ONCE` | A verified commit lands exactly once per DAG revision |
//! | `I5_TERMINAL_ABSORBING` | Stale/duplicate events never revise a settled node's outcome |
//! | `I6_NO_VANISHING` | At quiescence every node is completed or explicitly failed/blocked-with-reason |
//! | `I7_BOUNDED_RETRY` | `retry_count <= max_retries` always; failure is explicit when exhausted |
//! | `I8_BOUNDED_WORK` | Fixed workload ⇒ bounded spawn commands and bounded landings |
//! | `I9_WAKE_WITNESSED` | Every emitted coordinator wake is witnessed by the state it claims |
//! | `I10_NO_ORPHAN_RUNNING` | A terminal DAG leaves no worker holding a lease |
//! | `I11_OWNER_GATE_HELD` | A redline-parked node never settles or restarts behind the owner's back |
//!
//! A failure prints the invariant name, the seed and a one-line repro command.
//! `Sabotage` injects a deliberate defect (a dropped delivery, a duplicated
//! landing) and must trip the matching invariant — see the `reverse_control_*`
//! tests. A harness that cannot fail is not a gate.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use sha2::{Digest, Sha256};

use tofu_project::dag_pump::{
    apply_redline_resolution_to_dag, cancel_directive_subtree, compile_dag_plan,
    compute_spawn_idempotency_key, evaluate_coordinator_wake_if_settled, on_worker_code_complete,
    on_worker_verification_failed, on_worker_verified_success, park_node_for_redline,
    pump_ready_frontier, reconcile_dag_revision, refresh_dependency_blockers,
    CoordinatorWakeSignal, NodeInputSpec, RedlineNodeResolution, SpawnWorkerCommand,
    TransitionEffects,
};
use tofu_project::topology_tracker::{
    mark_worker_running, record_worker_step_heartbeat, sweep_stalled_workers, BlockerReason,
    DagTaskNode, TaskNodeState, ADMITTING_TIMEOUT_MS, DEFAULT_WORKER_LEASE_TTL_MS,
};

// ── Invariant names (printed verbatim on failure) ───────────────────────────

const I1_NO_PANIC: &str = "I1_NO_PANIC";
const I2_SLOT_CEILING: &str = "I2_SLOT_CEILING";
const I3_IDEMPOTENT_SPAWN: &str = "I3_IDEMPOTENT_SPAWN";
const I4_LANDING_EXACTLY_ONCE: &str = "I4_LANDING_EXACTLY_ONCE";
const I5_TERMINAL_ABSORBING: &str = "I5_TERMINAL_ABSORBING";
const I6_NO_VANISHING: &str = "I6_NO_VANISHING";
const I7_BOUNDED_RETRY: &str = "I7_BOUNDED_RETRY";
const I8_BOUNDED_WORK: &str = "I8_BOUNDED_WORK";
const I9_WAKE_WITNESSED: &str = "I9_WAKE_WITNESSED";
const I10_NO_ORPHAN_RUNNING: &str = "I10_NO_ORPHAN_RUNNING";
const I11_OWNER_GATE_HELD: &str = "I11_OWNER_GATE_HELD";

/// Every invariant this harness can report. Kept explicit so a typo in a
/// report cannot silently become a new name.
const ALL_INVARIANTS: [&str; 11] = [
    I1_NO_PANIC,
    I2_SLOT_CEILING,
    I3_IDEMPOTENT_SPAWN,
    I4_LANDING_EXACTLY_ONCE,
    I5_TERMINAL_ABSORBING,
    I6_NO_VANISHING,
    I7_BOUNDED_RETRY,
    I8_BOUNDED_WORK,
    I9_WAKE_WITNESSED,
    I10_NO_ORPHAN_RUNNING,
    I11_OWNER_GATE_HELD,
];

// ── Seeded RNG (SplitMix64: no dependency, stable across toolchains) ───────

struct ChaosRng {
    state: u64,
}

impl ChaosRng {
    fn new(seed: u64) -> Self {
        Self {
            state: seed ^ 0x9E37_79B9_7F4A_7C15,
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        (self.next_u64() % bound as u64) as usize
    }

    fn chance(&mut self, numerator: u64, denominator: u64) -> bool {
        self.next_u64() % denominator < numerator
    }
}

// ── Failure report ────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChaosFailure {
    invariant: &'static str,
    seed: u64,
    tick: usize,
    detail: String,
}

impl fmt::Display for ChaosFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "INVARIANT VIOLATED: {} (seed=0x{:016x} tick={})",
            self.invariant, self.seed, self.tick
        )?;
        writeln!(f, "  detail: {}", self.detail)?;
        write!(
            f,
            "  repro:  TOFU_CHAOS_SEED=0x{:016x} cargo test --locked --offline \
             -p tofu-project --test coordination_chaos",
            self.seed
        )
    }
}

impl ChaosFailure {
    fn new(invariant: &'static str, seed: u64, tick: usize, detail: impl Into<String>) -> Self {
        debug_assert!(
            ALL_INVARIANTS.contains(&invariant),
            "unknown invariant name {invariant}"
        );
        Self {
            invariant,
            seed,
            tick,
            detail: detail.into(),
        }
    }
}

// ── Deliberate, injected defects (reverse controls) ────────────────────────

/// A defect the harness injects on purpose to prove its invariants can fail.
///
/// Each variant models a defect of the effect layer between the coordination
/// owner and its executor — the seam a real fault lives on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sabotage {
    /// The operating system is correct: every effect is delivered at least once.
    None,
    /// One spawn delivery is lost *together with the reclaim that would have
    /// retried it*, so nothing ever starts that queued item.
    DropOneDelivery,
    /// One verified commit is recorded twice by the landing ledger.
    DuplicateOneLanding,
}

// ── Scenario ──────────────────────────────────────────────────────────────

struct Scenario {
    seed: u64,
    node_count: usize,
    max_parallel_slots: usize,
    ticks: usize,
    sabotage: Sabotage,
    /// Whether the owner may retract a whole directive subtree in this run.
    cancel_enabled: bool,
}

impl Scenario {
    fn soak(seed: u64) -> Self {
        // Fixed workload: the seed varies the interleaving, never the volume.
        Self {
            seed,
            node_count: 6,
            max_parallel_slots: 3,
            ticks: 420,
            sabotage: Sabotage::None,
            cancel_enabled: true,
        }
    }

    /// The same workload with owner retraction held back, so a permanently
    /// undeliverable queue item cannot be absorbed by an unrelated
    /// cancellation and hide itself. This is what the reverse controls use.
    fn without_retraction(seed: u64, sabotage: Sabotage) -> Self {
        Self {
            sabotage,
            cancel_enabled: false,
            ..Self::soak(seed)
        }
    }
}

/// Snapshot of one completed chaos run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChaosReport {
    seed: u64,
    fingerprint: String,
    ticks: usize,
    spawn_commands: usize,
    duplicate_spawns_deduped: usize,
    landings: usize,
    wakes: usize,
    requeues: usize,
    max_retry_observed: u8,
    terminal_nodes: usize,
    redline_parks: usize,
    stale_replays: usize,
    cancels: usize,
    stale_deliveries: usize,
    terminal_wakes: usize,
    exhausted_wakes: usize,
}

// ── The harness ───────────────────────────────────────────────────────────

struct Harness {
    rng: ChaosRng,
    seed: u64,
    tick: usize,
    clock: i64,
    project: String,
    revision: u64,
    nodes: BTreeMap<String, DagTaskNode>,
    specs: Vec<NodeInputSpec>,
    max_parallel_slots: usize,
    sabotage: Sabotage,
    sabotage_spent: bool,

    /// Effects produced by an owner but not yet delivered (at-least-once queue).
    pending_spawns: Vec<SpawnWorkerCommand>,
    /// Spawn key issued per node, with the retry counter it was derived from.
    issued: BTreeMap<String, Vec<(String, u8)>>,
    /// Live worker per idempotency key (the executor's exactly-once record).
    live_by_key: BTreeMap<String, String>,
    /// Nodes whose delivery was lost and whose reclaim therefore never runs.
    stranded: BTreeSet<String>,
    /// Landing ledger: (node, landed sha) → how many times that commit
    /// reached the destination. Exactly-once means the count is always 1.
    landings: BTreeMap<(String, String), usize>,
    /// Nodes parked behind an owner redline decision that nobody has opened.
    parked: BTreeSet<String>,
    /// Whether owner retraction is part of this run's action set.
    cancel_enabled: bool,
    /// First terminal state seen per node; later events must not revise it.
    terminal: BTreeMap<String, TaskNodeState>,
    /// Redline decisions still owed by the owner.
    pending_redlines: Vec<String>,
    /// Spawn commands emitted per (dag_revision, node).
    spawn_census: BTreeMap<(u64, String), usize>,
    wake_log: Vec<CoordinatorWakeSignal>,
    aborts: Vec<(String, String)>,
    observations: Vec<String>,
    digest: Sha256,
    duplicate_spawns_deduped: usize,
    requeues: usize,
    stale_deliveries: usize,
    redline_parks: usize,
    stale_replays: usize,
    cancels: usize,
    revisions: usize,
}

impl Harness {
    fn new(scenario: &Scenario) -> Self {
        let project = "/repo/tofu".to_owned();
        let specs = build_specs(scenario.node_count);
        let nodes = compile_dag_plan(1, Some("dir:a".into()), specs.clone())
            .expect("the harness' own DAG fixture must compile");
        // Half the nodes belong to a second directive so cancellation has a
        // subtree to retract without touching unrelated work.
        let mut nodes = nodes;
        for (index, node) in nodes.values_mut().enumerate() {
            if index % 3 == 2 {
                node.source_directive_id = Some("dir:b".into());
            }
        }
        Self {
            rng: ChaosRng::new(scenario.seed),
            seed: scenario.seed,
            tick: 0,
            clock: 1_700_000_000_000,
            project,
            revision: 1,
            nodes,
            specs,
            max_parallel_slots: scenario.max_parallel_slots,
            sabotage: scenario.sabotage,
            sabotage_spent: false,
            pending_spawns: Vec::new(),
            issued: BTreeMap::new(),
            live_by_key: BTreeMap::new(),
            stranded: BTreeSet::new(),
            landings: BTreeMap::new(),
            parked: BTreeSet::new(),
            cancel_enabled: scenario.cancel_enabled,
            terminal: BTreeMap::new(),
            pending_redlines: Vec::new(),
            spawn_census: BTreeMap::new(),
            wake_log: Vec::new(),
            aborts: Vec::new(),
            observations: Vec::new(),
            digest: Sha256::new(),
            duplicate_spawns_deduped: 0,
            requeues: 0,
            stale_deliveries: 0,
            redline_parks: 0,
            stale_replays: 0,
            cancels: 0,
            revisions: 1,
        }
    }

    fn fail(&self, invariant: &'static str, detail: impl Into<String>) -> ChaosFailure {
        // A chaos failure is only actionable with the interleaving that produced
        // it, so every report carries the recent actions and the topology.
        let recent: Vec<&str> = self
            .observations
            .iter()
            .rev()
            .take(14)
            .rev()
            .map(String::as_str)
            .collect();
        let states: Vec<String> = self
            .nodes
            .values()
            .map(|n| format!("{}={}", n.node_id, Self::state_tag(&n.state)))
            .collect();
        ChaosFailure::new(
            invariant,
            self.seed,
            self.tick,
            format!(
                "{}\n  recent actions: {}\n  nodes: {}",
                detail.into(),
                recent.join(" -> "),
                states.join(" ")
            ),
        )
    }

    // ── observation ───────────────────────────────────────────────────────

    fn slot_holders(&self) -> Vec<String> {
        self.nodes
            .values()
            .filter(|n| n.state.holds_worker_slot())
            .map(|n| n.node_id.clone())
            .collect()
    }

    fn live_nodes(&self) -> Vec<String> {
        self.nodes
            .values()
            .filter(|n| {
                matches!(
                    n.state,
                    TaskNodeState::Running { .. } | TaskNodeState::Verifying { .. }
                )
            })
            .map(|n| n.node_id.clone())
            .collect()
    }

    fn is_settled(&self) -> bool {
        !self.nodes.is_empty()
            && self
                .nodes
                .values()
                .all(|n| n.state.is_settled_or_poisoned())
    }

    fn state_tag(state: &TaskNodeState) -> String {
        match state {
            TaskNodeState::Blocked { blocker } => format!("blocked:{blocker:?}"),
            TaskNodeState::Admitting {
                admitted_at_ms,
                spawn_idempotency_key,
                isolation,
            } => format!("admitting:{admitted_at_ms}:{spawn_idempotency_key}:{isolation:?}"),
            TaskNodeState::Running {
                worker_conv_id,
                started_at_ms,
                lease_expires_at_ms,
                step_count,
                ..
            } => format!(
                "running:{worker_conv_id}:{started_at_ms}:{lease_expires_at_ms}:{step_count}"
            ),
            TaskNodeState::Verifying {
                worker_conv_id,
                checkpoint_sha,
                started_verify_at_ms,
                ..
            } => format!("verifying:{worker_conv_id}:{checkpoint_sha:?}:{started_verify_at_ms}"),
            TaskNodeState::Stalled {
                detected_at_ms,
                recovery_attempt,
                ..
            } => format!("stalled:{detected_at_ms}:{recovery_attempt}"),
            TaskNodeState::Succeeded {
                landed_sha,
                completed_at_ms,
                ..
            } => format!("succeeded:{landed_sha:?}:{completed_at_ms}"),
            TaskNodeState::Failed {
                error_code,
                error_summary,
                ..
            } => format!("failed:{error_code}:{error_summary}"),
            TaskNodeState::Cancelled { reason, .. } => format!("cancelled:{reason}"),
        }
    }

    fn nodes_digest(&self) -> String {
        let mut hasher = Sha256::new();
        for node in self.nodes.values() {
            hasher.update(node.node_id.as_bytes());
            hasher.update(b"|");
            hasher.update(Self::state_tag(&node.state).as_bytes());
            hasher.update(b"|");
            hasher.update(format!("r{}/retry{}", node.retry_count, node.max_retries).as_bytes());
            hasher.update(b"\n");
        }
        hex_lower(&hasher.finalize())
    }

    fn observe(&mut self, action: &str) {
        let line = format!(
            "t{:05}|c{:013}|r{}|{}|{}|q{}|land{}|wake{}",
            self.tick,
            self.clock,
            self.revision,
            action,
            self.nodes_digest(),
            self.pending_spawns.len(),
            self.landings.values().sum::<usize>(),
            self.wake_log.len(),
        );
        self.digest.update(line.as_bytes());
        self.digest.update(b"\n");
        self.observations.push(line);
    }

    fn fingerprint(&self) -> String {
        hex_lower(&self.digest.clone().finalize())
    }

    // ── effect intake ─────────────────────────────────────────────────────

    fn accept_effects(
        &mut self,
        effects: TransitionEffects,
        origin: &str,
    ) -> Result<(), ChaosFailure> {
        for abort in &effects.abort_commands {
            if abort.worker_conv_id.trim().is_empty() {
                return Err(self.fail(
                    I1_NO_PANIC,
                    format!("{origin} emitted an abort with an empty worker conversation id"),
                ));
            }
            self.aborts
                .push((abort.node_id.clone(), abort.worker_conv_id.clone()));
        }

        if let Some(wake) = effects.coordinator_wake {
            self.witness_wake(&wake, origin)?;
            self.wake_log.push(wake);
        }

        for command in effects.spawn_commands {
            let node = self.nodes.get(&command.node_id).ok_or_else(|| {
                self.fail(
                    I1_NO_PANIC,
                    format!(
                        "{origin} emitted a spawn for unknown node '{}'",
                        command.node_id
                    ),
                )
            })?;
            let expected = compute_spawn_idempotency_key(
                &self.project,
                command.dag_revision,
                &command.node_id,
                node.retry_count,
            );
            if command.spawn_idempotency_key != expected {
                return Err(self.fail(
                    I3_IDEMPOTENT_SPAWN,
                    format!(
                        "{origin} spawned '{}' with key {} but retry {} entails {}",
                        command.node_id, command.spawn_idempotency_key, node.retry_count, expected
                    ),
                ));
            }
            if command.dag_revision != self.revision {
                return Err(self.fail(
                    I3_IDEMPOTENT_SPAWN,
                    format!(
                        "{origin} spawned '{}' at r{} while the project is at r{}",
                        command.node_id, command.dag_revision, self.revision
                    ),
                ));
            }
            *self
                .spawn_census
                .entry((command.dag_revision, command.node_id.clone()))
                .or_insert(0) += 1;
            self.issued
                .entry(command.node_id.clone())
                .or_default()
                .push((command.spawn_idempotency_key.clone(), node.retry_count));
            // At-least-once enqueue: a durable queue can hold the same effect
            // twice, so the executor is expected to dedupe on the key.
            if self.rng.chance(1, 3) {
                self.pending_spawns.push(command.clone());
            }
            self.pending_spawns.push(command);
        }
        Ok(())
    }

    /// `I9_WAKE_WITNESSED`: a wake must be backed by the state it claims.
    fn witness_wake(&self, wake: &CoordinatorWakeSignal, origin: &str) -> Result<(), ChaosFailure> {
        match wake {
            CoordinatorWakeSignal::DagAllTerminal {
                dag_revision,
                succeeded_count,
                failed_count,
                cancelled_count,
            } => {
                if !self.is_settled() {
                    return Err(self.fail(
                        I9_WAKE_WITNESSED,
                        format!("{origin} woke 'dag_all_terminal' on an unsettled DAG"),
                    ));
                }
                if *dag_revision != self.revision {
                    return Err(self.fail(
                        I9_WAKE_WITNESSED,
                        format!(
                            "{origin} woke for r{dag_revision} while the project is at r{}",
                            self.revision
                        ),
                    ));
                }
                let claimed = succeeded_count + failed_count + cancelled_count;
                if claimed != self.nodes.len() {
                    return Err(self.fail(
                        I9_WAKE_WITNESSED,
                        format!(
                            "{origin} woke with {} terminal nodes but the DAG has {}",
                            claimed,
                            self.nodes.len()
                        ),
                    ));
                }
                let live = self.slot_holders();
                if !live.is_empty() {
                    return Err(self.fail(
                        I10_NO_ORPHAN_RUNNING,
                        format!(
                            "{origin} woke 'dag_all_terminal' while {live:?} still hold a lease"
                        ),
                    ));
                }
            }
            CoordinatorWakeSignal::NodeExhaustedRetries {
                dag_revision,
                failed_node_id,
                error_summary,
            } => {
                let node = self.nodes.get(failed_node_id).ok_or_else(|| {
                    self.fail(
                        I9_WAKE_WITNESSED,
                        format!("{origin} woke for unknown node '{failed_node_id}'"),
                    )
                })?;
                if !matches!(node.state, TaskNodeState::Failed { .. }) {
                    return Err(self.fail(
                        I9_WAKE_WITNESSED,
                        format!(
                            "{origin} woke 'node_exhausted_retries' for '{}' in state {}",
                            failed_node_id,
                            Self::state_tag(&node.state)
                        ),
                    ));
                }
                if error_summary.trim().is_empty() {
                    return Err(self.fail(
                        I7_BOUNDED_RETRY,
                        format!("{origin} reported an empty failure reason for '{failed_node_id}'"),
                    ));
                }
                if *dag_revision != self.revision {
                    return Err(self.fail(
                        I9_WAKE_WITNESSED,
                        format!("{origin} woke for r{dag_revision} at r{}", self.revision),
                    ));
                }
            }
            CoordinatorWakeSignal::NodeAwaitingVerification {
                dag_revision,
                node_id,
                ..
            } => {
                let node = self.nodes.get(node_id).ok_or_else(|| {
                    self.fail(
                        I9_WAKE_WITNESSED,
                        format!(
                            "{origin} woke 'node_awaiting_verification' for unknown '{node_id}'"
                        ),
                    )
                })?;
                if !matches!(node.state, TaskNodeState::Verifying { .. }) {
                    return Err(self.fail(
                        I9_WAKE_WITNESSED,
                        format!(
                            "{origin} woke 'node_awaiting_verification' for '{node_id}' in state {}",
                            Self::state_tag(&node.state)
                        ),
                    ));
                }
                if *dag_revision != self.revision {
                    return Err(self.fail(
                        I9_WAKE_WITNESSED,
                        format!("{origin} woke for r{dag_revision} at r{}", self.revision),
                    ));
                }
            }
        }
        Ok(())
    }

    fn record_landing(&mut self, node_id: &str, sha: &str) {
        let count = self
            .landings
            .entry((node_id.to_owned(), sha.to_owned()))
            .or_insert(0);
        *count += 1;
        if matches!(self.sabotage, Sabotage::DuplicateOneLanding) && !self.sabotage_spent {
            // Injected defect: one verified commit reaches the destination twice.
            self.sabotage_spent = true;
            *count += 1;
        }
    }

    // ── actions ───────────────────────────────────────────────────────────

    fn do_pump(&mut self) -> Result<(), ChaosFailure> {
        let project = self.project.clone();
        let slots = self.max_parallel_slots;
        let now = self.clock;
        let commands = pump_ready_frontier(&project, &mut self.nodes, slots, now);
        self.accept_effects(
            TransitionEffects {
                spawn_commands: commands,
                abort_commands: Vec::new(),
                coordinator_wake: None,
            },
            "pump_ready_frontier",
        )?;
        self.observe("pump");
        self.check()
    }

    fn do_deliver(&mut self) -> Result<(), ChaosFailure> {
        if self.pending_spawns.is_empty() {
            return self.do_pump();
        }
        // Reorder: deliver a random queued effect, not necessarily the oldest.
        let index = self.rng.below(self.pending_spawns.len());
        let command = self.pending_spawns.remove(index);

        if command.dag_revision != self.revision {
            // A superseded effect: the DAG moved on, so this spawn must never start.
            self.stale_deliveries += 1;
            self.observe("deliver:stale");
            return self.check();
        }
        if self.stranded.contains(&command.node_id) {
            // This queue entry is permanently lodged: every delivery is lost.
            self.observe("deliver:LOST");
            return self.check();
        }

        if matches!(self.sabotage, Sabotage::DropOneDelivery) && !self.sabotage_spent {
            // Injected defect: this delivery is lost, and the reclaim record
            // that would have retried it is lost with it.
            self.sabotage_spent = true;
            self.stranded.insert(command.node_id.clone());
            self.observe("deliver:LOST");
            return self.check();
        }

        if let Some(existing) = self
            .live_by_key
            .get(&command.spawn_idempotency_key)
            .cloned()
        {
            // At-least-once duplicate of an already-admitted spawn. The
            // executor must dedupe on the idempotency key.
            self.duplicate_spawns_deduped += 1;
            if existing != command.node_id {
                return Err(self.fail(
                    I3_IDEMPOTENT_SPAWN,
                    format!(
                        "spawn key {} was used by both '{}' and '{}'",
                        command.spawn_idempotency_key, existing, command.node_id
                    ),
                ));
            }
            self.observe("deliver:dedup");
            return self.check();
        }

        let conv = format!("conv-{}-r{}", command.node_id, command.dag_revision);
        let attempt = format!(
            "attempt-{}-{}",
            command.node_id,
            self.issued
                .get(&command.node_id)
                .map(|v| v.len())
                .unwrap_or_default()
        );
        match mark_worker_running(&mut self.nodes, &command.node_id, conv, attempt, self.clock) {
            Ok(()) => {
                self.live_by_key.insert(
                    command.spawn_idempotency_key.clone(),
                    command.node_id.clone(),
                );
            }
            Err(error) => {
                if error.trim().is_empty() {
                    return Err(self.fail(
                        I1_NO_PANIC,
                        format!(
                            "mark_worker_running refused '{}' with no reason",
                            command.node_id
                        ),
                    ));
                }
                // A stale command for a node that already settled is a legal,
                // typed refusal: the work must simply not start again.
            }
        }
        self.observe("deliver");
        self.check()
    }

    fn do_heartbeat(&mut self) -> Result<(), ChaosFailure> {
        let live = self.live_nodes();
        if live.is_empty() {
            return Ok(());
        }
        let node_id = live[self.rng.below(live.len())].clone();
        match record_worker_step_heartbeat(
            &mut self.nodes,
            &node_id,
            Some("read_files".into()),
            1,
            self.clock,
        ) {
            Ok(()) => {}
            Err(error) if error.trim().is_empty() => {
                return Err(self.fail(
                    I1_NO_PANIC,
                    format!("heartbeat for '{node_id}' refused with no reason"),
                ))
            }
            Err(_) => {}
        }
        self.observe("heartbeat");
        self.check()
    }

    fn do_code_complete(&mut self) -> Result<(), ChaosFailure> {
        let live = self.live_nodes();
        let candidates: Vec<String> = live
            .into_iter()
            .filter(|id| matches!(self.nodes[id].state, TaskNodeState::Running { .. }))
            .collect();
        if candidates.is_empty() {
            return Ok(());
        }
        let node_id = candidates[self.rng.below(candidates.len())].clone();
        let verification_fails = self.rng.chance(1, 3);
        match on_worker_code_complete(
            &mut self.nodes,
            &node_id,
            Some(format!("cp-{node_id}-{}", self.clock)),
            self.clock,
        ) {
            Ok(()) => {}
            Err(error) if error.trim().is_empty() => {
                return Err(self.fail(
                    I1_NO_PANIC,
                    format!("code_complete for '{node_id}' refused with no reason"),
                ))
            }
            Err(_) => {
                self.observe("complete:refused");
                return self.check();
            }
        }
        if verification_fails {
            self.do_verification_failed(&node_id)
        } else {
            self.do_verified_success(&node_id)
        }
    }

    fn do_verification_failed(&mut self, node_id: &str) -> Result<(), ChaosFailure> {
        let revision = self.revision;
        let result = on_worker_verification_failed(
            &self.project,
            revision,
            &mut self.nodes,
            node_id,
            "ACCEPTANCE_CHECK_FAILED".into(),
            format!("acceptance checks failed for '{node_id}'"),
            self.max_parallel_slots,
            self.clock,
        );
        match result {
            Ok(effects) => self.accept_effects(effects, "on_worker_verification_failed")?,
            Err(error) if error.trim().is_empty() => {
                return Err(self.fail(
                    I1_NO_PANIC,
                    format!("verification_failed for '{node_id}' refused with no reason"),
                ))
            }
            Err(_) => {}
        }
        // The attempt that failed no longer holds a lease.
        self.reconcile_live();
        self.observe("verify:failed");
        self.check()
    }

    fn do_verified_success(&mut self, node_id: &str) -> Result<(), ChaosFailure> {
        let revision = self.revision;
        // The commit a verified worker produces for this node at this revision.
        // Replays in `do_replay_stale` name the identical commit, so a second
        // application is visible as a second landing.
        let sha = format!("sha-{node_id}-r{revision}");
        let conv = format!("conv-{node_id}-r{revision}");
        let result = on_worker_verified_success(
            &self.project,
            revision,
            &mut self.nodes,
            node_id,
            conv,
            Some(sha.clone()),
            self.max_parallel_slots,
            self.clock,
        );
        match result {
            Ok(effects) => {
                self.record_landing(node_id, &sha);
                self.accept_effects(effects, "on_worker_verified_success")?;
            }
            Err(error) if error.trim().is_empty() => {
                return Err(self.fail(
                    I1_NO_PANIC,
                    format!("verified_success for '{node_id}' refused with no reason"),
                ))
            }
            Err(_) => {
                self.observe("verified:refused");
                return self.check();
            }
        }
        self.reconcile_live();
        self.observe("verified");
        self.check()
    }

    /// Re-deliver an event that a durable queue may hand over twice, or out of
    /// order: a stale success/failure for a node that already settled.
    fn do_replay_stale(&mut self) -> Result<(), ChaosFailure> {
        // Candidates include parked nodes: a worker that was aborted for a
        // redline can still report in, and that report must not settle the node.
        let mut candidates: Vec<String> = self.terminal.keys().cloned().collect();
        if candidates.is_empty() {
            candidates = self.live_nodes();
        }
        candidates.extend(self.parked.iter().cloned());
        candidates.sort();
        candidates.dedup();
        if candidates.is_empty() {
            return Ok(());
        }
        let node_id = candidates[self.rng.below(candidates.len())].clone();
        let was_settled = self.terminal.get(&node_id).cloned();
        if self.rng.chance(1, 2) {
            // Stale success replay.
            let revision = self.revision;
            let sha = format!("sha-{node_id}-r{revision}");
            let conv = format!("conv-{node_id}-replay");
            let result = on_worker_verified_success(
                &self.project,
                revision,
                &mut self.nodes,
                &node_id,
                conv,
                Some(sha.clone()),
                self.max_parallel_slots,
                self.clock,
            );
            match result {
                Ok(effects) => {
                    self.record_landing(&node_id, &sha);
                    self.accept_effects(effects, "replay:verified_success")?;
                }
                Err(error) if error.trim().is_empty() => {
                    return Err(self.fail(
                        I1_NO_PANIC,
                        format!("stale success replay for '{node_id}' refused with no reason"),
                    ))
                }
                Err(_) => {}
            }
        } else {
            // Stale failure replay.
            let revision = self.revision;
            let result = on_worker_verification_failed(
                &self.project,
                revision,
                &mut self.nodes,
                &node_id,
                "WORKER_LEASE_STALLED".into(),
                "stale failure re-delivered".into(),
                self.max_parallel_slots,
                self.clock,
            );
            match result {
                Ok(effects) => self.accept_effects(effects, "replay:verification_failed")?,
                Err(error) if error.trim().is_empty() => {
                    return Err(self.fail(
                        I1_NO_PANIC,
                        format!("stale failure replay for '{node_id}' refused with no reason"),
                    ))
                }
                Err(_) => {}
            }
        }
        if let Some(before) = was_settled {
            if let Some(node) = self.nodes.get(&node_id) {
                if node.state != before {
                    return Err(self.fail(
                        I5_TERMINAL_ABSORBING,
                        format!(
                            "stale event revised settled node '{node_id}' from {} to {}",
                            Self::state_tag(&before),
                            Self::state_tag(&node.state)
                        ),
                    ));
                }
            }
        }
        self.reconcile_live();
        self.observe("replay:stale");
        self.stale_replays += 1;
        self.check()
    }

    fn do_clock_jump(&mut self) -> Result<(), ChaosFailure> {
        let delta = match self.rng.below(4) {
            0 => -DEFAULT_WORKER_LEASE_TTL_MS, // the clock steps backwards
            1 => DEFAULT_WORKER_LEASE_TTL_MS + 1,
            2 => ADMITTING_TIMEOUT_MS + 1,
            _ => self.rng.below(5_000) as i64,
        };
        self.clock = self.clock.saturating_add(delta);
        self.observe("clock");
        self.check()
    }

    fn do_sweep(&mut self) -> Result<(), ChaosFailure> {
        let before: BTreeSet<String> = self
            .nodes
            .values()
            .filter(|n| n.state.holds_worker_slot())
            .map(|n| n.node_id.clone())
            .collect();
        let report = if self.stranded.is_empty() {
            sweep_stalled_workers(&mut self.nodes, self.clock)
        } else {
            // A delivery lost together with its reclaim record: the watchdog
            // cannot see these nodes either, which is exactly the failure mode
            // the no-vanishing invariant exists to catch. Production filters the
            // eligible set the same way before sweeping.
            let mut eligible: BTreeMap<String, DagTaskNode> = self
                .nodes
                .iter()
                .filter(|(id, _)| !self.stranded.contains(*id))
                .map(|(id, node)| (id.clone(), node.clone()))
                .collect();
            let report = sweep_stalled_workers(&mut eligible, self.clock);
            for (id, node) in eligible {
                self.nodes.insert(id, node);
            }
            report
        };
        for node_id in &report.requeued_node_ids {
            if !before.contains(node_id) {
                return Err(self.fail(
                    I1_NO_PANIC,
                    format!("watchdog requeued '{node_id}' which held no lease"),
                ));
            }
            self.requeues += 1;
        }
        for node_id in &report.permanently_failed_node_ids {
            let node = self.nodes.get(node_id).ok_or_else(|| {
                self.fail(
                    I1_NO_PANIC,
                    format!("watchdog failed unknown node '{node_id}'"),
                )
            })?;
            if !matches!(node.state, TaskNodeState::Failed { .. }) {
                return Err(self.fail(
                    I7_BOUNDED_RETRY,
                    format!(
                        "watchdog reported '{node_id}' permanently failed but it is {}",
                        Self::state_tag(&node.state)
                    ),
                ));
            }
        }
        // The watchdog is the one settling step that does not run inside the
        // pump, so dependents of a node it failed must be re-poisoned here.
        // Production does exactly this after a non-empty recovery report.
        if !report.requeued_node_ids.is_empty() || !report.permanently_failed_node_ids.is_empty() {
            refresh_dependency_blockers(&mut self.nodes);
        }
        self.reconcile_live();
        self.observe("sweep");
        self.check()
    }

    fn do_cancel_session(&mut self) -> Result<(), ChaosFailure> {
        let directive = if self.rng.chance(1, 2) {
            "dir:a"
        } else {
            "dir:b"
        };
        let revision = self.revision;
        let effects = cancel_directive_subtree(
            &self.project,
            revision,
            &mut self.nodes,
            directive,
            "owner withdrew the session",
            self.max_parallel_slots,
            self.clock,
        );
        self.accept_effects(effects, "cancel_directive_subtree")?;
        self.reconcile_live();
        // Withdrawing a session is an explicit owner action: a gate it closes
        // stays closed rather than being bypassed.
        let nodes = &self.nodes;
        self.parked.retain(|id| {
            nodes
                .get(id)
                .map(|n| !n.state.is_terminal())
                .unwrap_or(false)
        });
        self.observe("cancel");
        self.cancels += 1;
        self.check()
    }

    fn do_park_redline(&mut self) -> Result<(), ChaosFailure> {
        // A durable queue may hand a park effect over after the node already
        // settled; that delivery must not un-settle landed work.
        let stale_attempt = self.rng.chance(1, 3);
        let candidates: Vec<String> = if stale_attempt {
            self.terminal.keys().cloned().collect()
        } else {
            self.live_nodes()
        };
        if candidates.is_empty() {
            return Ok(());
        }
        let node_id = candidates[self.rng.below(candidates.len())].clone();
        let decision = format!("redline-{node_id}-{}", self.clock);
        let result = park_node_for_redline(
            &self.project,
            &mut self.nodes,
            &node_id,
            decision,
            self.clock.saturating_add(DEFAULT_WORKER_LEASE_TTL_MS),
            self.max_parallel_slots,
            self.clock,
        );
        match result {
            Ok(effects) => {
                self.pending_redlines.push(node_id.clone());
                self.parked.insert(node_id.clone());
                self.observations.push(format!("gate+{node_id}"));
                self.redline_parks += 1;
                self.accept_effects(effects, "park_node_for_redline")?;
            }
            Err(error) if error.trim().is_empty() => {
                return Err(self.fail(
                    I1_NO_PANIC,
                    format!("park_node_for_redline('{node_id}') refused with no reason"),
                ))
            }
            Err(_) => {}
        }
        self.reconcile_live();
        self.observe("park:redline");
        self.check()
    }

    fn do_resolve_redline(&mut self) -> Result<(), ChaosFailure> {
        if self.pending_redlines.is_empty() {
            return Ok(());
        }
        let node_id = self.pending_redlines.remove(0);
        self.parked.remove(&node_id);
        self.observations.push(format!("gate-{node_id}"));
        let resolution = match self.rng.below(3) {
            0 => RedlineNodeResolution::ProceedWithOption {
                chosen_label: "squash".into(),
            },
            1 => RedlineNodeResolution::SkipAsSafeNoop {
                fallback_note: "owner timeout: no-op fallback".into(),
            },
            _ => RedlineNodeResolution::CancelHighRiskBranch {
                reason: "owner rejected the risky branch".into(),
            },
        };
        let revision = self.revision;
        let result = apply_redline_resolution_to_dag(
            &self.project,
            revision,
            &mut self.nodes,
            &node_id,
            resolution,
            self.max_parallel_slots,
            self.clock,
        );
        match result {
            Ok(effects) => self.accept_effects(effects, "apply_redline_resolution_to_dag")?,
            Err(error) if error.trim().is_empty() => {
                return Err(self.fail(
                    I1_NO_PANIC,
                    format!("redline resolution for '{node_id}' refused with no reason"),
                ))
            }
            Err(_) => {}
        }
        self.reconcile_live();
        self.observe("resolve:redline");
        self.check()
    }

    /// A restart between stages: the durable node map survives, the effect
    /// queue is replayed from the last committed plan.
    fn do_restart(&mut self) -> Result<(), ChaosFailure> {
        self.pending_spawns.clear();
        self.live_by_key.clear();
        self.clock = self.clock.saturating_add(DEFAULT_WORKER_LEASE_TTL_MS + 1);
        self.do_sweep()?;
        self.do_pump()
    }

    fn do_revise_dag(&mut self) -> Result<(), ChaosFailure> {
        self.revisions += 1;
        let next_revision = self.revision + 1;
        let mut specs = self.specs.clone();
        // Change one node's brief so its fingerprint moves; the others keep
        // their identity and their settled work must be preserved.
        let index = self.rng.below(specs.len());
        specs[index].prompt_spec =
            format!("{} (revision {next_revision})", specs[index].prompt_spec);
        let result = reconcile_dag_revision(
            &self.project,
            &self.nodes,
            next_revision,
            Some("dir:a".into()),
            specs.clone(),
            self.max_parallel_slots,
            self.clock,
        );
        match result {
            Ok((nodes, effects)) => {
                self.nodes = nodes;
                self.specs = specs;
                self.revision = next_revision;
                // Effects issued for the previous revision stay queued on
                // purpose: a durable queue still holds them, so the harness
                // asserts that a superseded spawn never starts a worker.
                self.live_by_key.clear();
                self.terminal.clear();
                // A new revision re-derives its own gates.
                self.parked.clear();
                self.pending_redlines.clear();
                self.observations.push("gate!".to_owned());
                self.accept_effects(effects, "reconcile_dag_revision")?;
            }
            Err(error) if error.trim().is_empty() => {
                return Err(self.fail(I1_NO_PANIC, "dag revision reconcile refused with no reason"))
            }
            Err(_) => {
                self.revisions -= 1;
                self.observe("revise:refused");
                return self.check();
            }
        }
        self.reconcile_live();
        self.observe("revise:dag");
        self.check()
    }

    /// Drop executor records for nodes that no longer hold a lease.
    fn reconcile_live(&mut self) {
        let holders: BTreeSet<String> = self.slot_holders().into_iter().collect();
        self.live_by_key
            .retain(|_, node_id| holders.contains(node_id));
        for node in self.nodes.values() {
            if node.state.is_terminal() {
                self.terminal
                    .entry(node.node_id.clone())
                    .or_insert_with(|| node.state.clone());
            }
        }
    }

    // ── invariant pass ────────────────────────────────────────────────────

    fn check(&mut self) -> Result<(), ChaosFailure> {
        // I1: every node the harness knows about is still a real DAG node.
        if self.nodes.is_empty() {
            return Err(self.fail(I1_NO_PANIC, "the DAG lost every node"));
        }

        // I2: offered slots are a hard ceiling on live workers.
        let holders = self.slot_holders();
        if holders.len() > self.max_parallel_slots {
            return Err(self.fail(
                I2_SLOT_CEILING,
                format!(
                    "{} workers hold a lease but only {} slots were offered: {:?}",
                    holders.len(),
                    self.max_parallel_slots,
                    holders
                ),
            ));
        }

        // I3: at most one live attempt per node.
        let unique: BTreeSet<&String> = holders.iter().collect();
        if unique.len() != holders.len() {
            return Err(self.fail(
                I3_IDEMPOTENT_SPAWN,
                format!("a node holds two live attempts: {holders:?}"),
            ));
        }
        for (key, node_id) in &self.live_by_key {
            if !unique.contains(node_id) {
                return Err(self.fail(
                    I3_IDEMPOTENT_SPAWN,
                    format!("idempotency key {key} keeps a worker alive for idle node '{node_id}'"),
                ));
            }
        }

        // I11: an owner gate, once closed, is never bypassed by an effect.
        for node_id in &self.parked {
            if let Some(node) = self.nodes.get(node_id) {
                if !matches!(
                    node.state,
                    TaskNodeState::Blocked {
                        blocker: BlockerReason::WaitRedlineDecision { .. }
                    }
                ) {
                    return Err(self.fail(
                        I11_OWNER_GATE_HELD,
                        format!(
                            "parked node '{node_id}' left the owner gate: {}",
                            Self::state_tag(&node.state)
                        ),
                    ));
                }
            }
        }

        // I4: every verified commit reaches the destination exactly once.
        for ((node_id, sha), count) in &self.landings {
            if *count != 1 {
                return Err(self.fail(
                    I4_LANDING_EXACTLY_ONCE,
                    format!("commit {sha} of '{node_id}' landed {count} times"),
                ));
            }
        }

        // I4 + I7 + I5: per-node outcome contracts.
        for node in self.nodes.values() {
            if node.retry_count > node.max_retries {
                return Err(self.fail(
                    I7_BOUNDED_RETRY,
                    format!(
                        "'{}' retried {} times with a ceiling of {}",
                        node.node_id, node.retry_count, node.max_retries
                    ),
                ));
            }
            match &node.state {
                TaskNodeState::Failed {
                    error_code,
                    error_summary,
                    ..
                } => {
                    if error_code.trim().is_empty() || error_summary.trim().is_empty() {
                        return Err(self.fail(
                            I7_BOUNDED_RETRY,
                            format!("'{}' failed without an explicit reason", node.node_id),
                        ));
                    }
                    if node.retry_count != node.max_retries {
                        return Err(self.fail(
                            I7_BOUNDED_RETRY,
                            format!(
                                "'{}' failed after {} of {} retries",
                                node.node_id, node.retry_count, node.max_retries
                            ),
                        ));
                    }
                }
                TaskNodeState::Cancelled { reason, .. } => {
                    if reason.trim().is_empty() {
                        return Err(self.fail(
                            I7_BOUNDED_RETRY,
                            format!("'{}' was cancelled without a reason", node.node_id),
                        ));
                    }
                }
                TaskNodeState::Succeeded { landed_sha, .. } => {
                    if let Some(sha) = landed_sha {
                        let count = self
                            .landings
                            .get(&(node.node_id.clone(), sha.clone()))
                            .copied()
                            .unwrap_or(0);
                        if count != 1 {
                            return Err(self.fail(
                                I4_LANDING_EXACTLY_ONCE,
                                format!(
                                    "'{}' reports verified commit {sha} but it landed {count} times",
                                    node.node_id
                                ),
                            ));
                        }
                    }
                }
                _ => {}
            }
            if let Some(before) = self.terminal.get(&node.node_id) {
                if node.state.is_terminal() && &node.state != before {
                    return Err(self.fail(
                        I5_TERMINAL_ABSORBING,
                        format!(
                            "settled node '{}' moved from {} to {}",
                            node.node_id,
                            Self::state_tag(before),
                            Self::state_tag(&node.state)
                        ),
                    ));
                }
            }
        }

        // I8: bounded work for a fixed workload. A node may be spawned once per
        // retry attempt and per DAG revision; the quiescence drive may re-offer
        // a still-unstarted item a few times before it is reported.
        for ((revision, node_id), count) in &self.spawn_census {
            let node = match self.nodes.get(node_id) {
                Some(node) => node,
                // A node dropped by a revision change keeps its census row.
                None => continue,
            };
            let bound = (node.max_retries as usize + 1) * (self.revisions + 1) + 4;
            if *count > bound {
                return Err(self.fail(
                    I8_BOUNDED_WORK,
                    format!(
                        "'{node_id}' at r{revision} was spawned {count} times, bound {bound} \
                         (max_retries {}, {} revisions)",
                        node.max_retries, self.revisions
                    ),
                ));
            }
        }

        Ok(())
    }

    fn final_check(&mut self) -> Result<(), ChaosFailure> {
        self.check()?;
        let stranded: Vec<String> = self
            .nodes
            .values()
            .filter(|n| !n.state.is_settled_or_poisoned())
            .map(|n| format!("{}={}", n.node_id, Self::state_tag(&n.state)))
            .collect();
        if !stranded.is_empty() {
            return Err(self.fail(
                I6_NO_VANISHING,
                format!(
                    "{} queued item(s) never reached a terminal or explicitly-failed state: {:?}",
                    stranded.len(),
                    stranded
                ),
            ));
        }
        let wake = evaluate_coordinator_wake_if_settled(self.revision, &self.nodes);
        if wake.is_none() {
            return Err(self.fail(
                I6_NO_VANISHING,
                "the DAG settled but no coordinator wake was ever derivable",
            ));
        }
        Ok(())
    }

    // ── driver ────────────────────────────────────────────────────────────

    fn step(&mut self) -> Result<(), ChaosFailure> {
        self.tick += 1;
        // Advancing the clock is the tick; jumps are a separate injected action.
        self.clock = self.clock.saturating_add(self.rng.below(2_500) as i64);
        // Weights keep the happy path dominant: most actions move work forward,
        // while retraction, revision and restart stay rare enough to stay
        // interesting instead of cancelling the graph before it can run.
        match self.rng.below(20) {
            0..=2 => self.do_pump(),
            3..=6 => self.do_deliver(),
            7..=9 => self.do_code_complete(),
            10 => self.do_heartbeat(),
            11 => self.do_clock_jump(),
            12 => self.do_sweep(),
            13 if self.cancel_enabled => self.do_cancel_session(),
            13 => self.do_pump(),
            14 => self.do_park_redline(),
            15 => self.do_resolve_redline(),
            16 | 17 => self.do_replay_stale(),
            18 => self.do_revise_dag(),
            _ => self.do_restart(),
        }
    }

    /// Deterministic quiescence drive: every queued item is started and
    /// completed, in FIFO order, without fault injection. Bounded so a
    /// stranded item is reported instead of hanging.
    fn drain_to_quiescence(&mut self) -> Result<(), ChaosFailure> {
        let limit = self.nodes.len() * 12 + 64;
        for _ in 0..limit {
            if self.is_settled() {
                return Ok(());
            }
            // Nothing left that a delivery could still start: stop re-offering a
            // stranded item forever so the reporter can name it.
            let progress_possible = self
                .nodes
                .values()
                .any(|n| !n.state.is_settled_or_poisoned() && !self.stranded.contains(&n.node_id));
            if !progress_possible {
                return Ok(());
            }
            while !self.pending_spawns.is_empty() {
                let command = self.pending_spawns.remove(0);
                if self.stranded.contains(&command.node_id) {
                    continue;
                }
                if self
                    .live_by_key
                    .contains_key(&command.spawn_idempotency_key)
                {
                    continue;
                }
                let conv = format!("conv-{}-r{}", command.node_id, command.dag_revision);
                let attempt = format!("attempt-{}-drain", command.node_id);
                if mark_worker_running(&mut self.nodes, &command.node_id, conv, attempt, self.clock)
                    .is_ok()
                {
                    self.live_by_key.insert(
                        command.spawn_idempotency_key.clone(),
                        command.node_id.clone(),
                    );
                }
            }
            let running: Vec<String> = self
                .nodes
                .values()
                .filter(|n| matches!(n.state, TaskNodeState::Running { .. }))
                .map(|n| n.node_id.clone())
                .collect();
            for node_id in running {
                let _ = on_worker_code_complete(
                    &mut self.nodes,
                    &node_id,
                    Some(format!("cp-drain-{node_id}")),
                    self.clock,
                );
            }
            let verifying: Vec<String> = self
                .nodes
                .values()
                .filter(|n| matches!(n.state, TaskNodeState::Verifying { .. }))
                .map(|n| n.node_id.clone())
                .collect();
            for node_id in verifying {
                let revision = self.revision;
                let sha = format!("sha-{node_id}-r{revision}");
                let conv = format!("conv-{node_id}-r{revision}");
                match on_worker_verified_success(
                    &self.project,
                    revision,
                    &mut self.nodes,
                    &node_id,
                    conv,
                    Some(sha.clone()),
                    self.max_parallel_slots,
                    self.clock,
                ) {
                    Ok(effects) => {
                        self.record_landing(&node_id, &sha);
                        self.accept_effects(effects, "drain:verified_success")?;
                    }
                    Err(_) => {}
                }
            }
            // Owner decisions still owed must be resolved, or the item is
            // stranded behind a gate nobody will open.
            while let Some(node_id) = self.pending_redlines.first().cloned() {
                self.pending_redlines.remove(0);
                self.parked.remove(&node_id);
                let revision = self.revision;
                let resolution = RedlineNodeResolution::ProceedWithOption {
                    chosen_label: "drain".into(),
                };
                if let Ok(effects) = apply_redline_resolution_to_dag(
                    &self.project,
                    revision,
                    &mut self.nodes,
                    &node_id,
                    resolution,
                    self.max_parallel_slots,
                    self.clock,
                ) {
                    self.accept_effects(effects, "drain:redline")?;
                }
            }
            self.reconcile_live();
            self.do_pump()?;
            self.clock = self.clock.saturating_add(DEFAULT_WORKER_LEASE_TTL_MS + 1);
            self.do_sweep()?;
            let _ = evaluate_coordinator_wake_if_settled(self.revision, &self.nodes);
        }
        Ok(())
    }

    fn run(&mut self, ticks: usize) -> Result<(), ChaosFailure> {
        self.reconcile_live();
        self.check()?;
        self.do_pump()?;
        for _ in 0..ticks {
            self.step()?;
        }
        self.drain_to_quiescence()?;
        self.reconcile_live();
        self.final_check()
    }

    fn report(&self, ticks: usize) -> ChaosReport {
        ChaosReport {
            seed: self.seed,
            fingerprint: self.fingerprint(),
            ticks,
            spawn_commands: self.spawn_census.values().sum(),
            duplicate_spawns_deduped: self.duplicate_spawns_deduped,
            landings: self.landings.values().sum(),
            wakes: self.wake_log.len(),
            requeues: self.requeues,
            max_retry_observed: self
                .nodes
                .values()
                .map(|n| n.retry_count)
                .max()
                .unwrap_or_default(),
            terminal_nodes: self
                .nodes
                .values()
                .filter(|n| n.state.is_settled_or_poisoned())
                .count(),
            redline_parks: self.redline_parks,
            stale_replays: self.stale_replays,
            cancels: self.cancels,
            stale_deliveries: self.stale_deliveries,
            terminal_wakes: self
                .wake_log
                .iter()
                .filter(|w| matches!(w, CoordinatorWakeSignal::DagAllTerminal { .. }))
                .count(),
            exhausted_wakes: self
                .wake_log
                .iter()
                .filter(|w| matches!(w, CoordinatorWakeSignal::NodeExhaustedRetries { .. }))
                .count(),
        }
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Fixed DAG fixture. Node `n{i}` writes `packages/mod{i}/src` and reads
/// `packages/mod{i-1}/src`, so every dependency edge carries real data flow
/// (the compiler rejects spurious serial edges). `gate` is a read-only
/// acceptance node that depends on every producer.
fn build_specs(node_count: usize) -> Vec<NodeInputSpec> {
    let producers = node_count.max(3) - 1;
    let mut specs = Vec::new();
    for i in 0..producers {
        let reads: Vec<String> = if i == 0 {
            vec!["contracts/".into()]
        } else {
            vec![format!("packages/mod{}/src", i - 1)]
        };
        let depends_on: Vec<String> = if i == 0 {
            Vec::new()
        } else {
            vec![format!("n{}", i - 1)]
        };
        specs.push(NodeInputSpec {
            node_id: format!("n{i}"),
            title: format!("module {i}"),
            prompt_spec: format!("Implement module {i}"),
            depends_on,
            read_scopes: reads,
            write_scopes: vec![format!("packages/mod{i}/src")],
            allow_repo_wide_write: false,
            allow_barrier_dep: false,
            acceptance_checks: vec!["cargo test".into()],
            model: None,
            max_retries: 1,
        });
    }
    // A second independent root so cancellation has a subtree to retract and
    // the frontier has more than one ready node at a time.
    specs.push(NodeInputSpec {
        node_id: "side".into(),
        title: "side task".into(),
        prompt_spec: "Implement the independent side task".into(),
        depends_on: Vec::new(),
        read_scopes: vec!["contracts/".into()],
        write_scopes: vec!["packages/side/src".into()],
        allow_repo_wide_write: false,
        allow_barrier_dep: false,
        acceptance_checks: vec!["cargo test".into()],
        model: None,
        max_retries: 2,
    });
    // Read-only acceptance gate over every producer's output.
    let mut gate_reads: Vec<String> = (0..producers)
        .map(|i| format!("packages/mod{i}/src"))
        .collect();
    gate_reads.push("packages/side/src".into());
    specs.push(NodeInputSpec {
        node_id: "gate".into(),
        title: "acceptance gate".into(),
        prompt_spec: "Verify every module".into(),
        depends_on: (0..producers)
            .map(|i| format!("n{i}"))
            .chain(std::iter::once("side".to_owned()))
            .collect(),
        read_scopes: gate_reads,
        write_scopes: Vec::new(),
        allow_repo_wide_write: false,
        allow_barrier_dep: false,
        acceptance_checks: vec!["cargo test --workspace".into()],
        model: None,
        max_retries: 1,
    });
    specs
}

fn run_scenario(scenario: &Scenario) -> Result<ChaosReport, ChaosFailure> {
    let mut harness = Harness::new(scenario);
    harness.run(scenario.ticks)?;
    Ok(harness.report(scenario.ticks))
}

fn seed_from_env(default: u64) -> u64 {
    match std::env::var("TOFU_CHAOS_SEED") {
        Ok(raw) => {
            let trimmed = raw.trim();
            if let Some(hex) = trimmed.strip_prefix("0x") {
                u64::from_str_radix(hex, 16).expect("TOFU_CHAOS_SEED hex")
            } else {
                trimmed.parse().expect("TOFU_CHAOS_SEED decimal")
            }
        }
        Err(_) => default,
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────

/// The gate: many seeds, every invariant, one run.
#[test]
fn soak_holds_every_invariant_across_seeds() {
    let base = seed_from_env(0x5EED_0001);
    let mut reports = Vec::new();
    for offset in 0..24u64 {
        let scenario = Scenario::soak(base.wrapping_add(offset));
        match run_scenario(&scenario) {
            Ok(report) => reports.push(report),
            Err(failure) => panic!("{failure}"),
        }
    }
    assert_eq!(reports.len(), 24);
    // The soak must actually do work, not settle trivially.
    let total_spawns: usize = reports.iter().map(|r| r.spawn_commands).sum();
    let total_landings: usize = reports.iter().map(|r| r.landings).sum();
    assert!(
        total_spawns >= 24 * 5,
        "the soak emitted only {total_spawns} spawn commands across 24 seeds"
    );
    assert!(
        total_landings >= 24 * 3,
        "the soak landed only {total_landings} commits across 24 seeds"
    );
    assert!(
        reports.iter().all(|r| r.terminal_nodes == 7 && r.wakes > 0),
        "every seed must drive the DAG to a fully settled state with a wake"
    );
    // At-least-once delivery must have produced genuine duplicate spawns that
    // the idempotency key then absorbed; otherwise I3 is untested.
    let deduped: usize = reports.iter().map(|r| r.duplicate_spawns_deduped).sum();
    assert!(
        deduped > 0,
        "no duplicate spawn delivery occurred, so I3_IDEMPOTENT_SPAWN was never exercised"
    );
    // Every remaining invariant needs a witness, or it passes vacuously.
    let sum = |pick: fn(&ChaosReport) -> usize| reports.iter().map(pick).sum::<usize>();
    let parks = sum(|r| r.redline_parks);
    let replays = sum(|r| r.stale_replays);
    let cancels = sum(|r| r.cancels);
    let retries = sum(|r| usize::from(r.max_retry_observed));
    let stale = sum(|r| r.stale_deliveries);
    let terminal_wakes = sum(|r| r.terminal_wakes);
    let exhausted_wakes = sum(|r| r.exhausted_wakes);
    let requeues = sum(|r| r.requeues);
    assert!(parks > 0, "I11 never exercised: no redline gate was opened");
    assert!(
        replays > 0,
        "I5 never exercised: no settled node received a re-delivered worker report"
    );
    assert!(cancels > 0, "owner retraction never happened");
    assert!(
        retries > 0,
        "I7 never exercised: no node ever consumed a retry"
    );
    assert!(
        stale > 0,
        "no superseded revision effect was ever delivered"
    );
    assert!(
        terminal_wakes > 0 && exhausted_wakes > 0,
        "I9 never exercised both wake kinds: {terminal_wakes} settled, {exhausted_wakes} exhausted"
    );
    assert!(
        requeues > 0,
        "the watchdog never reclaimed a stalled worker, so restart recovery is untested"
    );

    // One aggregate fingerprint covers the whole soak, so two CI runs of the
    // same seeds can be compared as a single value.
    let mut aggregate = Sha256::new();
    for report in &reports {
        aggregate.update(report.fingerprint.as_bytes());
    }
    let aggregate = hex_lower(&aggregate.finalize());
    let ticks: usize = reports.iter().map(|r| r.ticks).sum();
    println!(
        "coordination chaos soak: seeds={} ticks={} spawns={total_spawns} landings={total_landings} \
         dedupes={deduped} parks={parks} replays={replays} cancels={cancels} requeues={requeues} \
         stale={stale} fingerprint={aggregate}",
        reports.len(),
        ticks,
    );
    // Guard the determinism contract at the aggregate level too: the same seed
    // set must reproduce this exact value.
    let mut again = Sha256::new();
    for offset in 0..24u64 {
        let scenario = Scenario::soak(base.wrapping_add(offset));
        again.update(
            run_scenario(&scenario)
                .expect("re-run must agree")
                .fingerprint
                .as_bytes(),
        );
    }
    assert_eq!(
        hex_lower(&again.finalize()),
        aggregate,
        "the soak is not deterministic: two runs of the same seeds diverged"
    );
}

/// Same seed ⇒ byte-identical trace fingerprint (twice, in one process).
#[test]
fn same_seed_replays_an_identical_trace() {
    let seed = seed_from_env(0x5EED_0A11);
    let scenario = Scenario::soak(seed);
    let first = run_scenario(&scenario).expect("first run");
    let second = run_scenario(&scenario).expect("second run");
    assert_eq!(
        first, second,
        "the same seed must produce an identical run: fingerprint {} vs {}",
        first.fingerprint, second.fingerprint
    );
    assert_eq!(first.fingerprint.len(), 64);
}

/// Different seeds ⇒ different traces. Guards against a harness that "passes"
/// because it never explores anything.
#[test]
fn different_seeds_explore_different_traces() {
    let first = run_scenario(&Scenario::soak(0x5EED_0A11)).expect("seed a");
    let second = run_scenario(&Scenario::soak(0x5EED_0A12)).expect("seed b");
    assert_ne!(
        first.fingerprint, second.fingerprint,
        "adjacent seeds produced an identical trace; the RNG is not driving the run"
    );
}

// ── Reverse controls: the harness must fail when a real defect is injected ──

#[test]
fn reverse_control_dropped_delivery_trips_no_vanishing() {
    let seed = 0x5EED_0BAD;
    // Owner retraction is held back: a permanently undeliverable item must be
    // reported as vanished, not quietly absorbed by an unrelated cancellation.
    let scenario = Scenario::without_retraction(seed, Sabotage::DropOneDelivery);
    // The same seed and the same actions without the injected defect must pass,
    // so the failure is attributable to the fault and not to the seed.
    run_scenario(&Scenario::without_retraction(seed, Sabotage::None))
        .expect("control run of the same seed must pass");

    let failure = run_scenario(&scenario).expect_err("a lost delivery must fail the harness");
    let message = failure.to_string();
    assert_eq!(failure.invariant, I6_NO_VANISHING);
    assert!(
        message.contains(I6_NO_VANISHING),
        "the failure must name the invariant, got: {message}"
    );
    assert!(
        message.contains(&format!("seed=0x{seed:016x}")),
        "the failure must name the minimal repro seed, got: {message}"
    );
    assert!(
        message.contains("TOFU_CHAOS_SEED=0x"),
        "the failure must print a copy-paste repro command, got: {message}"
    );
    assert!(
        message.contains("never reached a terminal"),
        "the failure must name the stranded item, got: {message}"
    );
    println!("reverse control (dropped delivery) →\n{failure}");
}

#[test]
fn reverse_control_duplicate_landing_trips_exactly_once() {
    let seed = 0x5EED_0CAD;
    let scenario = Scenario::without_retraction(seed, Sabotage::DuplicateOneLanding);
    run_scenario(&Scenario::without_retraction(seed, Sabotage::None))
        .expect("control run of the same seed must pass");

    let failure = run_scenario(&scenario).expect_err("a duplicated landing must fail the harness");
    let message = failure.to_string();
    assert_eq!(failure.invariant, I4_LANDING_EXACTLY_ONCE);
    assert!(
        message.contains(I4_LANDING_EXACTLY_ONCE) && message.contains("landed 2 times"),
        "the failure must name the invariant and the count, got: {message}"
    );
    assert!(
        message.contains(&format!("seed=0x{seed:016x}")),
        "the failure must name the minimal repro seed, got: {message}"
    );
    println!("reverse control (duplicate landing) →\n{failure}");
}

/// The invariant table is the contract; a silent typo would make a report
/// unrecognisable, so the names are asserted literally.
#[test]
fn invariant_names_are_the_documented_set() {
    assert_eq!(
        ALL_INVARIANTS,
        [
            "I1_NO_PANIC",
            "I2_SLOT_CEILING",
            "I3_IDEMPOTENT_SPAWN",
            "I4_LANDING_EXACTLY_ONCE",
            "I5_TERMINAL_ABSORBING",
            "I6_NO_VANISHING",
            "I7_BOUNDED_RETRY",
            "I8_BOUNDED_WORK",
            "I9_WAKE_WITNESSED",
            "I10_NO_ORPHAN_RUNNING",
            "I11_OWNER_GATE_HELD",
        ]
    );
}
