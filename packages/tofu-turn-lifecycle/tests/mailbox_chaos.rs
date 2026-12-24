//! Deterministic chaos harness for the project mailbox append protocol.
//!
//! The owner-visible promise this file guards is narrow and absolute: a
//! message that the coordinator reports as appended exists exactly once, a
//! replay of the same idempotency key returns the same receipt instead of a
//! second message, and a refusal is typed rather than silent. The append path
//! is a ticket/locator/arrival-slot protocol over a versioned CAS store, so
//! the realistic faults are the store's: a CAS that loses the race, an
//! acknowledgment lost after the write committed, and a redelivered request.
//!
//! Faults are injected by the harness through the same `MailboxStore` port the
//! production adapter implements. Nothing here reaches a real database, a real
//! clock, or a network. Rate knobs are simulation parameters of this file; they
//! are not product configuration.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_turn_lifecycle::{
    project_domain,
    project_mailbox_write::{self, MailboxStore},
};

// ── Invariant names ───────────────────────────────────────────────────────

/// One arrival slot per message id: a redelivered request never writes a
/// second copy of the same owner-visible message.
const M1_EXACTLY_ONCE: &str = "M1_EXACTLY_ONCE";
/// Replaying an idempotency key returns the receipt of the original message.
const M2_IDEMPOTENT_RECEIPT: &str = "M2_IDEMPOTENT_RECEIPT";
/// A receipt the caller was told to trust is readable at its arrival slot and
/// still carries the body that was prepared.
const M3_NO_VANISHING: &str = "M3_NO_VANISHING";
/// Every refusal names a condition, and a refusal never leaves a partial row
/// behind for that message id.
const M4_TYPED_REFUSAL: &str = "M4_TYPED_REFUSAL";

const ALL_INVARIANTS: [&str; 4] = [
    M1_EXACTLY_ONCE,
    M2_IDEMPOTENT_RECEIPT,
    M3_NO_VANISHING,
    M4_TYPED_REFUSAL,
];

// ── Deterministic RNG ─────────────────────────────────────────────────────

/// SplitMix64. Deliberately local: the harness must not depend on a crate
/// version to keep a failing seed reproducible.
#[derive(Debug, Clone, Copy)]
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

    /// True with probability `permille / 1000`.
    fn permille(&mut self, permille: u64) -> bool {
        permille > 0 && self.next_u64() % 1000 < permille
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next_u64() % bound as u64) as usize
    }
}

// ── Fault-injecting store ─────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
struct StoreError {
    code: String,
    detail: String,
}

impl StoreError {
    fn new(code: &str, detail: &str) -> Self {
        Self {
            code: code.to_owned(),
            detail: detail.to_owned(),
        }
    }
}

/// How the store misbehaves. All rates are per-mille.
#[derive(Debug, Clone, Copy, Default)]
struct Faults {
    /// A compare-and-set loses the race even though nobody else wrote.
    cas_conflict_permille: u64,
    /// Lose acknowledgments on arrival writes in the seeded scenarios.
    lost_ack_permille: u64,
    /// Reject the first arrival writes before they commit.
    busy_arrival_writes: usize,
    /// Fail reads of a committed message locator during recovery.
    busy_locator_reads: usize,
    /// A reader indexes the original in segment zero before our claim CAS.
    segment_wins_claim: bool,
    /// Drop the response to every committed write, including tickets and locators.
    lose_all_commit_acks: bool,
    /// Every compare-and-set loses: the retry budget must run out cleanly.
    permanent_conflict: bool,
}

#[derive(Debug, Clone)]
struct Ledger {
    rows: BTreeMap<(String, String), (u64, Value)>,
    commands: BTreeMap<String, u64>,
    faults: Faults,
    rng: ChaosRng,
    notes: Vec<String>,
}

struct ChaosStore {
    ledger: Mutex<Ledger>,
}

impl ChaosStore {
    fn new(seed: u64, faults: Faults) -> Self {
        Self {
            ledger: Mutex::new(Ledger {
                rows: BTreeMap::new(),
                commands: BTreeMap::new(),
                faults,
                rng: ChaosRng::new(seed),
                notes: Vec::new(),
            }),
        }
    }

