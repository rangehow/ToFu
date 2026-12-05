//! Conditional mutation of the native MCP host's bound Settings row.

use rustix::fs::{flock, open, FlockOperation, Mode, OFlags};
use serde_json::Value;
use std::fs::File;
use std::path::Path;

const UNAVAILABLE: &str = "mcp_config_unavailable";

/// Persist the successful handshake's exact configuration. The returned lock
/// protects the interval through publication in the live bridge.
pub(crate) fn enable(
    path: &Path,
    name: &str,
    expected: &Value,
    enabled: &Value,
) -> Result<File, &'static str> {
    // The API Settings writer takes the same sibling lock. Never wait on
    // another writer while holding the prepared MCP peer open.
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mode = Mode::RUSR | Mode::WUSR;
    let lock = File::from(
        open(
            path.with_extension("json.lock"),
            OFlags::RDWR | OFlags::CREATE | flags,
            mode,
        )
        .map_err(|_| UNAVAILABLE)?,
    );
    if !lock.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(UNAVAILABLE);
    }
    flock(&lock, FlockOperation::NonBlockingLockExclusive).map_err(|_| UNAVAILABLE)?;
    let file = match open(path, OFlags::RDONLY | flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Err("mcp_connect_config_changed"),
        Err(_) => return Err(UNAVAILABLE),
    };
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(UNAVAILABLE);
    }
    let mut rows: serde_json::Map<String, Value> =
        serde_json::from_reader(file).map_err(|_| UNAVAILABLE)?;
    match rows.get(name) {
        Some(current) if current == enabled => {}
        Some(current) if current == expected => {
            rows.insert(name.to_owned(), enabled.clone());
            tofu_core_utils::json_store::replace_json_atomically(path, &Value::Object(rows))
                .map_err(|_| UNAVAILABLE)?;
        }
        _ => return Err("mcp_connect_config_changed"),
    }
    Ok(lock)
}
