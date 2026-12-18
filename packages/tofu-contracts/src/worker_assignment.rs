//! Identity of durable project Worker assignment records.

use sha2::{Digest, Sha256};

pub const NAMESPACE: &str = "project.worker.assignment.v1";
pub const LEGACY_KEY_PREFIX: &str = "asgn-";
pub const SQL_OWNER_SCOPED_CAPABILITY: &str = "ownerScopedWorkerAssignments";

/// The Worker conversation id for `assignment_id`.
///
/// This is the single identity used when a delegated Worker conversation is
/// created (`worker_conversation_id` on the assignment record), when that
/// Worker's `integration_checkpoint` submits its own `conversation_id` to the
/// landing queue, and when the queue canonicalizes an assignment id
/// (`asgn-*`) submitted by the Coordinator's `review_project_work`.
pub fn worker_conversation_id(assignment_id: &str) -> String {
    let digest = Sha256::digest(assignment_id.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!("worker-{}", &hex[..16])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_conversation_id_matches_the_delegated_worker_conversation_name() {
        assert_eq!(
            worker_conversation_id("asgn-711fda8d669e"),
            "worker-13a2f913db45b4a4"
        );
    }
}
