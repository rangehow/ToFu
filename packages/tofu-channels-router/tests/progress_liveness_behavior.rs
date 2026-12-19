//! Behavior specs for owner-facing progress notifications and the single named
//! liveness contract (docs/CHANNELS.md C15):
//! event -> notification; duplicate -> suppressed; long unchanged work -> one
//! liveness update per contract window; idle -> nothing.

use serde_json::json;
use tofu_channels_router::channels::reporting::{
    ProgressActivity, ProgressEmission, ReportDeduplicator, PROGRESS_LIVENESS_CONTRACT_MS,
};
use tofu_channels_router::router::digest::{
    build_progress_digest_envelope, render_progress_for_channel,
};

const T0: i64 = 1_760_000_000_000;

fn digest(
    deliveries: &[serde_json::Value],
    blockers: &[serde_json::Value],
) -> Option<tofu_channels_router::channels::reporting::ReportEnvelope> {
    build_progress_digest_envelope("今日", blockers, &[], &[], deliveries, &[], None, "zh")
}

#[test]
fn substantive_state_change_emits_owner_readable_progress_update() {
    let mut dedup = ReportDeduplicator::new();
    let activity = ProgressActivity::active("实现通道通知机制", Some("运行聚焦测试".into()));

    // Stage advance / task completion event -> one owner-readable notification.
    let stage_1 = digest(
        &[],
        &[json!({"question": "是否切流到新通道？", "blocking": true})],
    )
    .unwrap();
    let (msg, kind) = render_progress_for_channel(
        "progress:global",
        Some(&stage_1),
        Some(&activity),
        "feishu",
        &mut dedup,
        T0,
        "zh",
    )
    .expect("blocker appearing must emit");
    assert_eq!(kind, ProgressEmission::Substantive);
    assert!(msg.text.contains("是否切流到新通道"));

    // Delivery completed -> new substantive state -> emits again, same state -> suppressed.
    let stage_2 = digest(
        &[json!({"title": "通道进展通知已完成", "project": "/repo/ToFu"})],
        &[],
    )
    .unwrap();
    let (msg2, kind2) = render_progress_for_channel(
        "progress:global",
        Some(&stage_2),
        Some(&activity),
        "feishu",
        &mut dedup,
        T0 + 60_000,
        "zh",
    )
    .expect("delivery state change must emit");
    assert_eq!(kind2, ProgressEmission::Substantive);
    assert!(msg2.text.contains("通道进展通知已完成"));

    // Duplicate event (same state) inside the contract window -> suppressed.
    let duplicate = render_progress_for_channel(
        "progress:global",
        Some(&stage_2),
        Some(&activity),
        "feishu",
        &mut dedup,
        T0 + 5 * 60_000,
        "zh",
    );
    assert!(
        duplicate.is_none(),
        "duplicate same-state event must not re-send"
    );
}

#[test]
fn ongoing_unchanged_work_emits_one_low_noise_liveness_per_contract_window() {
    let mut dedup = ReportDeduplicator::new();
    let activity = ProgressActivity::active("等待 CI 验收", Some("合并分支".into()));
    let state = digest(
        &[json!({"title": "已完成实现", "project": "/repo/ToFu"})],
        &[],
    )
    .unwrap();

    // Initial substantive state emits at T0.
    let (_, kind) = render_progress_for_channel(
        "progress:global",
        Some(&state),
        Some(&activity),
        "wechat",
        &mut dedup,
        T0,
        "zh",
    )
    .expect("initial substantive state emits");
    assert_eq!(kind, ProgressEmission::Substantive);

    // Unchanged state still inside the contract window -> silent.
    assert!(render_progress_for_channel(
        "progress:global",
        Some(&state),
        Some(&activity),
        "wechat",
        &mut dedup,
        T0 + PROGRESS_LIVENESS_CONTRACT_MS - 1,
        "zh",
    )
    .is_none());

    // Long unchanged active work -> exactly one liveness update with stage + next step.
    let (liveness, kind) = render_progress_for_channel(
        "progress:global",
        Some(&state),
        Some(&activity),
        "wechat",
        &mut dedup,
        T0 + PROGRESS_LIVENESS_CONTRACT_MS,
        "zh",
    )
    .expect("liveness update after the contract window");
    assert_eq!(kind, ProgressEmission::Liveness);
    assert!(liveness.text.contains("仍在进行"), "{}", liveness.text);
    assert!(liveness.text.contains("等待 CI 验收"), "{}", liveness.text);
    assert!(liveness.text.contains("合并分支"), "{}", liveness.text);

    // Repeated ticks right after the liveness update stay silent.
    assert!(render_progress_for_channel(
        "progress:global",
        Some(&state),
        Some(&activity),
        "wechat",
        &mut dedup,
        T0 + PROGRESS_LIVENESS_CONTRACT_MS + 10 * 60_000,
        "zh",
    )
    .is_none());

    // The next contract window allows exactly one more liveness update.
    let (again, kind) = render_progress_for_channel(
        "progress:global",
        Some(&state),
        Some(&activity),
        "wechat",
        &mut dedup,
        T0 + 2 * PROGRESS_LIVENESS_CONTRACT_MS,
        "zh",
    )
    .expect("second liveness window");
    assert_eq!(kind, ProgressEmission::Liveness);
    assert!(again.text.contains("仍在进行"));
}