    fn ledger(&self) -> MutexGuard<'_, Ledger> {
        self.ledger.lock().expect("store ledger poisoned")
    }

    fn note(&self, note: impl Into<String>) {
        self.ledger().notes.push(note.into());
    }

    /// Every durable arrival slot holding a real message, keyed by message id.
    fn arrivals(&self) -> BTreeMap<String, Vec<Value>> {
        let mut found: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for ((_, key), (_, value)) in &self.ledger().rows {
            if !key.contains(":arrival:") || value == &json!({"void": true}) {
                continue;
            }
            if let Some(id) = value.get("id").and_then(Value::as_str) {
                found.entry(id.to_owned()).or_default().push(value.clone());
            }
        }
        found
    }
}

impl MailboxStore for ChaosStore {
    type Error = StoreError;

    fn get(&self, namespace: &str, key: &str) -> Result<Value, StoreError> {
        let mut ledger = self.ledger();
        let row = (namespace.to_owned(), key.to_owned());
        if ledger.faults.busy_locator_reads > 0
            && key.contains(":message:")
            && ledger.rows.contains_key(&row)
        {
            ledger.faults.busy_locator_reads -= 1;
            ledger.notes.push(format!("busy:{key}"));
            return Err(StoreError::new("database_busy", "locator read unavailable"));
        }
        Ok(match ledger.rows.get(&row) {
            Some((version, value)) => json!({"version": version, "value": value}),
            None => Value::Null,
        })
    }

    fn put(
        &self,
        namespace: &str,
        key: &str,
        value: &Value,
        expected: Option<u64>,
        command: Option<&str>,
    ) -> Result<Option<Value>, StoreError> {
        if let Some(command) = command {
            if let Some(version) = self.ledger().commands.get(command).copied() {
                return Ok(Some(json!({"version": version})));
            }
        }
        let inject_conflict = expected.is_some() && {
            let mut ledger = self.ledger();
            let faults = ledger.faults;
            faults.permanent_conflict || ledger.rng.permille(faults.cas_conflict_permille)
        };
        if inject_conflict {
            self.note(format!("cas_conflict:{key}"));
            return Ok(None);
        }
        if key.contains(":message:") && self.ledger().faults.segment_wins_claim {
            self.write(namespace, key, &json!({"segment": 0}), Some(0), None)?;
        }
        // Decide arrival faults before writing so each seed is reproducible.
        let lose_ack = key.contains(":arrival:") && {
            let mut ledger = self.ledger();
            if ledger.faults.busy_arrival_writes > 0 {
                ledger.faults.busy_arrival_writes -= 1;
                ledger.notes.push(format!("busy:{key}"));
                return Err(StoreError::new("database_busy", "arrival not written"));
            }
            let permille = ledger.faults.lost_ack_permille;
            ledger.rng.permille(permille)
        };
        let written = self.write(namespace, key, value, expected, command)?;
        if lose_ack || (written.is_some() && self.ledger().faults.lose_all_commit_acks) {
            // Committed, then the caller never learns it: this is the "remains
            // uncertain" path the retry loop exists for.
            self.note(format!("lost_ack:{key}"));
            return Err(StoreError::new(
                "database_busy",
                "acknowledgment lost after the write committed",
            ));
        }
        Ok(written)
    }

    fn retryable(error: &Self::Error) -> bool {
        error.code == "database_busy"
    }

    fn error(&self, code: &str, detail: &str) -> Self::Error {
        StoreError::new(code, detail)
    }
}

impl ChaosStore {
    fn write(
        &self,
        namespace: &str,
        key: &str,
        value: &Value,
        expected: Option<u64>,
        command: Option<&str>,
    ) -> Result<Option<Value>, StoreError> {
        let mut ledger = self.ledger();
        let id = (namespace.to_owned(), key.to_owned());
        let current = ledger.rows.get(&id).map_or(0, |(version, _)| *version);
        if let Some(want) = expected {
            if want != current {
                return Ok(None);
            }
        }
        let version = current + 1;
        ledger.rows.insert(id, (version, value.clone()));
        if let Some(command) = command {
            let command = command.to_owned();
            ledger.commands.insert(command, version);
        }
        Ok(Some(json!({"version": version})))
    }
}

// ── Fixtures ──────────────────────────────────────────────────────────────

fn binding() -> Value {
    json!({"owner": 7, "project": "proj-a", "recipient": "conv-b"})
}

