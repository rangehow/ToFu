//! Local filesystem transport.
//!
//! The Home's own projects go through this adapter when a workspace is bound
//! to the Home node. It performs real atomic writes with a version check and
//! refuses any path outside the declared root, including through symlinks.

use super::{TransportError, WorkspaceTransport, WriteResult};
use crate::access::AccessKind;
use crate::error::{codes, FabricError, Result};
use crate::ids::{NodeId, ResourceId};
use crate::path::RootPath;
use crate::versioning::{FileVersion, VersionAuthority, VersionState};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub struct LocalTransport {
    node_id: NodeId,
    resource_id: ResourceId,
    filesystem_id: String,
    /// Canonical root used for containment checks.
    root: PathBuf,
    /// Root as the owner configured it; it may be a symlink to `root`.
    declared_root: PathBuf,
}

impl LocalTransport {
    pub fn new(
        root: &RootPath,
        node_id: NodeId,
        resource_id: ResourceId,
        filesystem_id: impl Into<String>,
    ) -> Result<Self> {
        let path = PathBuf::from(&root.path);
        let canonical = std::fs::canonicalize(&path).map_err(|error| {
            FabricError::new(
                codes::INVALID,
                format!("local root {} is not accessible: {error}", root.path),
            )
        })?;
        if !canonical.is_dir() {
            return Err(FabricError::new(
                codes::INVALID,
                format!("local root {} is not a directory", root.path),
            ));
        }
        Ok(Self {
            node_id,
            resource_id,
            filesystem_id: filesystem_id.into(),
            root: canonical,
            declared_root: path,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Lexically normalize and prove containment before touching the disk.
    fn checked(&self, absolute_path: &str) -> std::result::Result<PathBuf, TransportError> {
        let raw = Path::new(absolute_path);
        if !raw.is_absolute() {
            return Err(TransportError::Refused {
                detail: format!("path {absolute_path:?} is not absolute"),
            });
        }
        let mut normalized = PathBuf::new();
        for component in raw.components() {
            match component {
                Component::Prefix(_) | Component::RootDir => normalized.push(component.as_os_str()),
                Component::CurDir => {}
                Component::ParentDir => {
                    return Err(TransportError::Refused {
                        detail: format!("path {absolute_path:?} contains '..'"),
                    })
                }
                Component::Normal(part) => normalized.push(part),
            }
        }
        let relative = normalized
            .strip_prefix(&self.root)
            .or_else(|_| normalized.strip_prefix(&self.declared_root));
        let Ok(relative) = relative else {
            return Err(TransportError::Refused {
                detail: format!(
                    "path {absolute_path:?} is outside {} (or {})",
                    self.root.display(),
                    self.declared_root.display()
                ),
            });
        };
        Ok(self.root.join(relative))
    }

    /// Canonicalize the target (or its parent for a new file) and re-check
    /// containment, so a symlink cannot escape the declared root.
    fn checked_existing_or_parent(
        &self,
        absolute_path: &str,
    ) -> std::result::Result<(PathBuf, bool), TransportError> {
        let normalized = self.checked(absolute_path)?;
        if normalized.exists() {
            let canonical =
                std::fs::canonicalize(&normalized).map_err(|error| TransportError::Refused {
                    detail: format!("cannot resolve {}: {error}", normalized.display()),
                })?;
            if !canonical.starts_with(&self.root) {
                return Err(TransportError::Refused {
                    detail: format!(
                        "{} resolves outside the workspace root",
                        normalized.display()
                    ),
                });
            }
            return Ok((canonical, true));
        }
        let parent = normalized.parent().ok_or_else(|| TransportError::Refused {
            detail: "path has no parent directory".into(),
        })?;
        let canonical_parent =
            std::fs::canonicalize(parent).map_err(|error| TransportError::Refused {
                detail: format!("parent {} is not accessible: {error}", parent.display()),
            })?;
        if !canonical_parent.starts_with(&self.root) {
            return Err(TransportError::Refused {
                detail: format!("parent {} resolves outside the workspace", parent.display()),
            });
        }
        Ok((normalized, false))
    }

    fn relative(&self, absolute_path: &str) -> String {
        let path = Path::new(absolute_path);
        path.strip_prefix(&self.root)
            .or_else(|_| path.strip_prefix(&self.declared_root))
            .map(|rest| rest.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| absolute_path.to_string())
    }

    fn version_for(
        &self,
        absolute_path: &str,
    ) -> std::result::Result<Option<FileVersion>, TransportError> {
        let normalized = self.checked(absolute_path)?;
        let metadata = match std::fs::metadata(&normalized) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(TransportError::Refused {
                    detail: format!("cannot stat {}: {error}", normalized.display()),
                })
            }
        };
        if !metadata.is_file() {
            return Err(TransportError::Refused {
                detail: format!("{} is not a regular file", normalized.display()),
            });
        }
        let digest = sha256_file(&normalized).map_err(|error| TransportError::Refused {
            detail: format!(
                "cannot read {} for versioning: {error}",
                normalized.display()
            ),
        })?;
        Ok(Some(FileVersion {
            node_id: self.node_id.clone(),
            resource_id: self.resource_id.clone(),
            filesystem_id: self.filesystem_id.clone(),
            relative: self.relative(&normalized.to_string_lossy()),
            size: metadata.len(),
            mtime_ms: mtime_ms(&metadata),
            content_sha256: Some(digest),
            generation: None,
            authority: VersionAuthority::Local,
        }))
    }

    /// Run one already-approved shell command inside the root.
    pub fn run_command(&self, command: &str) -> std::result::Result<CommandOutput, TransportError> {
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(&self.root)
            .output()
            .map_err(|error| TransportError::NotSent {
                detail: format!("could not start the command: {error}"),
                retryable: true,
            })?;
        Ok(CommandOutput {
            status: output.status.code().unwrap_or(-1),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }
}

impl WorkspaceTransport for LocalTransport {
    fn access_kind(&self) -> AccessKind {
        AccessKind::Local
    }

    fn read(&self, absolute_path: &str) -> std::result::Result<Vec<u8>, TransportError> {
        let (path, exists) = self.checked_existing_or_parent(absolute_path)?;
        if !exists {
            return Err(TransportError::NotSent {
                detail: format!("{} does not exist", path.display()),
                retryable: false,
            });
        }
        std::fs::read(&path).map_err(|error| match error.kind() {
            std::io::ErrorKind::PermissionDenied => TransportError::Refused {
                detail: format!("permission denied reading {}", path.display()),
            },
            _ => TransportError::NotSent {
                detail: format!("cannot read {}: {error}", path.display()),
                retryable: false,
            },
        })
    }

    fn stat(
        &self,
        absolute_path: &str,
    ) -> std::result::Result<Option<FileVersion>, TransportError> {
        self.version_for(absolute_path)
    }

    fn write(
        &self,
        absolute_path: &str,
        expected: Option<&FileVersion>,
        bytes: &[u8],
    ) -> std::result::Result<WriteResult, TransportError> {
        let (path, exists) = self.checked_existing_or_parent(absolute_path)?;
        let current = self.version_for(absolute_path)?;
        let state =
            crate::versioning::check_write(expected, current.as_ref()).map_err(|error| {
                TransportError::Refused {
                    detail: error.message,
                }
            })?;
        if !matches!(state, VersionState::Fresh { .. }) {
            return Err(TransportError::VersionConflict {
                current_digest: current.and_then(|version| version.content_sha256),
            });
        }
        if !exists && expected.is_some() {
            return Err(TransportError::VersionConflict {
                current_digest: current.and_then(|version| version.content_sha256),
            });
        }
        if exists && expected.is_none() {
            return Err(TransportError::VersionConflict {
                current_digest: current.and_then(|version| version.content_sha256),
            });
        }

        let parent = path.parent().ok_or_else(|| TransportError::Refused {
            detail: "write target has no parent directory".into(),
        })?;
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(".tofu-write.{}.{counter}", std::process::id()));
        let result = (|| -> std::io::Result<()> {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            let mut file: File = options.open(&temp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            if let Ok(metadata) = std::fs::metadata(&path) {
                std::fs::set_permissions(&temp, metadata.permissions())?;
            }
            std::fs::rename(&temp, &path)?;
            Ok(())
        })();
        if let Err(error) = result {
            let _ = std::fs::remove_file(&temp);
            return Err(TransportError::NotSent {
                detail: format!("write failed before commit: {error}"),
                retryable: true,
            });
        }
        let version = match self.version_for(absolute_path)? {
            Some(version) => version,
            None => {
                return Err(TransportError::Unknown {
                    detail: "write committed but the new version could not be observed".into(),
                })
            }
        };
        Ok(WriteResult {
            version,
            created: !exists,
        })
    }
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn mtime_ms(metadata: &std::fs::Metadata) -> i64 {
    match metadata.modified() {
        Ok(time) => match time.duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_millis() as i64,
            Err(error) => -(error.duration().as_millis() as i64),
        },
        Err(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn transport(root: &Path) -> LocalTransport {
        LocalTransport::new(
            &RootPath::parse(root.to_string_lossy().to_string()).unwrap(),
            NodeId::parse("home").unwrap(),
            ResourceId::parse("docs").unwrap(),
            "fs-home",
        )
        .unwrap()
    }

    #[test]
    fn write_and_read_round_trip_with_versioning() {
        let dir = tempdir().unwrap();
        let transport = transport(dir.path());
        let target = dir.path().join("a.txt");
        let written = transport
            .write(target.to_string_lossy().as_ref(), None, b"one")
            .unwrap();
        assert!(written.created);
        assert_eq!(
            transport.read(target.to_string_lossy().as_ref()).unwrap(),
            b"one"
        );

        let updated = transport
            .write(
                target.to_string_lossy().as_ref(),
                Some(&written.version),
                b"two",
            )
            .unwrap();
        assert!(!updated.created);
        assert_eq!(
            transport.read(target.to_string_lossy().as_ref()).unwrap(),
            b"two"
        );
    }

    #[test]
    fn a_stale_version_is_a_conflict_and_does_not_change_the_file() {
        let dir = tempdir().unwrap();
        let transport = transport(dir.path());
        let target = dir.path().join("a.txt");
        let first = transport
            .write(target.to_string_lossy().as_ref(), None, b"one")
            .unwrap();
        transport
            .write(
                target.to_string_lossy().as_ref(),
                Some(&first.version),
                b"two",
            )
            .unwrap();
        let error = transport
            .write(
                target.to_string_lossy().as_ref(),
                Some(&first.version),
                b"three",
            )
            .unwrap_err();
        assert!(matches!(error, TransportError::VersionConflict { .. }));
        assert_eq!(
            transport.read(target.to_string_lossy().as_ref()).unwrap(),
            b"two"
        );
    }

    #[test]
    fn creating_an_existing_file_conflicts() {
        let dir = tempdir().unwrap();
        let transport = transport(dir.path());
        let target = dir.path().join("a.txt");
        transport
            .write(target.to_string_lossy().as_ref(), None, b"one")
            .unwrap();
        let error = transport
            .write(target.to_string_lossy().as_ref(), None, b"two")
            .unwrap_err();
        assert!(matches!(error, TransportError::VersionConflict { .. }));
    }

    #[test]
    fn traversal_is_refused() {
        let dir = tempdir().unwrap();
        let transport = transport(dir.path());
        let outside = dir.path().join("../outside.txt");
        let error = transport
            .write(outside.to_string_lossy().as_ref(), None, b"x")
            .unwrap_err();
        assert!(matches!(error, TransportError::Refused { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_root_itself_is_supported() {
        use std::os::unix::fs::symlink;
        let real = tempdir().unwrap();
        let parent = tempdir().unwrap();
        let link = parent.path().join("project");
        symlink(real.path(), &link).unwrap();
        let transport = transport(&link);
        let target = link.join("a.txt");
        transport
            .write(target.to_string_lossy().as_ref(), None, b"one")
            .unwrap();
        assert_eq!(
            transport.read(target.to_string_lossy().as_ref()).unwrap(),
            b"one"
        );
        assert!(real.path().join("a.txt").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_inside_the_root_cannot_escape_it() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let link = dir.path().join("link");
        symlink(outside.path(), &link).unwrap();
        let transport = transport(dir.path());
        let target = link.join("escape.txt");
        let error = transport
            .write(target.to_string_lossy().as_ref(), None, b"x")
            .unwrap_err();
        assert!(matches!(error, TransportError::Refused { .. }));
        assert!(!outside.path().join("escape.txt").exists());
    }

    #[test]
    fn a_command_runs_in_the_workspace_root() {
        let dir = tempdir().unwrap();
        let transport = transport(dir.path());
        let output = transport.run_command("printf '%s' \"$(pwd)\"").unwrap();
        assert_eq!(output.status, 0);
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap().to_string_lossy()
        );
    }
}
