//! Runtime adapter for the shared kernel writer-death proof.

use crate::checkpoint_journal::Error;
use serde_json::Value;
use tofu_process_identity::checkpoint_writer as proof;

pub use proof::capture;

fn runtime_error(error: proof::Error) -> Error {
    match error {
        proof::Error::Invalid => Error::Invalid,
        proof::Error::Storage => Error::Storage,
    }
}

pub fn quiescent(identity: &Value) -> Result<bool, Error> {
    proof::quiescent(identity).map_err(runtime_error)
}

pub fn legacy_research_writer_quiescent(identity: &Value) -> Result<bool, Error> {
    proof::legacy_research_writer_quiescent(identity).map_err(runtime_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn current_live_process_is_not_quiescent_and_malformed_identity_is_invalid() {
        let current = capture().expect("linux captures current writer process identity");
        assert_eq!(quiescent(&current), Ok(false));

        // Legacy research writer uses {"host": ...}; missing host -> Invalid, foreign host -> Ok(false)
        assert_eq!(
            legacy_research_writer_quiescent(&json!({})),
            Err(Error::Invalid)
        );
        assert_eq!(
            legacy_research_writer_quiescent(&json!({"host": "foreign-host.invalid"})),
            Ok(false)
        );

        // Empty identity without matching boot_id conservatively returns Ok(false)
        assert_eq!(quiescent(&json!({})), Ok(false));

        // Recycled start_ticks for current pid on same boot proves original writer is quiescent
        let mut stale_start = current.clone();
        stale_start["start_ticks"] = json!(current["start_ticks"]
            .as_u64()
            .unwrap()
            .wrapping_add(1)
            .max(1));
        assert_eq!(quiescent(&stale_start), Ok(true));

        // Same boot/namespace with invalid pid=0 returns Err(Error::Invalid)
        let mut bad_pid = current.clone();
        bad_pid["pid"] = json!(0);
        assert_eq!(quiescent(&bad_pid), Err(Error::Invalid));
    }
}