#[test]
fn idle_work_never_emits_even_after_long_silence() {
    let mut dedup = ReportDeduplicator::new();
    let idle = ProgressActivity::idle();
    let state = digest(
        &[json!({"title": "上一项任务", "project": "/repo/ToFu"})],
        &[],
    )
    .unwrap();

    // First presentation is substantive (new state) even when idle.
    assert!(render_progress_for_channel(
        "progress:global",
        Some(&state),
        Some(&idle),
        "feishu",
        &mut dedup,
        T0,
        "zh",
    )
    .is_some());

    // No liveness or repeated sends while idle, however long the silence, with
    // either an explicit idle activity or no activity at all.
    for offset in [
        PROGRESS_LIVENESS_CONTRACT_MS,
        3 * PROGRESS_LIVENESS_CONTRACT_MS,
        10 * PROGRESS_LIVENESS_CONTRACT_MS,
    ] {
        assert!(render_progress_for_channel(
            "progress:global",
            Some(&state),
            Some(&idle),
            "feishu",
            &mut dedup,
            T0 + offset,
            "zh",
        )
        .is_none());
        assert!(render_progress_for_channel(
            "progress:global",
            None,
            None,
            "feishu",
            &mut dedup,
            T0 + offset,
            "zh",
        )
        .is_none());
    }

    // Idle with no substantive state and never any emission -> nothing at all.
    let mut fresh = ReportDeduplicator::new();
    assert!(render_progress_for_channel(
        "progress:quiet",
        None,
        Some(&idle),
        "feishu",
        &mut fresh,
        T0,
        "zh",
    )
    .is_none());
}

#[test]
fn blocker_resolution_notifies_immediately_then_dedups() {
    let mut dedup = ReportDeduplicator::new();
    let activity = ProgressActivity::active("推进其余任务", None);
    let blocked = digest(
        &[],
        &[json!({"question": "缺少 GPU 配额", "blocking": true})],
    )
    .unwrap();
    assert_eq!(
        render_progress_for_channel(
            "progress:global",
            Some(&blocked),
            Some(&activity),
            "telegram",
            &mut dedup,
            T0,
            "zh",
        )
        .expect("blocker appearance emits")
        .1,
        ProgressEmission::Substantive
    );

    // Blocker resolved: the substantive envelope is now empty, work continues.
    let (resolved, kind) = render_progress_for_channel(
        "progress:global",
        None,
        Some(&activity),
        "telegram",
        &mut dedup,
        T0 + 60_000,
        "zh",
    )
    .expect("blocker resolution must be announced to the owner");
    assert_eq!(kind, ProgressEmission::Substantive);
    assert!(resolved.text.contains("仍在进行"));
    assert!(resolved.text.contains("推进其余任务"));

    // Same cleared state right after -> suppressed (no duplicate resolution notice).
    assert!(render_progress_for_channel(
        "progress:global",
        None,
        Some(&activity),
        "telegram",
        &mut dedup,
        T0 + 120_000,
        "zh",
    )
    .is_none());
}

#[test]
fn liveness_copy_is_localized_and_uses_contract_constant() {
    let mut dedup = ReportDeduplicator::new();
    let activity = ProgressActivity::active("running focused tests", Some("commit".into()));
    let (en, kind) = render_progress_for_channel(
        "progress:global",
        None,
        Some(&activity),
        "feishu",
        &mut dedup,
        T0,
        "en",
    )
    .expect("first active observation emits liveness");
    assert_eq!(kind, ProgressEmission::Liveness);
    assert!(en.text.contains("Still in progress"), "{}", en.text);
    assert!(en.text.contains("running focused tests"));
    assert!(en.text.contains("commit"));
    assert_eq!(
        dedup.ms_since_progress("progress:global", T0 + 12_345),
        Some(12_345)
    );
    assert_eq!(PROGRESS_LIVENESS_CONTRACT_MS, 1_800_000);
}
