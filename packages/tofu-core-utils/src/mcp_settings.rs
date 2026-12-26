//! The API, resident and MCP host share the per-owner Settings file lock.

#[cfg(not(unix))]
use fs2::FileExt;
#[cfg(unix)]
use rustix::fs::{flock, open, FlockOperation, Mode, OFlags};
use serde_json::{json, Map, Value};
use std::fs::File;
#[cfg(not(unix))]
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::Path;
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpSettingsError {
    Missing,
    Changed,
    Unavailable,
}

impl McpSettingsError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Missing => "mcp_server_not_found",
            Self::Changed => "mcp_connect_config_changed",
            Self::Unavailable => "mcp_config_unavailable",
        }
    }
}

/// Holds the sibling lock until the caller finishes publishing the live change.
pub struct McpSettingsFile<'a> {
    path: &'a Path,
    rows: Map<String, Value>,
    _lock: File,
}

impl<'a> McpSettingsFile<'a> {
    pub fn open(path: &'a Path) -> Result<Self, McpSettingsError> {
        #[cfg(unix)]
        let (lock, file) = {
            let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let mode = Mode::RUSR | Mode::WUSR;
            let lock = File::from(
                open(
                    path.with_extension("json.lock"),
                    OFlags::RDWR | OFlags::CREATE | flags,
                    mode,
                )
                .map_err(open_error)?,
            );
            if !lock.metadata().is_ok_and(|metadata| metadata.is_file()) {
                return Err(McpSettingsError::Unavailable);
            }
            flock(&lock, FlockOperation::NonBlockingLockExclusive)
                .map_err(|_| McpSettingsError::Unavailable)?;
            let file =
                File::from(open(path, OFlags::RDONLY | flags, Mode::empty()).map_err(open_error)?);
            (lock, file)
        };
        #[cfg(not(unix))]
        let (lock, file) = {
            let lock_path = path.with_extension("json.lock");
            if let Ok(meta) = fs::symlink_metadata(&lock_path) {
                if meta.file_type().is_symlink() {
                    return Err(McpSettingsError::Unavailable);
                }
            }
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(&lock_path)
                .map_err(io_open_error)?;
            if !lock.metadata().is_ok_and(|metadata| metadata.is_file()) {
                return Err(McpSettingsError::Unavailable);
            }
            lock.try_lock_exclusive()
                .map_err(|_| McpSettingsError::Unavailable)?;
            let meta = fs::symlink_metadata(path).map_err(io_open_error)?;
            if meta.file_type().is_symlink() {
                return Err(McpSettingsError::Unavailable);
            }
            let file = File::open(path).map_err(io_open_error)?;
            (lock, file)
        };
        let metadata = file.metadata().map_err(|_| McpSettingsError::Unavailable)?;
        let limit = MAX_FRAME_BODY_BYTES as u64;
        if !metadata.is_file() || metadata.len() > limit {
            return Err(McpSettingsError::Unavailable);
        }
        let mut buf = Vec::new();
        file.take(limit.saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|_| McpSettingsError::Unavailable)?;
        if buf.len() > MAX_FRAME_BODY_BYTES {
            return Err(McpSettingsError::Unavailable);
        }
        let rows = serde_json::from_slice(&buf).map_err(|_| McpSettingsError::Unavailable)?;
        Ok(Self {
            path,
            rows,
            _lock: lock,
        })
    }

    pub fn confirm(self, name: &str, expected: &Value) -> Result<Self, McpSettingsError> {
        if self.rows.get(name) != Some(expected) {
            return Err(McpSettingsError::Changed);
        }
        Ok(self)
    }

    pub fn server(&self, name: &str) -> Option<&Value> {
        self.rows.get(name)
    }

    pub fn remove(self, name: &str, expected: Option<&Value>) -> Result<(), McpSettingsError> {
        if self.server(name) != expected {
            return Err(McpSettingsError::Changed);
        }
        self.remove_row(name)
    }

