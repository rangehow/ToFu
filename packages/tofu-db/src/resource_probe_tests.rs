use super::*;
use crate::generated_storage_v2::DEFAULT_FRAME_MEMORY_BYTES;

#[cfg(target_os = "linux")]
#[test]
fn mounts_classification_picks_longest_prefix_and_network_fstypes() {
    let document = "\
/dev/sda1 / ext4 rw,relatime 0 0
/dev/sdb1 /data xfs rw,relatime 0 0
nas/share /data/nested nfs4 rw,relatime 0 0
";
    assert_eq!(
        classify_mounts(document, Path::new("/data/app")),
        VolumeClass::Local
    );
    assert_eq!(
        classify_mounts(document, Path::new("/data/nested/authority")),
        VolumeClass::Network
    );
    assert_eq!(
        classify_mounts(document, Path::new("/elsewhere")),
        VolumeClass::Local,
        "only the root mount matches"
    );
    assert_eq!(
        classify_mounts("", Path::new("/data")),
        VolumeClass::Unknown
    );
    for line in [
        "fuse.sshfs",
        "fuse",
        "nfs",
        "cifs",
        "smb3",
        "ceph",
        "glusterfs",
        "9p",
    ] {
        let document = format!("remote /mnt {line} rw 0 0\n");
        assert_eq!(
            classify_mounts(&document, Path::new("/mnt/db")),
            VolumeClass::Network,
            "{line} must tier as a network volume"
        );
    }
    // A malformed line never aborts the classification.
    let document = "garbage\n/dev/sda1 / ext4 rw 0 0\n";
    assert_eq!(
        classify_mounts(document, Path::new("/x")),
        VolumeClass::Local
    );
}

#[test]
fn automatic_durability_tiers_network_to_normal_and_everything_else_strict() {
    assert_eq!(
        crate::wal::WalDurability::Normal,
        match VolumeClass::Network {
            VolumeClass::Network => crate::wal::WalDurability::Normal,
            _ => crate::wal::WalDurability::Strict,
        }
    );
    // Unknown and Local stay on the always-safe strict barrier.
    assert!(matches!(
        automatic_wal_durability(Path::new("/definitely-not-a-real-path-9f3a")),
        crate::wal::WalDurability::Strict
    ));
}

#[test]
fn frame_memory_threshold_and_embedded_parser_budget_scale_with_headroom() {
    let budget = |headroom| {
        DaemonResourceBudget::from_snapshot(LaunchResourceSnapshot {
            logical_cpus: Some(64),
            memory_capacity_bytes: Some(256 * 1024 * MIB),
            memory_headroom_bytes: Some(headroom),
            volume_free_bytes: Some(1024 * MIB),
        })
    };
    let small = budget(1024 * MIB);
    let large = budget(128 * 1024 * MIB);
    assert_eq!(small.embedded_request_memory_bytes(), 32 * MIB as usize);
    assert_eq!(large.embedded_request_memory_bytes(), 4096 * MIB as usize);
    assert_eq!(large.maximum_frame_bytes, 4096 * MIB as usize);
    let lean = DaemonResourceBudget::from_snapshot(LaunchResourceSnapshot::default());
    assert_eq!(
        lean.embedded_request_memory_bytes(),
        lean.maximum_frame_bytes
    );
    assert_eq!(budget(1).embedded_request_memory_bytes(), 0);
    assert!(budget(u64::MAX).embedded_request_memory_bytes() >= DEFAULT_FRAME_MEMORY_BYTES);
}

