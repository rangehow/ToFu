//! Tests for `ArtifactOffloadPort::needs_durable_archive_when_scratch_saved`
//! and single-write local scratch offloading vs durable quote-provenance preservation.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

#[test]
fn large_tool_result_scratch_offload_skips_redundant_duplicate_write_when_unneeded() {
    struct PureScratchOffload {
        offload_calls: AtomicUsize,
    }
    impl ArtifactOffloadPort for PureScratchOffload {
        fn offload_tool_result(
            &self,
            _id: &str,
            _tool: &str,
            _content: &str,
        ) -> Result<String, String> {
            self.offload_calls.fetch_add(1, Ordering::SeqCst);
            Ok("should-not-be-written".into())
        }

        fn offload_to_scratch_file(
            &self,
            id: &str,
            _tool: &str,
            _content: &str,
        ) -> Option<std::path::PathBuf> {
            Some(std::path::PathBuf::from(format!("/scratch/{id}.txt")))
        }

        fn needs_durable_archive_when_scratch_saved(&self) -> bool {
            false
        }
    }
    let offloader = PureScratchOffload {
        offload_calls: AtomicUsize::new(0),
    };
    let big = format!("HEAD-{}TAIL", "B".repeat(30_000));
    let notice =
        maybe_offload_large_tool_result(Some(&offloader), "tc2", "run_command", &big, 10_000)
            .unwrap();
    assert_eq!(
        offloader.offload_calls.load(Ordering::SeqCst),
        0,
        "pure scratch offloader must not write the scratch file twice"
    );
    assert_eq!(notice.artifact_id, "/scratch/tc2.txt");
    assert!(notice.preview.contains("read_file"));
    assert!(notice.preview.contains("/scratch/tc2.txt"));
    assert!(!notice.preview.contains("read_artifact"));

    // Durable-backed offloaders (default `needs_durable_archive_when_scratch_saved() == true`)
    // still persist their archive ID for working-fact quote provenance while surfacing `read_file`.
    struct DurableBackedOffload {
        offload_calls: AtomicUsize,
    }
    impl ArtifactOffloadPort for DurableBackedOffload {
        fn offload_tool_result(
            &self,
            id: &str,
            _tool: &str,
            _content: &str,
        ) -> Result<String, String> {
            self.offload_calls.fetch_add(1, Ordering::SeqCst);
            Ok(format!("tool-art-{id}"))
        }

        fn offload_to_scratch_file(
            &self,
            id: &str,
            _tool: &str,
            _content: &str,
        ) -> Option<std::path::PathBuf> {
            Some(std::path::PathBuf::from(format!("/scratch/{id}.txt")))
        }
    }
    let durable = DurableBackedOffload {
        offload_calls: AtomicUsize::new(0),
    };
    let durable_notice =
        maybe_offload_large_tool_result(Some(&durable), "tc3", "read_file", &big, 10_000).unwrap();
    assert_eq!(durable.offload_calls.load(Ordering::SeqCst), 1);
    assert_eq!(durable_notice.artifact_id, "tool-art-tc3");
    assert!(durable_notice.preview.contains("read_file"));
}
