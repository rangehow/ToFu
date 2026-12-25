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
