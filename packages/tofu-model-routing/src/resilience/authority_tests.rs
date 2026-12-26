use super::*;
use std::sync::atomic::AtomicU64;

fn make_clock(initial: u64) -> (Arc<AtomicU64>, Arc<dyn Fn() -> u64 + Send + Sync>) {
    let now = Arc::new(AtomicU64::new(initial));
    let cloned = Arc::clone(&now);
    (now, Arc::new(move || cloned.load(Ordering::SeqCst)))
}

fn sample_route(cred: &str, acct: &str, model: &str, conn: &str) -> RouteIdentity {
    RouteIdentity {
        provider_id: "oauth_codex".into(),
        connection_id: conn.into(),
        deployment_id: format!("dep-{model}"),
        credential_id: cred.into(),
        account_id: acct.into(),
        logical_model_id: model.into(),
        wire_model_id: model.into(),
        routing_revision: 5,
        external_runtime: None,
        is_codex_chatgpt_account: true,
    }
}

#[test]
fn blast_radius_scopes_isolate_sibling_accounts_connections_and_owners() {
    let (now, clock) = make_clock(1_800_000_000_000);
    let auth = SupplyHealthAuthority::with_clock(clock);
    let acct_a = sample_route("cred-shared", "acct-a", "gpt-5.4", "conn-1");
    let acct_b = sample_route("cred-shared", "acct-b", "gpt-5.4", "conn-1");
    let acct_a_other_model = sample_route("cred-shared", "acct-a", "gpt-5.4-mini", "conn-1");

    // Quota exhaustion on acct-a blocks ALL models on acct-a, leaves acct-b
    // and other owners completely healthy!
    let verdict = FailureVerdict {
        class: FailureClass::QuotaExhausted,
        scope: acct_a.credential_scope(),
        horizon: OutageHorizon::KnownResetAt {
            reset_at_ms: now.load(Ordering::SeqCst) + 3_600_000,
            is_quota_window: true,
        },
        persist_durable: true,
        upstream_code: Some("insufficient_quota".into()),
        reset_at_ms: Some(now.load(Ordering::SeqCst) + 3_600_000),
        quota_snapshot: None,
        detail: "5h window reached".into(),
    };
    auth.record_verdict(
        "t1",
        7,
        &verdict,
        ObservationSource::LiveHttp,
        now.load(Ordering::SeqCst),
    );

    assert!(!auth
        .evaluate_route("t1", 7, &acct_a, 5, now.load(Ordering::SeqCst))
        .is_admissible());
    assert!(!auth
        .evaluate_route("t1", 7, &acct_a_other_model, 5, now.load(Ordering::SeqCst))
        .is_admissible());
    assert_eq!(
        auth.evaluate_route("t1", 7, &acct_b, 5, now.load(Ordering::SeqCst)),
        RouteAvailability::Healthy
    );
    // Different owner or different tenant is fully isolated.
    assert_eq!(
        auth.evaluate_route("t1", 8, &acct_a, 5, now.load(Ordering::SeqCst)),
        RouteAvailability::Healthy
    );
    assert_eq!(
        auth.evaluate_route("t2", 7, &acct_a, 5, now.load(Ordering::SeqCst)),
        RouteAvailability::Healthy
    );
}

