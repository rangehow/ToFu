//! Offline synthetic specs for Resource Fabric SSH discovery output parsing.
//!
//! These exercise `parse_discovery_output` with probe-stdout fixtures only:
//! no SSH connection, host, device, or external service is touched.

use tofu_resource_fabric::adapters::ssh::parse_discovery_output;
use tofu_resource_fabric::{NodeId, NodeManifest};

fn parse(stdout: &str) -> NodeManifest {
    parse_discovery_output(
        NodeId::parse("ssh-fixture").unwrap(),
        "SSH fixture",
        stdout,
        1_700_000_000.0,
        300.0,
    )
    .unwrap()
}

#[test]
fn nvidia_smi_tool_presence_alone_does_not_synthesize_a_gpu() {
    let manifest =
        parse("os=linux\narch=x86_64\ncpus=16\nmem_kb=67108864\ntool=python3\ntool=nvidia-smi\n");
    assert!(!manifest.has_gpu(), "{manifest:?}");
    let compute = manifest.compute.as_ref().unwrap();
    assert!(compute.accelerators.is_empty(), "{compute:?}");
    assert!(
        manifest.dynamic_state.is_none(),
        "{:?}",
        manifest.dynamic_state
    );
    assert!(manifest.has_toolchain("cuda"));
}

#[test]
fn malformed_or_failed_gpu_probe_rows_do_not_report_gpu_or_zero_vram() {
    for stdout in [
        "os=linux\narch=x86_64\ntool=nvidia-smi\ngpu=Failed to initialize NVML: Unknown Error||\n",
        "os=linux\narch=x86_64\ntool=nvidia-smi\ngpu=Failed to initialize NVML: Unknown Error|N/A|N/A\n",
        "os=linux\narch=x86_64\ntool=nvidia-smi\ngpu=NVIDIA H100 80GB|0|0\n",
        "os=linux\narch=x86_64\ntool=nvidia-smi\ngpu=|81920|65536\n",
        "os=linux\narch=x86_64\ntool=nvidia-smi\ngpu=\n",
        // Without the tool line too: a failed query row alone must not synthesize a GPU.
        "os=linux\narch=x86_64\ngpu=Failed to initialize NVML: Unknown Error||\n",
        "os=linux\narch=x86_64\ngpu=NVIDIA H100 80GB|0|0\n",
    ] {
        let manifest = parse(stdout);
        let compute = manifest.compute.as_ref().unwrap();
        assert!(
            compute.accelerators.is_empty(),
            "{stdout:?} -> {compute:?}"
        );
        assert!(
            manifest.dynamic_state.is_none(),
            "{stdout:?} -> {:?}",
            manifest.dynamic_state
        );
    }
}

#[test]
fn incomplete_free_vram_measurements_are_not_reported_as_zero() {
    let manifest = parse(
        "os=linux\narch=x86_64\ncpus=16\nmem_kb=67108864\ntool=nvidia-smi\n\
         gpu=NVIDIA H100 80GB|81920|65536\ngpu=NVIDIA H100 80GB|81920|N/A\n",
    );
    let compute = manifest.compute.as_ref().unwrap();
    assert_eq!(compute.accelerators.len(), 1);
    assert_eq!(
        compute.accelerators[0].model.as_deref(),
        Some("NVIDIA H100 80GB")
    );
    assert_eq!(compute.accelerators[0].count, 2);
    assert_eq!(compute.accelerators[0].memory_gib_per_device, Some(80.0));
    assert!(
        manifest.dynamic_state.is_none(),
        "a partial free-VRAM sample must not report the unreadable device as zero: {:?}",
        manifest.dynamic_state
    );
}

#[test]
fn unknown_primary_probe_values_stay_absent_while_measured_free_vram_survives() {
    let manifest = parse(
        "os=linux\narch=x86_64\ntool=nvidia-smi\ngpu=NVIDIA L4|N/A|65536\n\
         gpu=NVIDIA L4|23034|12288\n",
    );
    let compute = manifest.compute.as_ref().unwrap();
    assert_eq!(compute.accelerators.len(), 2, "{compute:?}");
    assert!(compute.accelerators.iter().any(|acc| {
        acc.model.as_deref() == Some("NVIDIA L4")
            && acc.memory_gib_per_device.is_none()
            && acc.count == 1
    }));
    assert!(compute.accelerators.iter().any(|acc| {
        acc.model.as_deref() == Some("NVIDIA L4")
            && acc.memory_gib_per_device == Some(22.5)
            && acc.count == 1
    }));
    // 64 GiB + 12 GiB across the two fully measured free values.
    assert_eq!(
        manifest
            .dynamic_state
            .as_ref()
            .unwrap()
            .accelerator_free_gib,
        Some(76.0)
    );
}

