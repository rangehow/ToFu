//! Private, atomically published loopback attachment for an independent SQL authority.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use serde_json::json;
use tofu_sql_authority::platform;
use tofu_sql_authority::server::PROTOCOL_VERSION;

pub(super) struct ConnectionHandoff {
    path: PathBuf,
    _lock: File,
    token: String,
    owner_id: u64,
    published_identity: Option<(u64, u64)>,
}

impl ConnectionHandoff {
    pub(super) fn acquire(path: &Path, owner_id: u64) -> io::Result<Self> {
        let name = path.file_name().filter(|_| path.is_absolute()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "TOFU_STORAGE_CONNECTION_FILE must be an absolute file path")
        })?;
        let parent = path
            .parent()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "TOFU_STORAGE_CONNECTION_FILE must have a parent directory")
            })?
            .canonicalize()?;
        let mut lock_name = name.to_os_string();
        lock_name.push(".lock");
        let lock_path = parent.join(lock_name);
        if fs::symlink_metadata(&lock_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(io::Error::other("Storage connection handoff lock must be a regular file"));
        }
        let mut lock_options = OpenOptions::new();
        lock_options.write(true).create(true);
        platform::set_open_mode(&mut lock_options, 0o600);
        platform::set_open_nofollow(&mut lock_options, true);
        let lock = lock_options.open(&lock_path)?;
        if !lock.metadata()?.is_file() {
            return Err(io::Error::other("Storage connection handoff lock must be a regular file"));
        }
        if platform::try_lock_exclusive(&lock).is_err() {
            return Err(io::Error::other("Storage connection file is already owned or cannot be locked"));
        }
        let mut secret = [0_u8; 32];
        platform::fill_os_random(&mut secret)?;
        Ok(Self {
            path: parent.join(name),
            _lock: lock,
            token: hex::encode(secret),
            owner_id,
            published_identity: None,
        })
    }

    pub(super) fn token(&self) -> &str {
        &self.token
    }

    pub(super) fn publish(&mut self, port: u16, backend: &str) -> io::Result<()> {
        let parent = self.path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "storage connection handoff path has no parent directory")
        })?;
        let temporary = parent.join(format!(".storage-connection-{}.tmp", uuid::Uuid::new_v4()));
        let mut temp_options = OpenOptions::new();
        temp_options.write(true).create_new(true);
        platform::set_open_mode(&mut temp_options, 0o600);
        let file = temp_options.open(&temporary)?;
        let result = (|| {
            platform::set_file_mode(&file, 0o600)?;
            serde_json::to_writer(
                &file,
                &json!({
                    "format": "tofu.storage-connection/v1",
                    "protocol": PROTOCOL_VERSION,
                    "backend": backend,
                    "host": "127.0.0.1",
                    "port": port,
                    "token": self.token,
                    "ownerId": self.owner_id,
                }),
            )?;
            file.sync_all()?;
            let identity = platform::file_identity_from_file(&file)?;
            drop(file);
            fs::rename(&temporary, &self.path)?;
            self.published_identity = Some(identity);
            platform::sync_directory(parent)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }
}

impl Drop for ConnectionHandoff {
    fn drop(&mut self) {
        let Some(published) = self.published_identity else { return };
        if platform::symlink_file_identity(&self.path).is_ok_and(|current| current == published) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_handoff_serializes_publishers_without_withdrawing_a_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("connection.json");
        let mut handoff = ConnectionHandoff::acquire(&path, 1).unwrap();
        assert!(ConnectionHandoff::acquire(&path, 1).is_err());
        handoff.publish(10000, "postgres").unwrap();
        let replacement = directory.path().join("replacement");
        fs::write(&replacement, "new owner").unwrap();
        fs::rename(&replacement, &path).unwrap();
        drop(handoff);
        assert_eq!(fs::read_to_string(&path).unwrap(), "new owner");
        assert!(ConnectionHandoff::acquire(&path, 1).is_ok());
    }
}