#[test]
fn single_flight_half_open_prevents_thundering_herd_and_releases_on_drop() {
    let (now, clock) = make_clock(1_800_000_000_000);
    let auth = SupplyHealthAuthority::with_clock(clock);
    let route = sample_route("cred-1", "acct-1", "gpt-5.4", "conn-1");

    let verdict = FailureVerdict {
        class: FailureClass::RateLimitBurst,
        scope: route.deployment_scope(),
        horizon: OutageHorizon::TransientBackoff,
        persist_durable: false,
        upstream_code: None,
        reset_at_ms: None,
        quota_snapshot: None,
        detail: "429 burst".into(),
    };
    let t0 = now.load(Ordering::SeqCst);
    auth.record_verdict("t1", 7, &verdict, ObservationSource::LiveHttp, t0);

    // Cooling for first ladder step (5_000ms).
    assert!(matches!(
        auth.try_acquire_probe("t1", 7, &route, 5, t0 + 4_999),
        ProbeAcquireResult::Unavailable {
            status: ScopeHealthStatus::Cooling,
            earliest_wake_at_ms: Some(wake),
            ..
        } if wake == t0 + 5_000
    ));

    // After 5s: first caller acquires exclusive probe lease.
    let t1 = t0 + 5_000;
    let lease = match auth.try_acquire_probe("t1", 7, &route, 5, t1) {
        ProbeAcquireResult::Acquired(l) => l,
        other => panic!("expected Acquired, got {other:?}"),
    };

    // Concurrent caller sees HalfOpenProbing (Unavailable) and routes around!
    assert!(matches!(
        auth.try_acquire_probe("t1", 7, &route, 5, t1),
        ProbeAcquireResult::Unavailable {
            status: ScopeHealthStatus::HalfOpenProbing,
            probing_in_flight: true,
            ..
        }
    ));

    // Dropping the lease without commit (e.g. cancelled Turn) releases the lock!
    let gen_before = auth.generation();
    drop(lease);
    assert!(auth.generation() > gen_before);
    let lease2 = match auth.try_acquire_probe("t1", 7, &route, 5, t1) {
        ProbeAcquireResult::Acquired(l) => l,
        other => panic!("expected second Acquired after drop, got {other:?}"),
    };

    // Probe succeeds -> scope becomes Healthy and commits cleanly.
    auth.record_route_success(
        "t1",
        7,
        &route,
        "ep-1",
        "lin-1",
        "lin-1:gpt-5.4",
        true,
        &UpstreamResponseMeta::default(),
        t1 + 100,
    );
    lease2.commit();
    assert_eq!(
        auth.evaluate_route("t1", 7, &route, 5, t1 + 100),
        RouteAvailability::Healthy
    );
}

#[test]
fn until_config_change_auto_heals_when_routing_revision_advances() {
    let (now, clock) = make_clock(1_800_000_000_000);
    let auth = SupplyHealthAuthority::with_clock(clock);
    let route = sample_route("cred-bad", "acct-1", "gpt-5.4", "conn-1");
    let t0 = now.load(Ordering::SeqCst);

    let verdict = FailureVerdict {
        class: FailureClass::AuthInvalid,
        scope: route.credential_scope(),
        horizon: OutageHorizon::UntilConfigChange {
            routing_revision: 5,
        },
        persist_durable: true,
        upstream_code: Some("invalid_api_key".into()),
        reset_at_ms: None,
        quota_snapshot: None,
        detail: "bad api key".into(),
    };
    auth.record_verdict("t1", 7, &verdict, ObservationSource::LiveHttp, t0);

    // Revision 5: unavailable with NeedsAttention.
    assert!(matches!(
        auth.evaluate_route("t1", 7, &route, 5, t0 + 1000),
        RouteAvailability::Unavailable {
            status: ScopeHealthStatus::NeedsAttention,
            earliest_wake_at_ms: None,
            ..
        }
    ));

    // User saves new key -> revision advances to 6 -> immediately healthy!
    let healed = auth.ingest_observation(
        "t1",
        7,
        SupplyObservation::ConfigRevisionAdvanced {
            new_revision: 6,
            observed_at_ms: t0 + 2000,
        },
    );
    assert_eq!(healed, 1);
    assert_eq!(
        auth.evaluate_route("t1", 7, &route, 6, t0 + 2000),
        RouteAvailability::Healthy
    );
}

