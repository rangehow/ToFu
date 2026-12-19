//! Venue submission policy evaluation (pure domain).
//! Rules come only from a [`PolicyFile`]; missing/unverified data yields
//! explicit `Unknown` findings, never 0/false.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyStatus { Verified, Unverified, Unknown }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentStatus { Verified, UnverifiedDraft, Unknown }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorRole { First, JointFirst, Coauthor }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionState { Submitted, Withdrawn, Rejected, Accepted, DeskRejected }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRule {
    pub rule_id: String,
    pub label: Option<String>,
    pub limit: Option<u32>,
    #[serde(default)]
    pub counted_roles: Option<Vec<AuthorRole>>,
    #[serde(default)]
    pub counted_states: Option<Vec<SubmissionState>>,
    pub window_cycles: Option<u32>,
    pub status: PolicyStatus,
    pub source_url: Option<String>,
    pub quote: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VenuePolicy {
    pub venue_id: String,
    pub display_name: String,
    pub edition: Option<String>,
    pub status: PolicyStatus,
    pub source_url: Option<String>,
    pub quote: Option<String>,
    #[serde(default)]
    pub rules: Vec<PolicyRule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyFile {
    pub schema: String,
    pub document_status: DocumentStatus,
    #[serde(default)]
    pub venues: Vec<VenuePolicy>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorIdentity {
    pub author_id: String,
    pub orcid: Option<String>,
    pub openreview_email: Option<String>,
}

impl AuthorIdentity {
    fn has_identifier(&self) -> bool {
        self.orcid.as_deref().is_some_and(|s| !s.trim().is_empty())
            || self.openreview_email.as_deref().is_some_and(|s| !s.trim().is_empty())
            || !self.author_id.trim().is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerAuthor {
    /// `orcid:<id>`, `openreview_email:<email>`, or plain author_id.
    pub author_ref: String,
    pub role: AuthorRole,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub venue: String,
    pub cycle: Option<String>,
    pub authors_roles: Vec<LedgerAuthor>,
    pub state: SubmissionState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    LimitExceeded,
    MissingPolicy,
    MissingVenuePolicy,
    MissingAuthorIdentifier,
    MissingRuleData,
    UnverifiedPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyFinding {
    pub kind: FindingKind,
    pub venue: String,
    pub rule_id: Option<String>,
    pub author_id: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorRuleCount {
    pub author_id: String,
    pub rule_id: String,
    pub counted: Option<u32>,
    pub limit: Option<u32>,
    pub remaining: Option<u32>,
    pub status: PolicyStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyEvaluationReport {
    pub venue: String,
    pub counts: Vec<AuthorRuleCount>,
    pub findings: Vec<PolicyFinding>,
}

impl PolicyEvaluationReport {
    pub fn has_unknown(&self) -> bool {
        self.findings.iter().any(|f| {
            matches!(
                f.kind,
                FindingKind::MissingPolicy
                    | FindingKind::MissingVenuePolicy
                    | FindingKind::MissingAuthorIdentifier
                    | FindingKind::MissingRuleData
                    | FindingKind::UnverifiedPolicy
            )
        })
    }
    pub fn has_limit_exceeded(&self) -> bool {
        self.findings.iter().any(|f| f.kind == FindingKind::LimitExceeded)
    }
}

pub fn bundled_policy_file() -> Result<PolicyFile, serde_json::Error> {
    serde_json::from_str(include_str!("venue_submission_policies.json"))
}

fn author_matches(author: &AuthorIdentity, author_ref: &str) -> bool {
    let r = author_ref.trim();
    if r.is_empty() { return false; }
    if let Some(v) = r.strip_prefix("orcid:") {
        return author.orcid.as_deref() == Some(v);
    }
    if let Some(v) = r.strip_prefix("openreview_email:") {
        return author.openreview_email.as_deref() == Some(v);
    }
    author.author_id == r
}

fn venue_matches(entry_venue: &str, venue_id: &str, display_name: &str) -> bool {
    let v = entry_venue.trim();
    v.eq_ignore_ascii_case(venue_id) || v.eq_ignore_ascii_case(display_name)
}

/// Deduplicate authors by strongest identifier (orcid, openreview email, id).
pub fn dedupe_authors(authors: &[AuthorIdentity]) -> Vec<AuthorIdentity> {
    let mut out: Vec<AuthorIdentity> = Vec::new();
    for a in authors {
        let o = a.orcid.as_deref().filter(|s| !s.trim().is_empty());
        let e = a.openreview_email.as_deref().filter(|s| !s.trim().is_empty());
        let dup = out.iter().any(|b| {
            (o.is_some() && b.orcid.as_deref() == o)
                || (e.is_some() && b.openreview_email.as_deref() == e)
                || (o.is_none() && e.is_none()
                    && b.orcid.as_deref().unwrap_or("").trim().is_empty()
                    && b.openreview_email.as_deref().unwrap_or("").trim().is_empty()
                    && b.author_id == a.author_id)
        });
        if !dup { out.push(a.clone()); }
    }
    out
}

/// Evaluate venue submission policy for authors against the historical ledger.
pub fn evaluate_submission(
    policy_file: Option<&PolicyFile>,
    venue: &str,
    authors: &[AuthorIdentity],
    ledger: &[HistoryEntry],
) -> PolicyEvaluationReport {
    let mut findings = Vec::new();
    let mut counts = Vec::new();
    let authors = dedupe_authors(authors);

    let Some(file) = policy_file else {
        findings.push(PolicyFinding {
            kind: FindingKind::MissingPolicy,
            venue: venue.to_string(),
            rule_id: None,
            author_id: None,
            detail: "no policy file supplied".to_string(),
        });
        return PolicyEvaluationReport { venue: venue.to_string(), counts, findings };
    };

    let Some(vp) = file.venues.iter()
        .find(|v| venue_matches(venue, &v.venue_id, &v.display_name))
    else {
        findings.push(PolicyFinding {
            kind: FindingKind::MissingVenuePolicy,
            venue: venue.to_string(),
            rule_id: None,
            author_id: None,
            detail: format!("venue {venue:?} not present in policy file"),
        });
        return PolicyEvaluationReport { venue: venue.to_string(), counts, findings };
    };

    if file.document_status != DocumentStatus::Verified || vp.status != PolicyStatus::Verified {
        findings.push(PolicyFinding {
            kind: FindingKind::UnverifiedPolicy,
            venue: vp.venue_id.clone(),
            rule_id: None,
            author_id: None,
            detail: format!("document_status={:?}, venue_status={:?}", file.document_status, vp.status),
        });
    }

    for author in &authors {
        if !author.has_identifier() {
            findings.push(PolicyFinding {
                kind: FindingKind::MissingAuthorIdentifier,
                venue: vp.venue_id.clone(),
                rule_id: None,
                author_id: Some(author.author_id.clone()),
                detail: "author has no orcid/openreview_email/author_id identifier".to_string(),
            });
            continue;
        }
        for rule in &vp.rules {
            let unknown_reason = if rule.limit.is_none() {
                Some("rule.limit is missing")
            } else if rule.counted_roles.is_none() || rule.counted_states.is_none() {
                Some("rule.counted_roles/counted_states is undeclared")
            } else if rule.status != PolicyStatus::Verified {
                Some("rule.status is not verified")
            } else {
                None
            };
            if let Some(reason) = unknown_reason {
                findings.push(PolicyFinding {
                    kind: FindingKind::MissingRuleData,
                    venue: vp.venue_id.clone(),
                    rule_id: Some(rule.rule_id.clone()),
                    author_id: Some(author.author_id.clone()),
                    detail: reason.to_string(),
                });
                counts.push(AuthorRuleCount {
                    author_id: author.author_id.clone(),
                    rule_id: rule.rule_id.clone(),
                    counted: None,
                    limit: rule.limit,
                    remaining: None,
                    status: PolicyStatus::Unknown,
                });
                continue;
            }
            let (Some(limit), Some(roles), Some(states)) =
                (rule.limit, &rule.counted_roles, &rule.counted_states) else { continue };
            let counted = ledger.iter()
                .filter(|e| venue_matches(&e.venue, &vp.venue_id, &vp.display_name))
                .filter(|e| states.contains(&e.state))
                .filter(|e| e.authors_roles.iter().any(|ar| {
                    roles.contains(&ar.role) && author_matches(author, &ar.author_ref)
                }))
                .count() as u32;
            let remaining = limit.saturating_sub(counted);
            if counted >= limit {
                findings.push(PolicyFinding {
                    kind: FindingKind::LimitExceeded,
                    venue: vp.venue_id.clone(),
                    rule_id: Some(rule.rule_id.clone()),
                    author_id: Some(author.author_id.clone()),
                    detail: format!("counted={counted} >= limit={limit} for rule {}", rule.rule_id),
                });
            }
            counts.push(AuthorRuleCount {
                author_id: author.author_id.clone(),
                rule_id: rule.rule_id.clone(),
                counted: Some(counted),
                limit: Some(limit),
                remaining: Some(remaining),
                status: PolicyStatus::Verified,
            });
        }
    }

    PolicyEvaluationReport { venue: venue.to_string(), counts, findings }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(id: &str, limit: Option<u32>, roles: Option<Vec<AuthorRole>>, states: Option<Vec<SubmissionState>>) -> PolicyRule {
        PolicyRule {
            rule_id: id.to_string(),
            label: None,
            limit,
            counted_roles: roles,
            counted_states: states,
            window_cycles: None,
            status: PolicyStatus::Verified,
            source_url: None,
            quote: None,
        }
    }

    fn fixture(rules: Vec<PolicyRule>) -> PolicyFile {
        PolicyFile {
            schema: "tofu.venue_submission_policies.v1".to_string(),
            document_status: DocumentStatus::Verified,
            venues: vec![VenuePolicy {
                venue_id: "venue-a".to_string(),
                display_name: "Venue A".to_string(),
                edition: Some("2027".to_string()),
                status: PolicyStatus::Verified,
                source_url: None,
                quote: None,
                rules,
            }],
        }
    }

    fn author(id: &str, orcid: Option<&str>, email: Option<&str>) -> AuthorIdentity {
        AuthorIdentity {
            author_id: id.to_string(),
            orcid: orcid.map(str::to_string),
            openreview_email: email.map(str::to_string),
        }
    }

    fn entry(state: SubmissionState, authors_roles: Vec<(&str, AuthorRole)>) -> HistoryEntry {
        HistoryEntry {
            venue: "venue-a".to_string(),
            cycle: Some("2026".to_string()),
            authors_roles: authors_roles.into_iter()
                .map(|(r, role)| LedgerAuthor { author_ref: r.to_string(), role })
                .collect(),
            state,
        }
    }

    #[test]
    fn first_and_joint_first_rules_distinguish_roles_and_skip_coauthors() {
        let file = fixture(vec![
            rule("first_author_limit", Some(1), Some(vec![AuthorRole::First]), Some(vec![SubmissionState::Submitted])),
            rule("joint_first_limit", Some(2), Some(vec![AuthorRole::First, AuthorRole::JointFirst]), Some(vec![SubmissionState::Submitted])),
        ]);
        let authors = vec![
            author("alice", Some("0000-0001"), None),
            author("bob", None, Some("bob@example.org")),
        ];
        let ledger = vec![
            entry(SubmissionState::Submitted, vec![
                ("orcid:0000-0001", AuthorRole::JointFirst),
                ("openreview_email:bob@example.org", AuthorRole::Coauthor),
            ]),
            entry(SubmissionState::Submitted, vec![
                ("orcid:0000-0001", AuthorRole::First),
                ("openreview_email:bob@example.org", AuthorRole::Coauthor),
            ]),
        ];
        let report = evaluate_submission(Some(&file), "venue-a", &authors, &ledger);
        let alice_first = report.counts.iter().find(|c| c.author_id == "alice" && c.rule_id == "first_author_limit").unwrap();
        assert_eq!((alice_first.counted, alice_first.remaining), (Some(1), Some(0)));
        let alice_joint = report.counts.iter().find(|c| c.author_id == "alice" && c.rule_id == "joint_first_limit").unwrap();
        assert_eq!((alice_joint.counted, alice_joint.remaining), (Some(2), Some(0)));
        let bob_counts: Vec<_> = report.counts.iter().filter(|c| c.author_id == "bob").collect();
        assert_eq!(bob_counts.len(), 2);
        assert!(bob_counts.iter().all(|c| c.counted == Some(0) && c.remaining.is_some()));
        assert!(report.has_limit_exceeded());
    }

    #[test]
    fn withdrawn_counting_is_driven_by_counted_states() {
        let file = fixture(vec![
            rule("counts_withdrawn", Some(5), Some(vec![AuthorRole::First]), Some(vec![SubmissionState::Submitted, SubmissionState::Withdrawn])),
            rule("excludes_withdrawn", Some(5), Some(vec![AuthorRole::First]), Some(vec![SubmissionState::Submitted])),
        ]);
        let authors = vec![author("alice", Some("0000-0001"), None)];
        let ledger = vec![
            entry(SubmissionState::Submitted, vec![("orcid:0000-0001", AuthorRole::First)]),
            entry(SubmissionState::Withdrawn, vec![("orcid:0000-0001", AuthorRole::First)]),
        ];
        let report = evaluate_submission(Some(&file), "venue-a", &authors, &ledger);
        let with_w = report.counts.iter().find(|c| c.rule_id == "counts_withdrawn").unwrap();
        let without_w = report.counts.iter().find(|c| c.rule_id == "excludes_withdrawn").unwrap();
        assert_eq!(with_w.counted, Some(2));
        assert_eq!(without_w.counted, Some(1));
    }

    #[test]
    fn missing_policy_venue_or_rule_data_is_unknown_and_bundled_file_is_draft() {
        let authors = vec![author("alice", Some("0000-0001"), None)];
        let no_policy = evaluate_submission(None, "venue-a", &authors, &[]);
        assert!(no_policy.has_unknown());
        assert!(no_policy.findings.iter().any(|f| f.kind == FindingKind::MissingPolicy));

        let file = fixture(vec![rule("no_limit", None, Some(vec![AuthorRole::First]), Some(vec![SubmissionState::Submitted]))]);
        let missing_data = evaluate_submission(Some(&file), "venue-a", &authors, &[]);
        assert!(missing_data.has_unknown());
        assert!(missing_data.counts.iter().all(|c| c.counted.is_none() && c.status == PolicyStatus::Unknown));
        assert!(missing_data.findings.iter().any(|f| f.kind == FindingKind::MissingRuleData));

        let missing_venue = evaluate_submission(Some(&file), "venue-b", &authors, &[]);
        assert!(missing_venue.findings.iter().any(|f| f.kind == FindingKind::MissingVenuePolicy));

        let bundled = bundled_policy_file().expect("bundled policy json must parse");
        assert_eq!(bundled.document_status, DocumentStatus::UnverifiedDraft);
        assert!(bundled.venues.iter().any(|v| v.venue_id == "acl-arr"));
        assert!(bundled.venues.iter().any(|v| v.venue_id == "iclr-2027"));
        let bundled_report = evaluate_submission(Some(&bundled), "acl-arr", &authors, &[]);
        assert!(bundled_report.has_unknown());
        assert!(bundled_report.findings.iter().all(|f| f.kind != FindingKind::LimitExceeded));
    }

    #[test]
    fn missing_author_identifier_is_unknown() {
        let file = fixture(vec![rule("first_author_limit", Some(1), Some(vec![AuthorRole::First]), Some(vec![SubmissionState::Submitted]))]);
        let authors = vec![author("", None, None), author("alice", Some("0000-0001"), None)];
        let report = evaluate_submission(Some(&file), "venue-a", &authors, &[]);
        assert!(report.has_unknown());
        assert!(report.findings.iter().any(|f| f.kind == FindingKind::MissingAuthorIdentifier));
        assert!(report.counts.iter().all(|c| c.author_id == "alice"));
    }
}