fn prepared(content: &str, idempotency_key: &str) -> Value {
    project_domain::prepare_submit_message(
        "mailbox-key-1",
        "conv-a",
        &json!({"content": content, "idempotency_key": idempotency_key}),
        "",
        "",
        1_700_000_000_000,
        project_mailbox_write::limit("messageChars"),
        project_mailbox_write::limit("messageBytes"),
    )
    .expect("valid prepared message")
}

fn message_id(prepared: &Value) -> String {
    prepared["message_id"]
        .as_str()
        .expect("prepared message id")
        .to_owned()
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

// ── Invariant checks ──────────────────────────────────────────────────────

#[derive(Debug)]
struct ChaosFailure {
    invariant: &'static str,
    seed: u64,
    detail: String,
}

impl std::fmt::Display for ChaosFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "MAILBOX INVARIANT VIOLATED: {} (seed=0x{:016x})\n  {}\n  repro: \
             TOFU_MAILBOX_SEED=0x{:016x} cargo test --locked --offline -p tofu-turn-lifecycle \
             --test mailbox_chaos",
            self.invariant, self.seed, self.detail, self.seed
        )
    }
}

/// One append outcome, as the caller observed it.
enum Outcome {
    Receipt(Value),
    Refused(StoreError),
}

fn append_once(store: &ChaosStore, mailbox: &str, message: &Value) -> Outcome {
    match project_mailbox_write::append(store, mailbox, &binding(), message) {
        Ok(receipt) => Outcome::Receipt(receipt),
        Err(error) => Outcome::Refused(error),
    }
}

// ── Scenario ──────────────────────────────────────────────────────────────

struct Scenario {
    seed: u64,
    mailbox: String,
    messages: usize,
    replays: usize,
    faults: Faults,
}

impl Scenario {
    fn seeded(seed: u64) -> Self {
        Self {
            seed,
            mailbox: "mbx".to_owned(),
            messages: 10,
            replays: 3,
            faults: Faults {
                cas_conflict_permille: 180,
                lost_ack_permille: 220,
                ..Faults::default()
            },
        }
    }
}

/// What one scenario run proved, plus enough numbers to spot a vacuous pass.
struct Report {
    fingerprint: String,
    appends: usize,
    replays: usize,
    deduped: usize,
    refusals: usize,
    conflicts: usize,
    lost_acks: usize,
    landings: usize,
}