#[test]
fn oauth_plan_quota_and_proactive_header_exhaustion_sync_and_reset_cleanly() {
    let (now, clock) = make_clock(1_800_000_000_000);
    let auth = SupplyHealthAuthority::with_clock(clock);
    let route = sample_route("cred-codex", "acct-a", "gpt-5.4", "conn-1");
    let t0 = now.load(Ordering::SeqCst);
    let reset_at = t0 + 18_000_000;

    // OAuth quota API reports 100% used -> immediately blocks routing!
    auth.ingest_observation(
        "t1",
        7,
        SupplyObservation::OAuthPlanQuota {
            provider_id: "oauth_codex".into(),
            credential_id: "cred-codex".into(),
            account_id: "acct-a".into(),
            used_percent: 100.0,
            resets_at_ms: Some(reset_at),
            has_credits_override: false,
            detail: Some("5h window exhausted".into()),
            observed_at_ms: t0,
        },
    );
    assert!(matches!(
        auth.evaluate_route("t1", 7, &route, 5, t0 + 1000),
        RouteAvailability::Unavailable {
            status: ScopeHealthStatus::Exhausted,
            earliest_wake_at_ms: Some(w),
            ..
        } if w == reset_at
    ));

    // Projects cleanly into routing HealthTable without polluting sibling account.
    let htable = auth.to_routing_health_table("t1", 7, 5, t0 + 1000);
    assert!(htable.target_unavailable(
        &HealthTarget::new("subscription_account", "acct-a", "oauth_codex"),
        ((t0 + 1000) as f64) / 1000.0
    ));
    assert!(!htable.target_unavailable(
        &HealthTarget::new("subscription_account", "acct-b", "oauth_codex"),
        ((t0 + 1000) as f64) / 1000.0
    ));

    // Operator reset via legacy supply ID clears it immediately.
    let cleared = auth.ingest_observation(
        "t1",
        7,
        SupplyObservation::OperatorReset {
            scope: None,
            legacy_supply_id: Some("cred:oauth_codex:cred-codex:acct-a".into()),
            observed_at_ms: t0 + 2000,
        },
    );
    assert_eq!(cleared, 1);
    assert_eq!(
        auth.evaluate_route("t1", 7, &route, 5, t0 + 2000),
        RouteAvailability::Healthy
    );
}

#[test]
fn legacy_v1_hydration_and_v2_ledger_export_preserve_exact_resets() {
    let (now, clock) = make_clock(1_800_000_000_000);
    let auth = SupplyHealthAuthority::with_clock(clock);
    let t0 = now.load(Ordering::SeqCst);
    let future = (t0 + 86_400_000) as i64;

    let applied = auth.hydrate_from_legacy_v1_entries(
        "t1",
        7,
        &[
            LegacyLedgerEntry {
                supply_id: "cred:bailian:c1:a1".into(),
                status: "exhausted".into(),
                failure_class: Some("quota_exhausted".into()),
                detail: Some("monthly quota exhausted".into()),
                consecutive_failures: 2,
                cooled_until_ms: Some(future),
                last_failure_at_ms: Some(t0 as i64),
                last_success_at_ms: None,
                updated_at_ms: t0 as i64,
            },
            LegacyLedgerEntry {
                supply_id: "opencode:opencode/qwen-free".into(),
                status: "cooled".into(),
                failure_class: Some("rate_limited".into()),
                detail: Some("burst".into()),
                consecutive_failures: 1,
                cooled_until_ms: Some((t0 + 600_000) as i64),
                last_failure_at_ms: Some(t0 as i64),
                last_success_at_ms: None,
                updated_at_ms: t0 as i64,
            },
        ],
        t0,
    );
    assert_eq!(applied, 2);

    let ledger = auth.export_durable_ledger_v2("t1", 7, 1, t0 + 1000);
    assert_eq!(ledger.records.len(), 2);
    assert!(ledger
        .records
        .iter()
        .any(|r| r.scope.canonical_id() == "cred:bailian:c1:a1"));
    assert!(ledger
        .records
        .iter()
        .any(|r| r.scope.canonical_id() == "ext:acp:opencode:opencode/qwen-free"));
}