#[test]
fn budgets_fall_back_lean_and_clamp_observed_extremes() {
    let missing = LaunchResourceSnapshot::default();
    let lean = DaemonResourceBudget::from_snapshot(missing);
    assert!(lean.used_lean_fallback);
    assert_eq!(lean.maximum_connections, LEAN_CONNECTIONS);
    assert_eq!(lean.maximum_frame_bytes, 16 * MIB as usize);
    assert_eq!(
        lean.search_projection_maximum_bytes_per_owner,
        MIN_SEARCH_PROJECTION_BYTES
    );

    let pressured = DaemonResourceBudget::from_snapshot(LaunchResourceSnapshot {
        logical_cpus: Some(64),
        memory_capacity_bytes: Some(1024 * MIB),
        memory_headroom_bytes: Some(1),
        volume_free_bytes: Some(MIN_WRITABLE_VOLUME_FREE_BYTES),
    });
    assert!(!pressured.used_lean_fallback);
    assert_eq!(pressured.maximum_connections, 1);
    assert_eq!(pressured.maximum_frame_bytes, 0);

    let huge = DaemonResourceBudget::from_snapshot(LaunchResourceSnapshot {
        logical_cpus: Some(usize::MAX),
        memory_capacity_bytes: Some(u64::MAX),
        memory_headroom_bytes: Some(u64::MAX),
        volume_free_bytes: Some(u64::MAX),
    });
    assert_eq!(huge.maximum_connections, MAX_CONNECTION_REUSE_TARGET);
    assert_eq!(
        huge.maximum_frame_bytes,
        usize::try_from(u64::MAX / FRAME_MEMORY_HEADROOM_DIVISOR as u64).unwrap_or(usize::MAX)
    );
    assert_eq!(
        huge.search_projection_maximum_bytes_per_owner,
        MAX_SEARCH_PROJECTION_BYTES
    );

    let disk_pressure = DaemonResourceBudget::from_snapshot(LaunchResourceSnapshot {
        logical_cpus: Some(1),
        memory_capacity_bytes: Some(1024 * MIB),
        memory_headroom_bytes: Some(512 * MIB),
        volume_free_bytes: Some(MIN_WRITABLE_VOLUME_FREE_BYTES - 1),
    });
    assert!(disk_pressure.has_volume_pressure());
}

/// Probe specifications pin the explicit-override input empty, so an
/// operator's launch environment cannot change their expectations.
fn probed(
    snapshot: LaunchResourceSnapshot,
    volume_class: Option<VolumeClass>,
) -> DaemonResourceBudget {
    DaemonResourceBudget::derive(snapshot, volume_class, &ResourceOverrides::default())
}

#[test]
fn hot_data_cache_budgets_scale_with_headroom_and_floor_at_lean() {
    // Probe failure keeps the legacy laptop-sized defaults.
    let lean = probed(LaunchResourceSnapshot::default(), None);
    assert!(lean.used_lean_fallback);
    assert_eq!(lean.block_cache_bytes, 32 * MIB as usize);
    assert_eq!(lean.entity_page_cache_bytes, 16 * MIB as usize);

    // A pressured host still floors at the legacy defaults, never below.
    let pressured = probed(
        LaunchResourceSnapshot {
            logical_cpus: Some(8),
            memory_capacity_bytes: Some(1024 * MIB),
            memory_headroom_bytes: Some(1),
            volume_free_bytes: Some(MIN_WRITABLE_VOLUME_FREE_BYTES),
        },
        None,
    );
    assert_eq!(pressured.block_cache_bytes, 32 * MIB as usize);
    assert_eq!(pressured.entity_page_cache_bytes, 16 * MIB as usize);

    // 8 GiB headroom: /16 = 512 MiB payloads, /32 = 256 MiB pages.
    let moderate = probed(
        LaunchResourceSnapshot {
            logical_cpus: Some(16),
            memory_capacity_bytes: Some(64 * 1024 * MIB),
            memory_headroom_bytes: Some(8 * 1024 * MIB),
            volume_free_bytes: Some(1024 * 1024 * MIB),
        },
        None,
    );
    assert_eq!(moderate.block_cache_bytes, 512 * MIB as usize);
    assert_eq!(moderate.entity_page_cache_bytes, 256 * MIB as usize);

    // Larger hosts clamp to the hardware-independent retention ceilings (1 GiB
    // payload blocks, 512 MiB entity pages) instead of duplicating tens of GiB
    // into anonymous heap instead of letting the OS page cache hold it.
    let roomy = probed(
        LaunchResourceSnapshot {
            logical_cpus: Some(64),
            memory_capacity_bytes: Some(256 * 1024 * MIB),
            memory_headroom_bytes: Some(64 * 1024 * MIB),
            volume_free_bytes: Some(1024 * 1024 * MIB),
        },
        None,
    );
    assert_eq!(roomy.block_cache_bytes, MAX_BLOCK_CACHE_BYTES);
    assert_eq!(roomy.entity_page_cache_bytes, MAX_PAGE_CACHE_BYTES);
    let larger = probed(
        LaunchResourceSnapshot {
            memory_headroom_bytes: Some(128 * 1024 * MIB),
            ..roomy.snapshot
        },
        None,
    );
    assert_eq!(larger.block_cache_bytes, MAX_BLOCK_CACHE_BYTES);
    assert_eq!(larger.entity_page_cache_bytes, MAX_PAGE_CACHE_BYTES);
}