fn run_scenario(scenario: &Scenario) -> Result<Report, ChaosFailure> {
    let store = ChaosStore::new(scenario.seed, scenario.faults);
    let mut messages = Vec::new();
    for index in 0..scenario.messages {
        messages.push(prepared(
            &format!("message number {index} of seed {}", scenario.seed),
            &format!("key-{index}"),
        ));
    }

    let mut digest = Sha256::new();
    let mut first_receipt: BTreeMap<String, Value> = BTreeMap::new();
    let mut appends = 0usize;
    let mut deduped = 0usize;
    let mut refusals = 0usize;

    // Replay every message `replays` times, shuffled across messages, so a
    // duplicate request arrives after the original has been confirmed.
    let mut order = Vec::new();
    for round in 0..scenario.replays {
        for index in 0..messages.len() {
            order.push((round, index));
        }
    }
    let mut shuffle = ChaosRng::new(scenario.seed ^ 0xA5A5_5A5A);
    for slot in (1..order.len()).rev() {
        order.swap(slot, shuffle.below(slot + 1));
    }

    for (_, index) in order {
        let message = &messages[index];
        let id = message_id(message);
        let outcome = append_once(&store, &scenario.mailbox, message);
        appends += 1;
        match &outcome {
            Outcome::Receipt(receipt) => {
                // M2: the first confirmed receipt is the contract for every
                // later replay of the same idempotency key.
                match first_receipt.get(&id) {
                    Some(first) => {
                        if first != receipt {
                            return Err(ChaosFailure {
                                invariant: M2_IDEMPOTENT_RECEIPT,
                                seed: scenario.seed,
                                detail: format!(
                                    "message {id} replayed to a different receipt\n    first: {first}\n    again: {receipt}"
                                ),
                            });
                        }
                        deduped += 1;
                    }
                    None => {
                        first_receipt.insert(id.clone(), receipt.clone());
                    }
                }
                // M3: a receipt the caller was told to trust must be the body
                // that was prepared, not a mangled or foreign row.
                if receipt != &message["message"] {
                    return Err(ChaosFailure {
                        invariant: M3_NO_VANISHING,
                        seed: scenario.seed,
                        detail: format!(
                            "message {id} was confirmed with a body that differs from the prepared one\n    prepared: {}\n    receipt:  {receipt}",
                            message["message"]
                        ),
                    });
                }
            }
            Outcome::Refused(error) => {
                refusals += 1;
                // M4: an uncertain append must be nameable, and a retryable
                // refusal must not be a silent success.
                if error.code.trim().is_empty() || error.detail.trim().is_empty() {
                    return Err(ChaosFailure {
                        invariant: M4_TYPED_REFUSAL,
                        seed: scenario.seed,
                        detail: format!("message {id} was refused without naming a condition"),
                    });
                }
                if !matches!(
                    error.code.as_str(),
                    "database_busy" | "database_conflict" | "database_integrity"
                ) {
                    return Err(ChaosFailure {
                        invariant: M4_TYPED_REFUSAL,
                        seed: scenario.seed,
                        detail: format!("message {id} was refused as '{}'", error.code),
                    });
                }
            }
        }
        digest.update(format!("{id}:{}\n", replay_tag(&outcome)).as_bytes());
    }

    let ledger = store.ledger();
    let conflicts = ledger
        .notes
        .iter()
        .filter(|note| note.starts_with("cas_conflict"))
        .count();
    let lost_acks = ledger
        .notes
        .iter()
        .filter(|note| note.starts_with("lost_ack"))
        .count();
    drop(ledger);

    // M1: the durable mailbox holds exactly one copy of every confirmed
    // message, and nothing else.
    let arrivals = store.arrivals();
    let confirmed = first_receipt.len();
    for (id, slots) in &arrivals {
        if slots.len() != 1 {
            return Err(ChaosFailure {
                invariant: M1_EXACTLY_ONCE,
                seed: scenario.seed,
                detail: format!(
                    "message {id} is stored in {} arrival slots instead of one",
                    slots.len()
                ),
            });
        }
        if !first_receipt.contains_key(id) {
            return Err(ChaosFailure {
                invariant: M4_TYPED_REFUSAL,
                seed: scenario.seed,
                detail: format!("message {id} was never confirmed but an arrival slot exists"),
            });
        }
        if slots[0] != first_receipt[id] {
            return Err(ChaosFailure {
                invariant: M3_NO_VANISHING,
                seed: scenario.seed,
                detail: format!("message {id} is stored with a body that differs from its receipt"),
            });
        }
    }
    if arrivals.len() != confirmed {
        return Err(ChaosFailure {
            invariant: M1_EXACTLY_ONCE,
            seed: scenario.seed,
            detail: format!(
                "{confirmed} messages were confirmed but {} arrival slots exist",
                arrivals.len()
            ),
        });
    }

    Ok(Report {
        fingerprint: hex_lower(&digest.finalize()),
        appends,
        replays: appends.saturating_sub(confirmed),
        deduped,
        refusals,
        conflicts,
        lost_acks,
        landings: arrivals.len(),
    })
}

fn replay_tag(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Receipt(receipt) => {
            let body = Json(receipt);
            format!("ok:{body}")
        }
        Outcome::Refused(error) => format!("err:{}:{}", error.code, error.detail),
    }
}

/// `Value` has no `Display`; a stable debug form is enough for the trace digest.
struct Json<'a>(&'a Value);

impl std::fmt::Display for Json<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