#[test]
fn earliest_known_recovery_returns_minimum_upstream_reset_and_ignores_transient_backoff() {
    let (now, clock) = make_clock(1_900_000_000_000);
    let auth = SupplyHealthAuthority::with_clock(clock);
    let t0 = now.load(Ordering::SeqCst);

    // TransientBackoff alone must NOT produce an authoritative known recovery timestamp.
    auth.ingest_observation(
        "t1",
        9,
        SupplyObservation::Failure {
            scope: SupplyScope::ProviderModel {
                provider_id: "p1".into(),
                logical_model_id: "m1".into(),
            },
            class: FailureClass::RateLimitBurst,
            horizon: OutageHorizon::TransientBackoff,
            source: ObservationSource::LiveHttp,
            upstream_code: Some("429".into()),
            detail: Some("burst".into()),
            persist_durable: false,
            observed_at_ms: t0,
        },
    );
    assert_eq!(auth.earliest_known_recovery_ms("t1", 9, t0), None);

    // Two KnownResetAt windows: returns the earliest one.
    let reset_later = t0 + 7_200_000;
    let reset_sooner = t0 + 1_800_000;
    auth.ingest_observation(
        "t1",
        9,
        SupplyObservation::Failure {
            scope: SupplyScope::Credential {
                provider_id: "codex".into(),
                credential_id: "c1".into(),
                account_id: "a1".into(),
            },
            class: FailureClass::QuotaExhausted,
            horizon: OutageHorizon::KnownResetAt {
                reset_at_ms: reset_later,
                is_quota_window: true,
            },
            source: ObservationSource::OauthPlanQuotaApi,
            upstream_code: None,
            detail: Some("5h window".into()),
            persist_durable: true,
            observed_at_ms: t0,
        },
    );
    auth.ingest_observation(
        "t1",
        9,
        SupplyObservation::Failure {
            scope: SupplyScope::Credential {
                provider_id: "claude".into(),
                credential_id: "c2".into(),
                account_id: "a2".into(),
            },
            class: FailureClass::QuotaExhausted,
            horizon: OutageHorizon::KnownResetAt {
                reset_at_ms: reset_sooner,
                is_quota_window: true,
            },
            source: ObservationSource::LiveHttp,
            upstream_code: Some("429".into()),
            detail: Some("30m reset".into()),
            persist_durable: true,
            observed_at_ms: t0,
        },
    );
    assert_eq!(
        auth.earliest_known_recovery_ms("t1", 9, t0),
        Some(reset_sooner)
    );
    assert_eq!(
        auth.earliest_known_recovery_ms("t1", 9, reset_sooner + 1),
        Some(reset_later)
    );

    // Advancing routing revision updates revision and bumps generation for waiters.
    let gen_before = auth.generation();
    auth.ingest_observation(
        "t1",
        9,
        SupplyObservation::ConfigRevisionAdvanced {
            new_revision: 5,
            observed_at_ms: t0 + 500,
        },
    );
    assert_eq!(auth.routing_revision("t1", 9), 5);
    assert!(auth.generation() > gen_before);
}

