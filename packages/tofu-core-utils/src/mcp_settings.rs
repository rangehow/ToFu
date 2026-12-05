//! The API, resident and MCP host share the per-owner Settings file lock.

use rustix::fs::{flock, open, FlockOperation, Mode, OFlags};
use serde_json::{json, Map, Value};
use std::fs::File;
use std::path::Path;

#[derive(Clone, Copy)]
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
        if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
            return Err(McpSettingsError::Unavailable);
        }
        let rows = serde_json::from_reader(file).map_err(|_| McpSettingsError::Unavailable)?;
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

fn open_error(error: rustix::io::Errno) -> McpSettingsError {
    match error {
        rustix::io::Errno::NOENT => McpSettingsError::Missing,
        _ => McpSettingsError::Unavailable,
    }
}
