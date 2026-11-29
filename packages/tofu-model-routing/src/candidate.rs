//! Candidate-compiler eligibility/ranking helpers, ported from
//! `lib/model_routing/candidate_compiler.py`.
//!
//! The compiler's traversal and `RouteCandidate` construction stay Python;
//! these pure checks own the per-candidate quota and price decisions.

#[derive(Clone, Debug, PartialEq)]
pub struct AccountRow {
    pub account_id: String,
    pub is_default: bool,
    pub provider: String,
    pub subject_fingerprint: String,
    pub expires_at: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QuotaWindow {
    pub resets_at: Option<f64>,
    pub window_minutes: Option<f64>,
    pub used_percent: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuotaSnapshot {
    pub captured_at: f64,
    pub windows: Vec<QuotaWindow>,
}

/// Inventory accounts authorized for one wire, default first, stable order.
pub fn eligible_accounts(
    rows: &[AccountRow],
    fingerprints: &std::collections::BTreeSet<String>,
    now: f64,
) -> Vec<(String, bool)> {
    if fingerprints.is_empty() {
        return vec![(String::new(), false)];
    }
    let mut eligible: Vec<&AccountRow> = rows
        .iter()
        .filter(|row| {
            row.provider == "codex"
                && fingerprints.contains(&row.subject_fingerprint)
                && row.expires_at > now
        })
        .collect();
    eligible.sort_by(|left, right| {
        (!left.is_default, &left.account_id).cmp(&(!right.is_default, &right.account_id))
    });
    eligible
        .into_iter()
        .map(|row| (row.account_id.clone(), row.is_default))
        .collect()
}

/// One account's quota projection as `(exhausted, rank)`.
pub fn account_quota_rank(snapshot: Option<&QuotaSnapshot>, now: f64) -> (bool, u8) {
    let Some(snapshot) = snapshot else {
        return (false, 0);
    };
    let age = now - snapshot.captured_at;
    let mut worst = 0.0f64;
    for window in &snapshot.windows {
        if window.resets_at.is_some_and(|resets_at| resets_at <= now) {
            continue;
        }
        let stale = match window.window_minutes {
            Some(minutes) if minutes != 0.0 => age > minutes * 60.0,
            _ => age > 6.0 * 3600.0,
        };
        if stale {
            continue;
        }
        worst = worst.max(window.used_percent);
    }
    if worst >= 100.0 {
        (true, 2)
    } else if worst >= 90.0 {
        (false, 1)
    } else {
        (false, 0)
    }
}

/// `_pricing_allowed` once the policy and offering price are extracted.
pub fn pricing_allowed(
    input: f64,
    output: f64,
    currency: &str,
    max_input: Option<f64>,
    max_output: Option<f64>,
    price_currency: &str,
) -> bool {
    if max_input.is_none() && max_output.is_none() {
        return true;
    }
    if currency.to_uppercase() != price_currency.to_uppercase() {
        return false;
    }
    if max_input.is_some_and(|maximum| input > maximum) {
        return false;
    }
    if max_output.is_some_and(|maximum| output > maximum) {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(captured_at: f64, windows: Vec<QuotaWindow>) -> QuotaSnapshot {
        QuotaSnapshot {
            captured_at,
            windows,
        }
    }

    #[test]
    fn quota_rank_bounds_match_the_oracle() {
        let now = 10_000.0;
        assert_eq!(account_quota_rank(None, now), (false, 0));
        assert_eq!(
            account_quota_rank(Some(&snapshot(now, vec![])), now),
            (false, 0)
        );
        assert_eq!(
            account_quota_rank(
                Some(&snapshot(
                    now - 10.0,
                    vec![QuotaWindow {
                        resets_at: None,
                        window_minutes: Some(60.0),
                        used_percent: 89.9,
                    }]
                )),
                now
            ),
            (false, 0)
        );
        assert_eq!(
            account_quota_rank(
                Some(&snapshot(
                    now - 10.0,
                    vec![QuotaWindow {
                        resets_at: None,
                        window_minutes: Some(60.0),
                        used_percent: 90.0,
                    }]
                )),
                now
            ),
            (false, 1)
        );
        assert_eq!(
            account_quota_rank(
                Some(&snapshot(
                    now - 10.0,
                    vec![QuotaWindow {
                        resets_at: None,
                        window_minutes: Some(60.0),
                        used_percent: 100.0,
                    }]
                )),
                now
            ),
            (true, 2)
        );
    }

    #[test]
    fn eligible_accounts_filter_expiry_and_order_default_first() {
        use std::collections::BTreeSet;
        let rows = vec![
            AccountRow {
                account_id: "b".into(),
                is_default: false,
                provider: "codex".into(),
                subject_fingerprint: "fp".into(),
                expires_at: 20.0,
            },
            AccountRow {
                account_id: "a".into(),
                is_default: true,
                provider: "codex".into(),
                subject_fingerprint: "fp".into(),
                expires_at: 20.0,
            },
            AccountRow {
                account_id: "expired".into(),
                is_default: true,
                provider: "codex".into(),
                subject_fingerprint: "fp".into(),
                expires_at: 5.0,
            },
        ];
        let fingerprints = BTreeSet::from(["fp".to_owned()]);
        assert_eq!(
            eligible_accounts(&rows, &fingerprints, 10.0),
            vec![("a".to_owned(), true), ("b".to_owned(), false)]
        );
        assert_eq!(
            eligible_accounts(&rows, &BTreeSet::new(), 10.0),
            vec![(String::new(), false)]
        );
    }

    #[test]
    fn reset_and_stale_windows_do_not_count() {
        let now = 10_000.0;
        let reset = QuotaWindow {
            resets_at: Some(now),
            window_minutes: Some(60.0),
            used_percent: 100.0,
        };
        let stale = QuotaWindow {
            resets_at: None,
            window_minutes: Some(1.0),
            used_percent: 100.0,
        };
        assert_eq!(
            account_quota_rank(Some(&snapshot(now - 120.0, vec![reset, stale])), now),
            (false, 0)
        );
    }

    #[test]
    fn pricing_policy_requires_declared_price_and_currency() {
        assert!(pricing_allowed(0.0, 0.0, "USD", None, None, "USD"));
        assert!(!pricing_allowed(0.0, 0.0, "EUR", Some(1.0), None, "USD"));
        assert!(!pricing_allowed(2.0, 0.0, "USD", Some(1.0), None, "USD"));
        assert!(!pricing_allowed(0.0, 2.0, "USD", None, Some(1.0), "USD"));
        assert!(pricing_allowed(
            1.0,
            1.0,
            "usd",
            Some(1.0),
            Some(1.0),
            "USD"
        ));
    }
}