#[test]
fn explicit_zero_free_vram_with_a_positive_total_is_a_measured_zero() {
    let manifest = parse("os=linux\narch=x86_64\ngpu=NVIDIA H100 80GB|81920|0\n");
    let compute = manifest.compute.as_ref().unwrap();
    assert_eq!(compute.accelerators.len(), 1);
    assert_eq!(compute.accelerators[0].memory_gib_per_device, Some(80.0));
    let dynamic = manifest.dynamic_state.as_ref().unwrap();
    assert_eq!(dynamic.accelerator_free_gib, Some(0.0));
    assert_eq!(dynamic.observed_at, 1_700_000_000.0);
}

#[test]
fn empty_or_unrecognized_probe_output_fails_closed_instead_of_fresh_defaults() {
    for stdout in [
        "",
        "   \n\t\n",
        "Failed to initialize NVML: Unknown Error\n",
        "garbage=1\n",
    ] {
        let result = parse_discovery_output(
            NodeId::parse("ssh-fixture").unwrap(),
            "SSH fixture",
            stdout,
            1_700_000_000.0,
            300.0,
        );
        assert!(
            result.is_err(),
            "{stdout:?} must not become a fresh manifest"
        );
    }
}

#[test]
fn all_empty_recognized_probe_keys_do_not_create_a_fresh_manifest() {
    for stdout in [
        // The real script always prints these four headers even when every
        // local command fails; empty values are not observed facts.
        "os=\narch=\ncpus=\nmem_kb=\n",
        "os=  \narch= \ncpus=\nmem_kb=\n",
        "os=\narch=\ncpus=0\nmem_kb=0\ntool=\ngpu=\nstorage=\n",
        "os=\narch=\ncpus=\nmem_kb=\ntool=\ngpu=Model||\nstorage=0\n",
    ] {
        let result = parse_discovery_output(
            NodeId::parse("ssh-fixture").unwrap(),
            "SSH fixture",
            stdout,
            1_700_000_000.0,
            300.0,
        );
        assert!(
            result.is_err(),
            "{stdout:?} must not become a fresh manifest"
        );
    }
}

#[test]
fn successful_probe_with_zero_gpus_stays_fresh() {
    let manifest = parse("os=linux\narch=x86_64\ncpus=8\nmem_kb=8388608\ntool=git\n");
    assert_eq!(
        manifest.inventory.discovery_state,
        tofu_resource_fabric::discovery::DiscoveryState::Basic
    );
    let compute = manifest.compute.as_ref().unwrap();
    assert_eq!(compute.cpu_cores, Some(8));
    assert_eq!(compute.memory_gib, Some(8.0));
    assert!(compute.accelerators.is_empty(), "{compute:?}");
    assert!(manifest.dynamic_state.is_none());
    assert!(manifest.has_toolchain("git"));
}

#[test]
fn partial_bad_gpu_rows_keep_valid_cards_without_aggregating_free_vram() {
    let manifest = parse(
        "os=linux\narch=x86_64\ncpus=8\nmem_kb=8388608\n\
         gpu=NVIDIA H100 80GB|81920|65536\ngpu=\ngpu=Failed to initialize NVML: Unknown Error||\n",
    );
    let compute = manifest.compute.as_ref().unwrap();
    assert_eq!(compute.accelerators.len(), 1, "{compute:?}");
    assert_eq!(
        compute.accelerators[0].model.as_deref(),
        Some("NVIDIA H100 80GB")
    );
    assert_eq!(compute.accelerators[0].memory_gib_per_device, Some(80.0));
    assert!(
        manifest.dynamic_state.is_none(),
        "a malformed sibling row makes the aggregate free-VRAM sample incomplete: {:?}",
        manifest.dynamic_state
    );
}

#[test]
fn cli_parse_discovery_entrypoint_rejects_empty_keys_and_accepts_zero_cards() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    use tofu_resource_fabric::discovery::DiscoveryState;

    let run = |stdout: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_tofu-fabric"))
            .arg("ssh-parse-discovery")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the fabric binary starts");
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(
                serde_json::to_string(&serde_json::json!({
                    "node_id": "ssh-fixture",
                    "name": "SSH fixture",
                    "stdout": stdout,
                    "now": 1_700_000_000.0,
                    "ttl_seconds": 300.0,
                }))
                .unwrap()
                .as_bytes(),
            )
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("CLI emits JSON");
        (output.status.code().unwrap_or(-1), value)
    };

    let (code, rejected) = run("os=\narch=\ncpus=\nmem_kb=\n");
    assert_ne!(code, 0, "{rejected}");
    assert_eq!(rejected["ok"], false, "{rejected}");

    let (code, accepted) = run("os=linux\narch=x86_64\ncpus=8\nmem_kb=8388608\ntool=git\n");
    assert_eq!(code, 0, "{accepted}");
    assert_eq!(accepted["ok"], true, "{accepted}");
    assert_eq!(
        accepted["manifest"]["inventory"]["discovery_state"],
        serde_json::json!(DiscoveryState::Basic)
    );
    assert!(accepted["manifest"].get("compute").is_some(), "{accepted}");
    assert!(
        accepted["manifest"]["compute"]
            .get("accelerators")
            .is_none(),
        "zero-GPU success must not synthesize accelerators: {accepted}"
    );
}