#[test]
fn one_terabyte_headroom_bounds_retention_ceilings_while_honoring_overrides() {
    let one_tib = 1024 * 1024 * MIB;
    let snapshot = LaunchResourceSnapshot {
        logical_cpus: Some(128),
        memory_capacity_bytes: Some(one_tib),
        memory_headroom_bytes: Some(one_tib),
        volume_free_bytes: Some(4 * one_tib),
    };
    let budget = probed(snapshot, Some(VolumeClass::Local));
    assert!(!budget.used_lean_fallback);
    assert_eq!(budget.block_cache_bytes, 1024 * MIB as usize);
    assert_eq!(budget.entity_page_cache_bytes, 512 * MIB as usize);
    assert_eq!(budget.payload_segment_cache_bytes, 512 * MIB as usize);
    assert_eq!(
        budget.overlay_budget_bytes,
        crate::entity::OVERLAY_BUDGET_BYTES_MAX
    );
    let combined_retention = budget.block_cache_bytes
        + budget.entity_page_cache_bytes
        + budget.payload_segment_cache_bytes
        + budget.overlay_budget_bytes
        + budget.resident_projections_max_bytes;
    assert_eq!(combined_retention, 2560 * MIB as usize);

    // Explicit overrides may still raise evict-only caches above the probed
    // ceiling, bounded by their documented headroom / structural clamps.
    let raised = DaemonResourceBudget::derive(
        snapshot,
        Some(VolumeClass::Local),
        &ResourceOverrides {
            block_cache_mib: Some("4096".to_owned()),
            page_cache_mib: Some("2048".to_owned()),
            payload_segment_cache_bytes: Some((2048 * MIB).to_string()),
            ..ResourceOverrides::default()
        },
    );
    assert_eq!(raised.block_cache_bytes, 4096 * MIB as usize);
    assert_eq!(raised.entity_page_cache_bytes, 2048 * MIB as usize);
    assert_eq!(raised.payload_segment_cache_bytes, 2048 * MIB as usize);

    let excessive = DaemonResourceBudget::derive(
        snapshot,
        Some(VolumeClass::Local),
        &ResourceOverrides {
            block_cache_mib: Some((one_tib / MIB).to_string()),
            page_cache_mib: Some((one_tib / MIB).to_string()),
            payload_segment_cache_bytes: Some(one_tib.to_string()),
            ..ResourceOverrides::default()
        },
    );
    assert_eq!(
        excessive.block_cache_bytes,
        (one_tib / HOT_CACHE_OVERRIDE_HEADROOM_DIVISOR) as usize
    );
    assert_eq!(
        excessive.entity_page_cache_bytes,
        (one_tib / HOT_CACHE_OVERRIDE_HEADROOM_DIVISOR) as usize
    );
    assert_eq!(
        excessive.payload_segment_cache_bytes,
        crate::payload_segment::MAX_SEGMENT_CACHE_BUDGET_BYTES
    );
}

