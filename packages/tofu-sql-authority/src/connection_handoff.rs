//! Private, atomically published loopback attachment for an independent SQL authority.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::json;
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
        let parent = path.parent().expect("absolute file path").canonicalize()?;
        let mut lock_name = name.to_os_string();
        lock_name.push(".lock");
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(parent.join(lock_name))?;
        if !lock.metadata()?.is_file() {
            return Err(io::Error::other("Storage connection handoff lock must be a regular file"));
        }
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::other("Storage connection file is already owned or cannot be locked"));
        }
        let mut secret = [0_u8; 32];
        File::open("/dev/urandom")?.read_exact(&mut secret)?;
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
        let parent = self.path.parent().expect("validated handoff path");
        let temporary = parent.join(format!(".storage-connection-{}.tmp", uuid::Uuid::new_v4()));
        let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?;
        let result = (|| {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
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
            let metadata = file.metadata()?;
            fs::rename(&temporary, &self.path)?;
            self.published_identity = Some((metadata.dev(), metadata.ino()));
            File::open(parent)?.sync_all()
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
        if fs::symlink_metadata(&self.path).is_ok_and(|current| (current.dev(), current.ino()) == published) {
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
