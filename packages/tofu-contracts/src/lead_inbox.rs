//! Unified level-triggered durable Lead Inbox contract.
//!
//! Replaces push-per-event wake storms (which blasted `turn.create_pair` /
//! `queue.enqueue` for every individual worker settlement, watch transition,
//! relay, and board event) with:
//!
//! 1. **Semantic coalescing**: events sharing `(owner_user_id, target_conv_id, semantic_key)`
//!    fold into ONE durable `lead.inbox.v1` record with an incrementing `coalescedCount`.
//! 2. **Level-triggered single dirty-bit wake**: at most ONE pending
//!    `lead-inbox-wake:{target_conv_id}` queue item exists for an idle Lead, and
//!    zero wake probes are issued while the Lead already has an active job.
//! 3. **Single structured digest per Turn**: at Turn start, all `unread` items
//!    are atomically drained, marked `consumed` with `consumedByTurnId`, and
//!    formatted into one deterministic priority-grouped digest.

#![forbid(unsafe_code)]

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Owner-scoped storage namespace for durable Lead Inbox items.
pub const LEAD_INBOX_NAMESPACE: &str = "lead.inbox.v1";

/// Deterministic queue-item ID prefix for coalesced level-triggered Lead wakes.
pub const LEAD_INBOX_WAKE_QUEUE_PREFIX: &str = "lead-inbox-wake:";

/// Durable item state before a Lead Turn drains the item.
pub const LEAD_INBOX_STATE_UNREAD: &str = "unread";

/// Durable item state after a Lead Turn drains the item.
pub const LEAD_INBOX_STATE_CONSUMED: &str = "consumed";

/// Canonical event families routed into a Lead / Watchdog inbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeadInboxKind {
    WorkerSettled,
    ProjectMessage,
    ReportRelay,
    QuestionRelay,
    WatchEvent,
    BoardAttention,
    LeadBlocked,
    ScopedDirective,
    SchedulerWake,
}

impl LeadInboxKind {
    pub const ALL: [Self; 9] = [
        Self::WorkerSettled,
        Self::ProjectMessage,
        Self::ReportRelay,
        Self::QuestionRelay,
        Self::WatchEvent,
        Self::BoardAttention,
        Self::LeadBlocked,
        Self::ScopedDirective,
        Self::SchedulerWake,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::WorkerSettled => "worker_settled",
            Self::ProjectMessage => "project_message",
            Self::ReportRelay => "report_relay",
            Self::QuestionRelay => "question_relay",
            Self::WatchEvent => "watch_event",
            Self::BoardAttention => "board_attention",
            Self::LeadBlocked => "lead_blocked",
            Self::ScopedDirective => "scoped_directive",
            Self::SchedulerWake => "scheduler_wake",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "worker_settled" => Some(Self::WorkerSettled),
            "project_message" => Some(Self::ProjectMessage),
            "report_relay" => Some(Self::ReportRelay),
            "question_relay" => Some(Self::QuestionRelay),
            "watch_event" => Some(Self::WatchEvent),
            "board_attention" => Some(Self::BoardAttention),
            "lead_blocked" => Some(Self::LeadBlocked),
            "scoped_directive" => Some(Self::ScopedDirective),
            "scheduler_wake" => Some(Self::SchedulerWake),
            _ => None,
        }
    }

    /// Deterministic ascending priority (smaller number = higher urgency).
    pub fn default_priority(self) -> i64 {
        match self {
            Self::QuestionRelay => 10,
            Self::LeadBlocked => 20,
            Self::WorkerSettled => 30,
            Self::WatchEvent => 40,
            Self::ScopedDirective => 50,
            Self::ProjectMessage => 55,
            Self::BoardAttention => 60,
            Self::ReportRelay => 70,
            Self::SchedulerWake => 80,
        }
    }

    /// Canonical digest section label for deterministic Turn injection.
    pub fn digest_group(self) -> &'static str {
        match self {
            Self::QuestionRelay => "Decision/Question",
            Self::LeadBlocked => "Lead Blocked / Fault",
            Self::WorkerSettled => "Worker Settlements",
            Self::WatchEvent => "Watch Events",
            Self::ProjectMessage
            | Self::ScopedDirective
            | Self::BoardAttention
            | Self::SchedulerWake => "Project Messages & Directives",
            Self::ReportRelay => "Reports",
        }
    }
}

/// Ordered digest section headings matching priority precedence.
const DIGEST_SECTION_ORDER: [&str; 6] = [
    "Decision/Question",
    "Lead Blocked / Fault",
    "Worker Settlements",
    "Watch Events",
    "Project Messages & Directives",
    "Reports",
];

/// One durable, semantically coalesced Lead Inbox record stored under
/// [`LEAD_INBOX_NAMESPACE`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeadInboxItem {
    pub owner_user_id: i64,
    pub target_conv_id: String,
    pub semantic_key: String,
    pub kind: LeadInboxKind,
    pub priority: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_conv_id: Option<String>,
    #[serde(default)]
    pub subject_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub payload: Value,
    pub coalesced_count: u64,
    pub first_seen_ms: i64,
    pub last_seen_ms: i64,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consumed_by_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consumed_at_ms: Option<i64>,
}