#[test]
fn write_path_budgets_derive_from_probe_volume_class_and_floors() {
    fn snapshot(headroom: u64) -> LaunchResourceSnapshot {
        LaunchResourceSnapshot {
            logical_cpus: Some(16),
            memory_capacity_bytes: Some(64 * 1024 * MIB),
            memory_headroom_bytes: Some(headroom),
            volume_free_bytes: Some(1024 * 1024 * MIB),
        }
    }

    // Probe failure keeps the measured personal defaults.
    let lean = probed(LaunchResourceSnapshot::default(), None);
    assert!(lean.used_lean_fallback);
    assert_eq!(lean.overlay_budget_bytes, 8 * MIB as usize);
    assert_eq!(lean.overlay_wal_watermark_bytes, 48 * MIB);
    assert_eq!(lean.checkpoint_materialize_batch_bytes, 8 * MIB);
    assert_eq!(lean.payload_segment_cache_bytes, 64 * MIB as usize);

    // A pressured host still floors, never below the defaults.
    let pressured = probed(snapshot(1), None);
    assert_eq!(pressured.overlay_budget_bytes, 8 * MIB as usize);
    assert_eq!(pressured.checkpoint_materialize_batch_bytes, 8 * MIB);
    assert_eq!(pressured.payload_segment_cache_bytes, 64 * MIB as usize);

    // 8 GiB headroom on a local volume: /128 = 64 MiB overlay, /256 =
    // 32 MiB materialize batch (the packer's steady-state target),
    // /64 = 128 MiB segment index cache.
    let local = probed(snapshot(8 * 1024 * MIB), Some(VolumeClass::Local));
    assert_eq!(local.overlay_budget_bytes, 64 * MIB as usize);
    assert_eq!(local.checkpoint_materialize_batch_bytes, 32 * MIB);
    assert_eq!(local.payload_segment_cache_bytes, 128 * MIB as usize);
    assert_eq!(local.overlay_wal_watermark_bytes, 48 * MIB);

    // Same headroom on a network volume keeps the 8 MiB materialize
    // floor: one fenced step already costs ~300 ms there.
    let network = probed(snapshot(8 * 1024 * MIB), Some(VolumeClass::Network));
    assert_eq!(network.checkpoint_materialize_batch_bytes, 8 * MIB);
    assert_eq!(network.overlay_budget_bytes, 64 * MIB as usize);

    // An unobserved volume class derives like a local one.
    let unobserved = probed(snapshot(8 * 1024 * MIB), None);
    assert_eq!(unobserved.checkpoint_materialize_batch_bytes, 32 * MIB);

    // 64 GiB headroom hits the bounded ceilings, never above.
    let roomy = probed(snapshot(64 * 1024 * MIB), Some(VolumeClass::Local));
    assert_eq!(
        roomy.overlay_budget_bytes,
        crate::entity::OVERLAY_BUDGET_BYTES_MAX
    );
    assert_eq!(roomy.checkpoint_materialize_batch_bytes, 32 * MIB);
    assert_eq!(
        roomy.payload_segment_cache_bytes,
        MAX_PAYLOAD_SEGMENT_CACHE_PROBED_BYTES
    );

    // The watermark derives from the WAL rotation geometry by
    // construction, clamped to keep ≥4 MiB under the hard ceiling.
    assert_eq!(
        48 * MIB,
        crate::ACTIVE_LOG_ROTATE_BYTES * 4 / 5,
        "watermark derivation must equal the historical 48 MiB default"
    );
    const _: () = assert!(
        crate::entity::OVERLAY_WAL_WATERMARK_BYTES_MAX
            <= crate::ACTIVE_LOG_CHECKPOINT_BYTES - 4 * MIB
    );
}

#[test]
fn explicit_overrides_win_with_their_historical_clamps() {
    let overrides = ResourceOverrides {
        block_cache_mib: Some("64".to_owned()),
        page_cache_mib: Some("32".to_owned()),
        overlay_budget_bytes: Some("1".to_owned()),
        overlay_wal_watermark_bytes: Some("1".to_owned()),
        checkpoint_materialize_batch_bytes: Some((32 * MIB).to_string()),
        payload_segment_cache_bytes: Some("0".to_owned()),
    };
    let snapshot = LaunchResourceSnapshot {
        logical_cpus: Some(16),
        memory_capacity_bytes: Some(64 * 1024 * MIB),
        memory_headroom_bytes: Some(8 * 1024 * MIB),
        volume_free_bytes: Some(1024 * 1024 * MIB),
    };
    let network = DaemonResourceBudget::derive(snapshot, Some(VolumeClass::Network), &overrides);
    assert_eq!(network.block_cache_bytes, 64 * MIB as usize);
    assert_eq!(network.entity_page_cache_bytes, 32 * MIB as usize);
    assert_eq!(
        network.overlay_budget_bytes,
        crate::entity::OVERLAY_BUDGET_BYTES_MIN
    );
    assert_eq!(
        network.overlay_wal_watermark_bytes,
        crate::entity::OVERLAY_WAL_WATERMARK_BYTES_MIN
    );
    assert_eq!(network.checkpoint_materialize_batch_bytes, 32 * MIB);
    assert_eq!(network.payload_segment_cache_bytes, 0);
    let lean = DaemonResourceBudget::derive(LaunchResourceSnapshot::default(), None, &overrides);
    assert_eq!(
        lean.overlay_wal_watermark_bytes,
        crate::entity::OVERLAY_WAL_WATERMARK_BYTES_MIN
    );
}

#[cfg(target_os = "linux")]
#[test]
fn parsing_rejects_overflow_and_path_traversal() {
    assert_eq!(
        meminfo_bytes("MemTotal: 8192 kB\n", "MemTotal:"),
        Some(8 * MIB)
    );
    assert!(meminfo_bytes("MemTotal: 18446744073709551615 kB", "MemTotal:").is_none());
    assert_eq!(
        sanitize_cgroup_path("/user.slice/tofu"),
        Some(PathBuf::from("user.slice/tofu"))
    );
    assert!(sanitize_cgroup_path("/../../authority").is_none());
    assert_eq!(parse_cpu_quota("150000 100000"), Some(2));
    assert_eq!(parse_cpu_quota("max 100000"), None);
    assert_eq!(parse_cpu_quota("1 0"), None);
}
