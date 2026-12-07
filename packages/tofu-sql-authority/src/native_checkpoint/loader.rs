//! Direct statically linked `tofu-runtime` checkpoint storage ABI v3 bindings.

use tofu_runtime::checkpoint_storage_abi as abi;

use super::ABI_VERSION;

pub use abi::Callback as CheckpointCallbackFn;

/// Verify that the statically linked `tofu-runtime` checkpoint ABI matches `ABI_VERSION`.
pub fn verify_abi_version() -> Result<(), String> {
    if abi::tofu_checkpoint_storage_abi_version() != ABI_VERSION {
        return Err("native SQL checkpoint ABI differs".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_checkpoint::STATUS_UNKNOWN_HANDLE;

    #[test]
    fn static_runtime_abi_version_matches_and_rejects_unknown_handle() {
        verify_abi_version().expect("statically linked tofu-runtime ABI version must match");
        assert_eq!(abi::tofu_checkpoint_storage_close(0), STATUS_UNKNOWN_HANDLE);
    }
}