impl LeadInboxItem {
    /// Returns `true` when this item is waiting to be drained into a Lead Turn.
    pub fn is_unread(&self) -> bool {
        self.state == LEAD_INBOX_STATE_UNREAD
    }

    /// Deterministic record key for this item inside [`LEAD_INBOX_NAMESPACE`].
    pub fn record_key(&self) -> String {
        lead_inbox_record_key(self.owner_user_id, &self.target_conv_id, &self.semantic_key)
    }
}

/// Prefix matching every Lead Inbox record owned by `owner_user_id`.
pub fn lead_inbox_owner_prefix(owner_user_id: i64) -> String {
    format!("{owner_user_id}:")
}

/// Prefix matching every Lead Inbox record for one `(owner_user_id, target_conv_id)`.
pub fn lead_inbox_target_prefix(owner_user_id: i64, target_conv_id: &str) -> String {
    format!("{owner_user_id}:{}:", target_conv_id.trim())
}

/// Deterministic 24-hex SHA-256 prefix (96 bits) for semantic key hashing.
pub fn sha256_prefix_24(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(24);
    for byte in &digest[..12] {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Deterministic durable record key `{owner}:{target_conv}:{sha256_prefix(semantic_key)}`.
///
/// Guarantees that repeated events with the same semantic key overwrite and
/// coalesce onto ONE single durable record with an incremented `coalesced_count`.
pub fn lead_inbox_record_key(
    owner_user_id: i64,
    target_conv_id: &str,
    semantic_key: &str,
) -> String {
    format!(
        "{owner_user_id}:{}:{}",
        target_conv_id.trim(),
        sha256_prefix_24(semantic_key.trim())
    )
}

/// Deterministic single dirty-bit wake queue ID for `target_conv_id`.
pub fn lead_inbox_wake_queue_id(target_conv_id: &str) -> String {
    format!("{LEAD_INBOX_WAKE_QUEUE_PREFIX}{}", target_conv_id.trim())
}

/// Returns `true` when `queue_id` is a coalesced Lead Inbox wake item.
pub fn is_lead_inbox_wake_queue_id(queue_id: &str) -> bool {
    queue_id.starts_with(LEAD_INBOX_WAKE_QUEUE_PREFIX)
}

/// Format drained unread Lead Inbox items into one deterministic, priority-grouped
/// Turn digest. Returns an empty string when `items` is empty.
pub fn format_lead_inbox_digest(items: &[LeadInboxItem]) -> String {
    if items.is_empty() {
        return String::new();
    }

    let mut sorted: Vec<&LeadInboxItem> = items.iter().collect();
    sorted.sort_by(|a, b| {
        (a.priority, a.last_seen_ms, a.semantic_key.as_str()).cmp(&(
            b.priority,
            b.last_seen_ms,
            b.semantic_key.as_str(),
        ))
    });

    let total_items = sorted.len();
    let total_events: u64 = sorted
        .iter()
        .map(|item| item.coalesced_count.max(1))
        .fold(0u64, u64::saturating_add);

    let mut out = String::new();
    if total_events > total_items as u64 {
        let _ = writeln!(
            &mut out,
            "[Lead Inbox Digest: {total_items} item(s) coalesced from {total_events} event(s)]"
        );
    } else {
        let _ = writeln!(&mut out, "[Lead Inbox Digest: {total_items} item(s)]");
    }

    for section in DIGEST_SECTION_ORDER {
        let group: Vec<&LeadInboxItem> = sorted
            .iter()
            .copied()
            .filter(|item| item.kind.digest_group() == section)
            .collect();
        if group.is_empty() {
            continue;
        }
        let _ = writeln!(&mut out, "\n## {section} ({})", group.len());
        for item in group {
            let mut meta_parts = Vec::new();
            if !item.subject_id.trim().is_empty() {
                meta_parts.push(format!("subject={}", item.subject_id.trim()));
            }
            if let Some(src) = item
                .source_conv_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                meta_parts.push(format!("from={src}"));
            }
            let coalesced_badge = if item.coalesced_count > 1 {
                format!(" [x{} coalesced]", item.coalesced_count)
            } else {
                String::new()
            };
            let title = if item.title.trim().is_empty() {
                item.semantic_key.trim()
            } else {
                item.title.trim()
            };
            if meta_parts.is_empty() {
                let _ = writeln!(
                    &mut out,
                    "- [{}] {title}{coalesced_badge}",
                    item.kind.as_str()
                );
            } else {
                let _ = writeln!(
                    &mut out,
                    "- [{}] {title} ({}){coalesced_badge}",
                    item.kind.as_str(),
                    meta_parts.join(", ")
                );
            }
            let summary = item.summary.trim();
            if !summary.is_empty() {
                let _ = writeln!(&mut out, "  {summary}");
            }
        }
    }

    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_item(
        kind: LeadInboxKind,
        semantic_key: &str,
        title: &str,
        summary: &str,
        coalesced_count: u64,
        last_seen_ms: i64,
    ) -> LeadInboxItem {
        LeadInboxItem {
            owner_user_id: 7,
            target_conv_id: "conv-router".into(),
            semantic_key: semantic_key.into(),
            kind,
            priority: kind.default_priority(),
            source_conv_id: Some("conv-worker-1".into()),
            subject_id: "sub-1".into(),
            title: title.into(),
            summary: summary.into(),
            payload: json!({"ok": true}),
            coalesced_count,
            first_seen_ms: 1_000,
            last_seen_ms,
            state: LEAD_INBOX_STATE_UNREAD.into(),
            consumed_by_turn_id: None,
            consumed_at_ms: None,
        }
    }

    #[test]
    fn record_key_is_deterministic_owner_scoped_and_collision_resistant() {
        let k1 = lead_inbox_record_key(42, "conv-lead", "watch:w1:conv-w:failed");
        let k2 = lead_inbox_record_key(42, "conv-lead", "watch:w1:conv-w:failed");
        let k3 = lead_inbox_record_key(42, "conv-lead", "watch:w1:conv-w:waiting_for_user");
        let k_other_owner = lead_inbox_record_key(99, "conv-lead", "watch:w1:conv-w:failed");

        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
        assert_ne!(k1, k_other_owner);
        assert!(k1.starts_with(&lead_inbox_target_prefix(42, "conv-lead")));
        assert!(k1.starts_with(&lead_inbox_owner_prefix(42)));
        assert_eq!(k1.len(), "42:conv-lead:".len() + 24);
    }

    #[test]
    fn wake_queue_id_roundtrips_prefix() {
        let qid = lead_inbox_wake_queue_id("conv-router-1");
        assert_eq!(qid, "lead-inbox-wake:conv-router-1");
        assert!(is_lead_inbox_wake_queue_id(&qid));
        assert!(!is_lead_inbox_wake_queue_id("q:abc123"));
    }

    #[test]
    fn kind_parse_and_roundtrip_cover_all_variants() {
        for kind in LeadInboxKind::ALL {
            assert_eq!(LeadInboxKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(LeadInboxKind::parse("unknown_kind"), None);
    }

    #[test]
    fn digest_groups_by_priority_and_displays_coalesced_counts() {
        assert_eq!(format_lead_inbox_digest(&[]), "");

        let items = vec![
            sample_item(
                LeadInboxKind::ReportRelay,
                "report:r1",
                "Daily summary",
                "All benchmarks green",
                1,
                5_000,
            ),
            sample_item(
                LeadInboxKind::QuestionRelay,
                "question:q1",
                "Approve migration?",
                "Needs owner sign-off",
                3,
                4_000,
            ),
            sample_item(
                LeadInboxKind::LeadBlocked,
                "blocked:b1",
                "Missing credentials",
                "API key expired",
                2,
                3_000,
            ),
            sample_item(
                LeadInboxKind::WorkerSettled,
                "worker:w1",
                "Track B tests passed",
                "128 tests ok",
                1,
                2_000,
            ),
            sample_item(
                LeadInboxKind::WatchEvent,
                "watch:cw1:conv-x:failed",
                "Worker conv-x failed",
                "Exit code 1",
                150,
                6_000,
            ),
            sample_item(
                LeadInboxKind::ProjectMessage,
                "msg:m1",
                "Status update",
                "Ready for review",
                1,
                7_000,
            ),
        ];

        let digest = format_lead_inbox_digest(&items);
        assert!(digest.contains("6 item(s) coalesced from 158 event(s)"));
        let idx_q = digest.find("## Decision/Question (1)").unwrap();
        let idx_b = digest.find("## Lead Blocked / Fault (1)").unwrap();
        let idx_w = digest.find("## Worker Settlements (1)").unwrap();
        let idx_we = digest.find("## Watch Events (1)").unwrap();
        let idx_m = digest.find("## Project Messages & Directives (1)").unwrap();
        let idx_r = digest.find("## Reports (1)").unwrap();
        assert!(
            idx_q < idx_b && idx_b < idx_w && idx_w < idx_we && idx_we < idx_m && idx_m < idx_r
        );
        assert!(digest.contains("[x3 coalesced]"));
        assert!(digest.contains("[x2 coalesced]"));
        assert!(digest.contains("[x150 coalesced]"));
        // Single-event items must not print a noisy `[x1 coalesced]` badge.
        assert!(!digest.contains("[x1 coalesced]"));
    }

    #[test]
    fn item_serde_uses_camel_case_wire_contract() {
        let item = sample_item(
            LeadInboxKind::WatchEvent,
            "watch:1:c:failed",
            "Failed",
            "boom",
            4,
            2_500,
        );
        let val = serde_json::to_value(&item).unwrap();
        assert_eq!(val["ownerUserId"], 7);
        assert_eq!(val["targetConvId"], "conv-router");
        assert_eq!(val["semanticKey"], "watch:1:c:failed");
        assert_eq!(val["kind"], "watch_event");
        assert_eq!(val["coalescedCount"], 4);
        assert_eq!(val["state"], "unread");
        assert!(val.get("consumedByTurnId").is_none());
        let roundtrip: LeadInboxItem = serde_json::from_value(val).unwrap();
        assert_eq!(roundtrip, item);
    }
}