    pub fn remove_offline(path: &'a Path, name: &str) -> Result<(), McpSettingsError> {
        match Self::open(path) {
            Ok(file) => file.remove_row(name),
            Err(McpSettingsError::Missing) => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn remove_row(mut self, name: &str) -> Result<(), McpSettingsError> {
        if self.rows.remove(name).is_some() {
            self.commit()?;
        }
        Ok(())
    }

    pub fn enable(
        mut self,
        name: &str,
        expected: &Value,
        enabled: &Value,
    ) -> Result<Self, McpSettingsError> {
        match self.rows.get(name) {
            Some(current) if current == enabled => Ok(self),
            Some(current) if current == expected => {
                self.rows.insert(name.to_owned(), enabled.clone());
                self.commit()
            }
            _ => Err(McpSettingsError::Changed),
        }
    }

    pub fn replace_disabled_tools(
        mut self,
        name: &str,
        tools: &[String],
    ) -> Result<Self, McpSettingsError> {
        let Some(row) = self.rows.get_mut(name) else {
            return Err(McpSettingsError::Missing);
        };
        let row = row.as_object_mut().ok_or(McpSettingsError::Unavailable)?;
        let replacement = json!(tools);
        if row.get("disabled_tools") == Some(&replacement) {
            return Ok(self);
        }
        row.insert("disabled_tools".to_owned(), replacement);
        self.commit()
    }

    fn commit(self) -> Result<Self, McpSettingsError> {
        crate::json_store::replace_json_atomically(self.path, &self.rows)
            .map_err(|_| McpSettingsError::Unavailable)?;
        Ok(self)
    }
}

impl Drop for McpSettingsFile<'_> {
    fn drop(&mut self) {
        // Explicitly release the open-file-description lock before closing the
        // descriptor. If a sibling thread concurrently calls fork() before
        // execve() closes O_CLOEXEC descriptors (e.g. launching a stdio MCP
        // server via pre_exec), closing only the parent's fd would leave the
        // flock held until the child finishes execve(), causing spurious
        // `mcp_config_unavailable` rejections.
        #[cfg(unix)]
        {
            let _ = flock(&self._lock, FlockOperation::Unlock);
        }
        #[cfg(not(unix))]
        {
            let _ = self._lock.unlock();
        }
    }
}

#[cfg(unix)]
fn open_error(error: rustix::io::Errno) -> McpSettingsError {
    match error {
        rustix::io::Errno::NOENT => McpSettingsError::Missing,
        _ => McpSettingsError::Unavailable,
    }
}

#[cfg(not(unix))]
fn io_open_error(error: std::io::Error) -> McpSettingsError {
    match error.kind() {
        std::io::ErrorKind::NotFound => McpSettingsError::Missing,
        _ => McpSettingsError::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    #[test]
    fn mcp_settings_error_codes_match_contract() {
        assert_eq!(McpSettingsError::Missing.code(), "mcp_server_not_found");
        assert_eq!(
            McpSettingsError::Changed.code(),
            "mcp_connect_config_changed"
        );
        assert_eq!(
            McpSettingsError::Unavailable.code(),
            "mcp_config_unavailable"
        );
    }

    #[test]
    fn open_rejects_missing_corrupt_locked_and_symlinked_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.json");

        // Missing file -> Missing
        assert!(matches!(
            McpSettingsFile::open(&path),
            Err(McpSettingsError::Missing)
        ));

        // Corrupt JSON -> Unavailable
        fs::write(&path, "{bad-json").unwrap();
        assert!(matches!(
            McpSettingsFile::open(&path),
            Err(McpSettingsError::Unavailable)
        ));

        // Valid file: second concurrent open while lock is held -> Unavailable
        fs::write(&path, r#"{"srv":{"enabled":false}}"#).unwrap();
        let held = McpSettingsFile::open(&path).unwrap();
        assert!(matches!(
            McpSettingsFile::open(&path),
            Err(McpSettingsError::Unavailable)
        ));
        drop(held);

        // Symlinked settings path rejected via O_NOFOLLOW -> Unavailable
        #[cfg(unix)]
        {
            let real = dir.path().join("real.json");
            let link = dir.path().join("link.json");
            fs::write(&real, r#"{"srv":{"enabled":true}}"#).unwrap();
            symlink(&real, &link).unwrap();
            assert!(matches!(
                McpSettingsFile::open(&link),
                Err(McpSettingsError::Unavailable)
            ));
        }
    }

    #[test]
    fn confirm_enable_disabled_tools_and_remove_enforce_cas_and_atomic_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.json");
        let initial = json!({"enabled": false, "command": "npx"});
        let enabled = json!({"enabled": true, "command": "npx"});
        fs::write(
            &path,
            serde_json::to_string(&json!({"srv": initial, "other": "not-an-object"})).unwrap(),
        )
        .unwrap();

        // confirm: mismatch -> Changed, match -> Ok
        assert!(matches!(
            McpSettingsFile::open(&path)
                .unwrap()
                .confirm("srv", &enabled),
            Err(McpSettingsError::Changed)
        ));
        let confirmed = McpSettingsFile::open(&path)
            .unwrap()
            .confirm("srv", &initial)
            .unwrap();
        assert_eq!(confirmed.server("srv"), Some(&initial));
        drop(confirmed);

        // enable: wrong expected -> Changed; matching expected transitions and persists
        assert!(matches!(
            McpSettingsFile::open(&path).unwrap().enable(
                "srv",
                &json!({"enabled": "wrong"}),
                &enabled
            ),
            Err(McpSettingsError::Changed)
        ));
        let transitioned = McpSettingsFile::open(&path)
            .unwrap()
            .enable("srv", &initial, &enabled)
            .unwrap();
        assert_eq!(transitioned.server("srv"), Some(&enabled));
        drop(transitioned);

        // enable is idempotent when already equal to target enabled value
        let idem = McpSettingsFile::open(&path)
            .unwrap()
            .enable("srv", &initial, &enabled)
            .unwrap();
        assert_eq!(idem.server("srv"), Some(&enabled));
        drop(idem);

        // replace_disabled_tools: missing -> Missing, non-object -> Unavailable, update persists
        assert!(matches!(
            McpSettingsFile::open(&path)
                .unwrap()
                .replace_disabled_tools("absent", &["t1".into()]),
            Err(McpSettingsError::Missing)
        ));
        assert!(matches!(
            McpSettingsFile::open(&path)
                .unwrap()
                .replace_disabled_tools("other", &["t1".into()]),
            Err(McpSettingsError::Unavailable)
        ));
        let updated = McpSettingsFile::open(&path)
            .unwrap()
            .replace_disabled_tools("srv", &["tool_a".into(), "tool_b".into()])
            .unwrap();
        assert_eq!(
            updated.server("srv").unwrap()["disabled_tools"],
            json!(["tool_a", "tool_b"])
        );
        // Idempotent second call with identical list
        let updated2 = updated
            .replace_disabled_tools("srv", &["tool_a".into(), "tool_b".into()])
            .unwrap();
        let expected_after_tools = updated2.server("srv").unwrap().clone();
        drop(updated2);

        // remove: stale expected -> Changed, matching expected removes and persists
        assert!(matches!(
            McpSettingsFile::open(&path)
                .unwrap()
                .remove("srv", Some(&initial)),
            Err(McpSettingsError::Changed)
        ));
        McpSettingsFile::open(&path)
            .unwrap()
            .remove("srv", Some(&expected_after_tools))
            .unwrap();
        assert_eq!(McpSettingsFile::open(&path).unwrap().server("srv"), None);

        // remove_offline succeeds on missing file and removes existing entries
        let missing_path = dir.path().join("nonexistent.json");
        McpSettingsFile::remove_offline(&missing_path, "srv").unwrap();
        McpSettingsFile::remove_offline(&path, "other").unwrap();
        assert_eq!(McpSettingsFile::open(&path).unwrap().server("other"), None);
    }

    #[test]
    fn open_rejects_oversized_file_and_fifo() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.json");
        let mut exact = br#"{"srv":{"enabled":true}}"#.to_vec();
        exact.resize(MAX_FRAME_BODY_BYTES, b' ');
        fs::write(&path, &exact).unwrap();
        assert!(McpSettingsFile::open(&path).is_ok());

        exact.push(b' ');
        fs::write(&path, &exact).unwrap();
        assert!(matches!(
            McpSettingsFile::open(&path),
            Err(McpSettingsError::Unavailable)
        ));

        #[cfg(unix)]
        {
            fs::remove_file(&path).unwrap();
            crate::json_store::test_make_fifo(&path);
            let path_clone = path.clone();
            let result = crate::json_store::test_run_nonblocking(
                &path,
                "McpSettingsFile::open",
                move || McpSettingsFile::open(&path_clone).err(),
            );
            assert_eq!(result, Some(McpSettingsError::Unavailable));
        }
    }

    #[test]
    fn drop_unlocks_even_when_lock_fd_is_duplicated_across_fork() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.json");
        fs::write(&path, r#"{"srv":{"enabled":true}}"#).unwrap();

        let held = McpSettingsFile::open(&path).unwrap();
        // Simulate a forked child briefly inheriting the open file description
        // before execve() closes O_CLOEXEC fds.
        let inherited_dup = held._lock.try_clone().unwrap();
        drop(held);

        let reopened = McpSettingsFile::open(&path);
        assert!(
            reopened.is_ok(),
            "Drop must explicitly unlock the flock even if a duplicated fd outlives it"
        );
        drop(reopened);
        drop(inherited_dup);
    }
}