fn seed_from_env(default: u64) -> u64 {
    match std::env::var("TOFU_MAILBOX_SEED") {
        Ok(raw) => {
            let trimmed = raw.trim();
            trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
                .map(|hex| u64::from_str_radix(hex, 16))
                .unwrap_or_else(|| trimmed.parse::<u64>())
                .expect("TOFU_MAILBOX_SEED must be a decimal or 0x-prefixed integer")
        }
        Err(_) => default,
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[test]
fn invariant_names_are_the_documented_set() {
    assert_eq!(
        ALL_INVARIANTS,
        [
            "M1_EXACTLY_ONCE",
            "M2_IDEMPOTENT_RECEIPT",
            "M3_NO_VANISHING",
            "M4_TYPED_REFUSAL",
        ]
    );
}

#[test]
fn seeded_replay_chaos_lands_every_message_exactly_once() {
    let base = seed_from_env(0x4D42_5830);
    let mut reports = Vec::new();
    for offset in 0..32u64 {
        let scenario = Scenario::seeded(base.wrapping_add(offset));
        match run_scenario(&scenario) {
            Ok(report) => reports.push(report),
            Err(failure) => panic!("{failure}"),
        }
    }
    let sum = |pick: fn(&Report) -> usize| reports.iter().map(pick).sum::<usize>();
    let appends = sum(|report| report.appends);
    let deduped = sum(|report| report.deduped);
    let refusals = sum(|report| report.refusals);
    let conflicts = sum(|report| report.conflicts);
    let lost_acks = sum(|report| report.lost_acks);
    let landings = sum(|report| report.landings);
    let replays = sum(|report| report.replays);

    // Non-vacuity: the faults must actually have fired, or the invariants
    // above proved nothing.
    assert!(conflicts > 0, "no CAS conflict was ever injected");
    assert!(
        lost_acks > 0,
        "no acknowledgment was ever lost, so the retry path is untested"
    );
    assert!(appends >= 32 * 20, "the soak issued only {appends} appends");
    assert_eq!(
        landings,
        32 * 10,
        "every message of every seed must land exactly once"
    );
    assert!(
        deduped > 0,
        "no replay ever hit an existing receipt, so M2 is untested"
    );
    assert!(
        refusals > 0,
        "no append was ever refused, so the typed-refusal path is untested"
    );

    let mut aggregate = Sha256::new();
    for report in &reports {
        aggregate.update(report.fingerprint.as_bytes());
    }
    let aggregate = hex_lower(&aggregate.finalize());
    println!(
        "mailbox chaos soak: seeds={} appends={appends} landings={landings} replays={replays} \
         dedupes={deduped} refusals={refusals} conflicts={conflicts} lost_acks={lost_acks} \
         fingerprint={aggregate}",
        reports.len()
    );

    // Determinism: the same seeds must reproduce the same aggregate.
    let mut again = Sha256::new();
    for offset in 0..32u64 {
        let scenario = Scenario::seeded(base.wrapping_add(offset));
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
        "the mailbox soak is not deterministic across two runs of the same seeds"
    );
}

#[test]
fn transient_locator_read_after_lost_claim_ack_recovers_the_original_ticket() {
    let store = ChaosStore::new(
        0,
        Faults {
            lose_all_commit_acks: true,
            busy_locator_reads: 1,
            ..Faults::default()
        },
    );
    let message = prepared("worker result", "result-key");
    let receipt = project_mailbox_write::append(&store, "mbx", &binding(), &message)
        .expect("a busy locator read must not strand the claimed ticket");
    assert_eq!(receipt, message["message"]);
    let ns = project_mailbox_write::mailbox_namespace();
    let key = format!("mbx:message:{}", message_id(&message));
    assert!(store.ledger().notes.contains(&format!("busy:{key}")));
    assert_eq!(store.get(ns, &key).unwrap()["value"], json!({"ticket": 1}));
    assert_eq!(store.get(ns, "mbx:tickets").unwrap()["version"], 1);
    assert_eq!(store.get(ns, "mbx:arrival:1").unwrap()["value"], receipt);
}

#[test]
fn busy_locator_read_after_claim_conflict_still_voids_the_losing_ticket() {
    let store = ChaosStore::new(
        0,
        Faults {
            segment_wins_claim: true,
            busy_locator_reads: 1,
            ..Faults::default()
        },
    );
    let ns = project_mailbox_write::mailbox_namespace();
    let message = prepared("worker result", "result-key");
    let mut original = message["message"].clone();
    original["senderTaskId"] = json!("original-task");
    let head = json!({"binding": binding(), "sealed": 0, "messages": [original]});
    store.write(ns, "mbx", &head, Some(0), None).unwrap();

    let receipt = project_mailbox_write::append(&store, "mbx", &binding(), &message).unwrap();
    assert_eq!(receipt, original);
    assert_eq!(store.ledger().faults.busy_locator_reads, 0);
    assert_eq!(store.get(ns, "mbx:tickets").unwrap()["version"], 1);
    assert_eq!(
        store.get(ns, "mbx:arrival:1").unwrap()["value"],
        json!({"void": true})
    );
}

#[test]
fn locator_read_exhaustion_preserves_the_claim_and_last_error() {
    let attempts = project_mailbox_write::limit("casAttempts");
    let store = ChaosStore::new(
        0,
        Faults {
            busy_arrival_writes: 1,
            busy_locator_reads: attempts,
            ..Faults::default()
        },
    );
    let message = prepared("worker result", "result-key");
    let error = project_mailbox_write::append(&store, "mbx", &binding(), &message).unwrap_err();
    assert_eq!(
        error,
        StoreError::new("database_busy", "locator read unavailable")
    );
    // The failed arrival write spent the first attempt.
    assert_eq!(store.ledger().faults.busy_locator_reads, 1);
    store.ledger().faults = Faults::default();
    let ns = project_mailbox_write::mailbox_namespace();
    let key = format!("mbx:message:{}", message_id(&message));
    let claim = store.get(ns, &key).unwrap();
    assert_eq!(claim["value"], json!({"ticket": 1}));
    assert!(store.get(ns, "mbx:arrival:1").unwrap().is_null());
    let receipt = project_mailbox_write::append(&store, "mbx", &binding(), &message).unwrap();
    assert_eq!(receipt, message["message"]);
    assert_eq!(store.get(ns, &key).unwrap(), claim);
    assert_eq!(store.get(ns, "mbx:tickets").unwrap()["version"], 1);
}

#[test]
fn transient_arrival_failure_fills_the_claimed_ticket_without_redelivery() {
    let failures = project_mailbox_write::limit("casAttempts") - 1;
    let store = ChaosStore::new(
        0,
        Faults {
            busy_arrival_writes: failures,
            ..Faults::default()
        },
    );
    let message = prepared("worker result", "result-key");
    let receipt = project_mailbox_write::append(&store, "mbx", &binding(), &message)
        .expect("a transient failure should not strand the claimed ticket");
    assert_eq!(receipt, message["message"]);
    assert_eq!(store.ledger().notes, vec!["busy:mbx:arrival:1"; failures]);
    let ns = project_mailbox_write::mailbox_namespace();
    assert_eq!(store.get(ns, "mbx:tickets").unwrap()["version"], 1);
    assert_eq!(store.get(ns, "mbx:arrival:1").unwrap()["value"], receipt);
}

#[test]
fn arrival_retries_share_the_append_budget_and_preserve_the_claim_on_exhaustion() {
    let attempts = project_mailbox_write::limit("casAttempts");
    let store = ChaosStore::new(
        0,
        Faults {
            lose_all_commit_acks: true,
            busy_arrival_writes: attempts,
            ..Faults::default()
        },
    );
    let first = prepared("first", "first-key");
    let error = project_mailbox_write::append(&store, "mbx", &binding(), &first).unwrap_err();
    assert_eq!(
        error,
        StoreError::new("database_busy", "arrival not written")
    );
    // The lost ticket and locator acknowledgments have already spent two attempts.
    assert_eq!(store.ledger().notes.len(), attempts);
    let ns = project_mailbox_write::mailbox_namespace();
    let key = format!("mbx:message:{}", message_id(&first));
    let claim = store.get(ns, &key).unwrap();
    assert_eq!(claim["value"], json!({"ticket": 1}));
    assert!(store.get(ns, "mbx:arrival:1").unwrap().is_null());

    store.ledger().faults = Faults::default();
    let second = prepared("second", "second-key");
    for message in [&second, &first] {
        let receipt = project_mailbox_write::append(&store, "mbx", &binding(), message).unwrap();
        assert_eq!(receipt, message["message"]);
    }
    assert_eq!(store.get(ns, &key).unwrap(), claim);
    assert_eq!(store.get(ns, "mbx:tickets").unwrap()["version"], 2);
    assert_eq!(
        store.get(ns, "mbx:arrival:1").unwrap()["value"],
        first["message"]
    );
    assert_eq!(
        store.get(ns, "mbx:arrival:2").unwrap()["value"],
        second["message"]
    );
}

#[test]
fn lost_acks_across_all_append_stages_leave_one_confirmed_arrival() {
    let store = ChaosStore::new(
        0,
        Faults {
            lose_all_commit_acks: true,
            ..Faults::default()
        },
    );
    let mut message = prepared("worker result", "stable-key");
    message["message"]["senderTaskId"] = json!("original-task");
    let id = message_id(&message);
    let mut replay = message.clone();
    replay["message"]["senderTaskId"] = json!("retry-task");
    for request in [&message, &replay] {
        let receipt = project_mailbox_write::append(&store, "mbx", &binding(), request)
            .expect("recover the committed writes without a second ticket");
        assert_eq!(receipt, message["message"]);
    }
    assert_eq!(store.arrivals()[&id], [message["message"].clone()]);
    assert_eq!(
        store.ledger().notes,
        [
            "lost_ack:mbx:tickets".to_owned(),
            format!("lost_ack:mbx:message:{id}"),
            "lost_ack:mbx:arrival:1".to_owned(),
        ]
    );
}

#[test]
fn concurrent_appends_of_one_message_land_exactly_once() {
    // Real threads: `MailboxStore` takes `&self`, so this is genuine
    // concurrency on the versioned CAS rather than an interleaved simulation.
    let store = ChaosStore::new(0x1234, Faults::default());
    let message = prepared("concurrent project announcement", "shared-key");
    let id = message_id(&message);
    let store_ref = &store;
    let receipts: Vec<Value> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let message = &message;
                scope.spawn(move || {
                    let mut successes = Vec::new();
                    for _ in 0..4 {
                        if let Ok(receipt) =
                            project_mailbox_write::append(store_ref, "mbx", &binding(), message)
                        {
                            successes.push(receipt);
                        }
                    }
                    successes
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().expect("append thread panicked"))
            .collect()
    });

    assert!(
        !receipts.is_empty(),
        "no concurrent append ever succeeded for {id}"
    );
    let first = &receipts[0];
    for receipt in &receipts {
        assert_eq!(
            receipt, first,
            "concurrent replays of {id} returned different receipts"
        );
    }
    assert_eq!(
        store.arrivals().get(&id).map(Vec::len),
        Some(1),
        "8 threads appended {id} 32 times but it is not stored exactly once"
    );
    assert_eq!(store.arrivals().len(), 1);
}

#[test]
fn permanent_cas_conflict_refuses_without_leaving_a_partial_row() {
    let store = ChaosStore::new(
        0x9999,
        Faults {
            permanent_conflict: true,
            ..Faults::default()
        },
    );
    let message = prepared("uncertain append", "uncertain-key");
    let id = message_id(&message);
    let outcome = append_once(&store, "mbx", &message);
    match outcome {
        Outcome::Receipt(receipt) => {
            panic!("a permanently conflicting CAS confirmed a message: {receipt}")
        }
        Outcome::Refused(error) => {
            assert_eq!(
                error.code, "database_conflict",
                "an exhausted retry budget must report database_conflict, got {:?}",
                error.code
            );
            assert!(
                error.detail.contains("uncertain"),
                "the refusal must say the append is uncertain, got {:?}",
                error.detail
            );
        }
    }
    // M1 under refusal: nothing was written for this id, and the retry budget
    // was bounded rather than spinning.
    assert!(
        !store.arrivals().contains_key(&id),
        "a refused append left an arrival row behind"
    );
    let conflicts = store
        .ledger()
        .notes
        .iter()
        .filter(|note| note.starts_with("cas_conflict"))
        .count();
    let attempts = project_mailbox_write::limit("casAttempts");
    assert!(
        conflicts >= attempts,
        "the retry budget was not consumed: {conflicts} conflicts for {attempts} attempts"
    );
    // Each attempt may touch the locator row and the arrival slot, so the bound
    // is a small multiple of the budget — never a storm.
    assert!(
        conflicts <= 2 * attempts,
        "the append loop kept retrying past its budget: {conflicts} conflicts for {attempts} attempts"
    );
}

#[test]
fn replayed_body_change_is_refused_rather_than_overwritten() {
    let store = ChaosStore::new(0x2222, Faults::default());
    let original = prepared("original body", "stable-key");
    project_mailbox_write::append(&store, "mbx", &binding(), &original).expect("first append");

    // Same idempotency key, different content: the protocol must refuse rather
    // than silently replacing an owner-visible message.
    let mut tampered = original.clone();
    let body = &mut tampered["body"];
    body["content"] = json!("replacement body");
    let outcome = append_once(&store, "mbx", &tampered);
    match outcome {
        Outcome::Receipt(receipt) => panic!("a changed body was accepted: {receipt}"),
        Outcome::Refused(error) => assert_eq!(error.code, "database_integrity"),
    }
    let id = message_id(&original);
    let arrivals = store.arrivals();
    assert_eq!(arrivals.get(&id).map(Vec::len), Some(1));
    assert_eq!(
        arrivals[&id][0], original["message"],
        "the stored message body was mutated by the refused replay"
    );
}