#[test]
fn probe_lease_commit_clears_all_remaining_tokens_and_recovery_notifies_durable() {
    let (now, clock) = make_clock(1_900_000_000_000);
    let auth = SupplyHealthAuthority::with_clock(clock);
    let durable_calls = Arc::new(AtomicU64::new(0));
    let calls_ref = Arc::clone(&durable_calls);
    auth.set_durable_observer(Some(Arc::new(move |_tenant, _owner, _rec| {
        calls_ref.fetch_add(1, Ordering::SeqCst);
    })));
    let route = sample_route("cred-p", "acct-p", "gpt-5.4", "conn-p");
    let t0 = now.load(Ordering::SeqCst);

    // Put BOTH connection and deployment into short transient cooldown.
    let v_conn = FailureVerdict {
        class: FailureClass::TransportOrUpstream,
        scope: route.connection_scope(),
        horizon: OutageHorizon::TransientBackoff,
        persist_durable: false,
        upstream_code: None,
        reset_at_ms: None,
        quota_snapshot: None,
        detail: "conn reset".into(),
    };
    let v_dep = FailureVerdict {
        class: FailureClass::RateLimitBurst,
        scope: route.deployment_scope(),
        horizon: OutageHorizon::TransientBackoff,
        persist_durable: false,
        upstream_code: None,
        reset_at_ms: None,
        quota_snapshot: None,
        detail: "429".into(),
    };
    auth.record_verdict("t1", 7, &v_conn, ObservationSource::LiveHttp, t0);
    auth.record_verdict("t1", 7, &v_dep, ObservationSource::LiveHttp, t0);

    // After cooldown expires, export_snapshot must NOT keep expired HalfOpenReady records.
    assert!(auth.export_snapshot("t1", 7, 5, t0 + 10_000).is_empty());

    // Acquire probe covering BOTH scopes; simulate a verdict that only touches deployment
    // (or ImmediateRepair) and call commit(). Connection scope must NOT deadlock in HalfOpenProbing!
    let lease = match auth.try_acquire_probe("t1", 7, &route, 5, t0 + 10_000) {
        ProbeAcquireResult::Acquired(l) => l,
        other => panic!("expected Acquired, got {other:?}"),
    };
    assert_eq!(lease.scopes().len(), 2);
    lease.commit();

    // Another caller must immediately be able to acquire a probe (not stuck in HalfOpenProbing).
    assert!(matches!(
        auth.try_acquire_probe("t1", 7, &route, 5, t0 + 10_000),
        ProbeAcquireResult::Acquired(_)
    ));

    // Record durable exhaustion, then recover via record_route_success -> must notify durable observer!
    let v_quota = FailureVerdict {
        class: FailureClass::QuotaExhausted,
        scope: route.credential_scope(),
        horizon: OutageHorizon::KnownResetAt {
            reset_at_ms: t0 + 3_600_000,
            is_quota_window: true,
        },
        persist_durable: true,
        upstream_code: Some("quota".into()),
        reset_at_ms: Some(t0 + 3_600_000),
        quota_snapshot: None,
        detail: "exhausted".into(),
    };
    auth.record_verdict("t1", 7, &v_quota, ObservationSource::LiveHttp, t0 + 10_000);
    let before_recover = durable_calls.load(Ordering::SeqCst);
    auth.record_route_success(
        "t1",
        7,
        &route,
        "ep-p",
        "lin",
        "lin:gpt-5.4",
        false,
        &UpstreamResponseMeta::default(),
        t0 + 11_000,
    );
    assert!(
        durable_calls.load(Ordering::SeqCst) > before_recover,
        "recovery must notify durable observer"
    );

    // ExternalRuntime and ProviderModel scopes must project into HealthTable!
    let ext_scope = SupplyScope::ExternalRuntime {
        runtime: "acp".into(),
        subscription: "antigravity".into(),
        model_id: String::new(),
    };
    auth.ingest_observation(
        "t1",
        7,
        SupplyObservation::Failure {
            scope: ext_scope,
            class: FailureClass::AuthInvalid,
            horizon: OutageHorizon::UntilConfigChange {
                routing_revision: 5,
            },
            source: ObservationSource::ExternalCli,
            upstream_code: Some("login_required".into()),
            detail: Some("cli auth".into()),
            persist_durable: true,
            observed_at_ms: t0 + 12_000,
        },
    );
    let mut table = auth.to_routing_health_table("t1", 7, 5, t0 + 12_500);
    let (unavail, _, reasons) = table.candidate_state_with_model(
        "local_cli_antigravity",
        "gemini-3",
        "dep-1",
        "conn-1",
        "cred-1",
        "",
        ((t0 + 12_500) as f64) / 1000.0,
    );
    assert!(
        unavail,
        "ExternalRuntime fault must block HealthTable candidate"
    );
    assert!(reasons.iter().any(|r| r.starts_with("external_runtime:")));
}
