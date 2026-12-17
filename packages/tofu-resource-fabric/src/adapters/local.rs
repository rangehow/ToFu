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
use std::ffi::{OsStr, OsString};
use std::fs::File;
#[cfg(not(unix))]
use std::fs::OpenOptions;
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

enum ResolvedTarget {
    Existing {
        normalized: PathBuf,
        canonical: PathBuf,
    },
    Absent {
        canonical_parent: PathBuf,
        file_name: OsString,
    },
    MissingParent {
        parent: PathBuf,
    },
}

enum OpenRegularError {
    NotFound,
    Refused(String),
    Io(std::io::Error),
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

    /// Inspect the target using `symlink_metadata` (never `.exists()`) and
    /// canonicalize it (or its existing ancestor for absent targets) so no
    /// symlink — including a dangling symlink — can escape `self.root`.
    fn resolve_target(
        &self,
        absolute_path: &str,
    ) -> std::result::Result<ResolvedTarget, TransportError> {
        let normalized = self.checked(absolute_path)?;
        match std::fs::symlink_metadata(&normalized) {
            Ok(metadata) => {
                let canonical = std::fs::canonicalize(&normalized).map_err(|error| {
                    TransportError::Refused {
                        detail: if metadata.file_type().is_symlink() {
                            format!("cannot resolve symlink {}: {error}", normalized.display())
                        } else {
                            format!("cannot resolve {}: {error}", normalized.display())
                        },
                    }
                })?;
                if !canonical.starts_with(&self.root) {
                    return Err(TransportError::Refused {
                        detail: format!(
                            "{} resolves outside the workspace root",
                            normalized.display()
                        ),
                    });
                }
                Ok(ResolvedTarget::Existing {
                    normalized,
                    canonical,
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let parent = normalized.parent().ok_or_else(|| TransportError::Refused {
                    detail: "path has no parent directory".into(),
                })?;
                let file_name = normalized
                    .file_name()
                    .ok_or_else(|| TransportError::Refused {
                        detail: "path has no file name".into(),
                    })?;
                match std::fs::canonicalize(parent) {
                    Ok(canonical_parent) => {
                        if !canonical_parent.starts_with(&self.root) {
                            return Err(TransportError::Refused {
                                detail: format!(
                                    "parent {} resolves outside the workspace",
                                    parent.display()
                                ),
                            });
                        }
                        Ok(ResolvedTarget::Absent {
                            canonical_parent,
                            file_name: file_name.to_os_string(),
                        })
                    }
                    Err(parent_err) if parent_err.kind() == std::io::ErrorKind::NotFound => {
                        // Ensure no existing ancestor under `self.root` is an
                        // escaping or dangling symlink before reporting absent.
                        let mut ancestor = parent;
                        while ancestor != self.root && ancestor.starts_with(&self.root) {
                            match std::fs::symlink_metadata(ancestor) {
                                Ok(_) => {
                                    let canonical_ancestor = std::fs::canonicalize(ancestor)
                                        .map_err(|err| TransportError::Refused {
                                            detail: format!(
                                                "cannot resolve ancestor {}: {err}",
                                                ancestor.display()
                                            ),
                                        })?;
                                    if !canonical_ancestor.starts_with(&self.root) {
                                        return Err(TransportError::Refused {
                                            detail: format!(
                                                "parent {} resolves outside the workspace",
                                                parent.display()
                                            ),
                                        });
                                    }
                                    break;
                                }
                                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                                    let Some(next) = ancestor.parent() else {
                                        break;
                                    };
                                    ancestor = next;
                                }
                                Err(err) => {
                                    return Err(TransportError::Refused {
                                        detail: format!(
                                            "parent {} is not accessible: {err}",
                                            parent.display()
                                        ),
                                    });
                                }
                            }
                        }
                        Ok(ResolvedTarget::MissingParent {
                            parent: parent.to_path_buf(),
                        })
                    }
                    Err(parent_err) => Err(TransportError::Refused {
                        detail: format!(
                            "parent {} is not accessible: {parent_err}",
                            parent.display()
                        ),
                    }),
                }
            }
            Err(error) => Err(TransportError::Refused {
                detail: format!("cannot inspect {}: {error}", normalized.display()),
            }),
        }
    }

    #[cfg(unix)]
    fn open_confined_dir(
        &self,
        canonical_dir: &Path,
    ) -> std::result::Result<std::os::fd::OwnedFd, OpenRegularError> {
        use rustix::fs::{open, openat, Mode, OFlags};
        use rustix::io::Errno;

        let relative = canonical_dir.strip_prefix(&self.root).map_err(|_| {
            OpenRegularError::Refused(format!(
                "{} is outside the workspace root",
                canonical_dir.display()
            ))
        })?;
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let map_errno = |path: &Path, err: Errno| match err {
            Errno::NOENT => OpenRegularError::NotFound,
            Errno::LOOP | Errno::NOTDIR | Errno::ACCESS | Errno::PERM => OpenRegularError::Refused(
                format!("cannot open directory {}: {}", path.display(), err),
            ),
            other => OpenRegularError::Io(other.into()),
        };
        let mut dir =
            open(&self.root, flags, Mode::empty()).map_err(|err| map_errno(&self.root, err))?;
        let mut current = self.root.clone();
        for component in relative.components() {
            let Component::Normal(name) = component else {
                return Err(OpenRegularError::Refused(format!(
                    "{} contains an invalid path component",
                    canonical_dir.display()
                )));
            };
            current.push(name);
            dir =
                openat(&dir, name, flags, Mode::empty()).map_err(|err| map_errno(&current, err))?;
        }
        Ok(dir)
    }

    #[cfg(unix)]
    fn open_confined_regular_file(
        &self,
        canonical_file: &Path,
    ) -> std::result::Result<(File, std::fs::Metadata), OpenRegularError> {
        use rustix::fs::{openat, Mode, OFlags};
        use rustix::io::Errno;

        let (Some(parent), Some(file_name)) = (canonical_file.parent(), canonical_file.file_name())
        else {
            return Err(OpenRegularError::Refused(format!(
                "{} is not a regular file",
                canonical_file.display()
            )));
        };
        if canonical_file == self.root {
            return Err(OpenRegularError::Refused(format!(
                "{} is not a regular file",
                canonical_file.display()
            )));
        }
        let dir = self.open_confined_dir(parent)?;
        let fd = openat(
            &dir,
            file_name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|err| match err {
            Errno::NOENT => OpenRegularError::NotFound,
            Errno::LOOP | Errno::NOTDIR | Errno::ISDIR | Errno::ACCESS | Errno::PERM => {
                OpenRegularError::Refused(format!(
                    "cannot open {}: {}",
                    canonical_file.display(),
                    err
                ))
            }
            other => OpenRegularError::Io(other.into()),
        })?;
        let file = File::from(fd);
        let metadata = file.metadata().map_err(OpenRegularError::Io)?;
        if !metadata.is_file() {
            return Err(OpenRegularError::Refused(format!(
                "{} is not a regular file",
                canonical_file.display()
            )));
        }
        Ok((file, metadata))
    }

    #[cfg(not(unix))]
    fn open_confined_regular_file(
        &self,
        canonical_file: &Path,
    ) -> std::result::Result<(File, std::fs::Metadata), OpenRegularError> {
        if !canonical_file.starts_with(&self.root) || canonical_file == self.root {
            return Err(OpenRegularError::Refused(format!(
                "{} is outside the workspace root",
                canonical_file.display()
            )));
        }
        let file = File::open(canonical_file).map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => OpenRegularError::NotFound,
            std::io::ErrorKind::PermissionDenied => OpenRegularError::Refused(format!(
                "permission denied reading {}",
                canonical_file.display()
            )),
            _ => OpenRegularError::Io(err),
        })?;
        let metadata = file.metadata().map_err(OpenRegularError::Io)?;
        if !metadata.is_file() {
            return Err(OpenRegularError::Refused(format!(
                "{} is not a regular file",
                canonical_file.display()
            )));
        }
        Ok((file, metadata))
    }

    #[cfg(unix)]
    fn commit_atomic_write(
        &self,
        canonical_parent: &Path,
        file_name: &OsStr,
        temp_name: &str,
        bytes: &[u8],
    ) -> std::result::Result<(), TransportError> {
        use rustix::fs::{openat, renameat, statat, unlinkat, AtFlags, FileType, Mode, OFlags};
        use rustix::io::Errno;
        use std::os::unix::fs::PermissionsExt as _;

        let parent_fd = self
            .open_confined_dir(canonical_parent)
            .map_err(|err| match err {
                OpenRegularError::NotFound => TransportError::Refused {
                    detail: format!("parent {} is not accessible", canonical_parent.display()),
                },
                OpenRegularError::Refused(detail) => TransportError::Refused { detail },
                OpenRegularError::Io(error) => TransportError::NotSent {
                    detail: format!("write failed before commit: {error}"),
                    retryable: true,
                },
            })?;
        let mut file = File::from(
            openat(
                &parent_fd,
                temp_name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_bits_truncate(0o666),
            )
            .map_err(|error| TransportError::NotSent {
                detail: format!("write failed before commit: {error}"),
                retryable: true,
            })?,
        );
        let commit = (|| -> std::result::Result<(), TransportError> {
            let io_err = |error: std::io::Error| TransportError::NotSent {
                detail: format!("write failed before commit: {error}"),
                retryable: true,
            };
            file.write_all(bytes).map_err(io_err)?;
            file.sync_all().map_err(io_err)?;
            match statat(&parent_fd, file_name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => {
                    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                        return Err(TransportError::Refused {
                            detail: format!(
                                "{} is not a regular file",
                                canonical_parent.join(file_name).display()
                            ),
                        });
                    }
                    file.set_permissions(std::fs::Permissions::from_mode(stat.st_mode & 0o777))
                        .map_err(io_err)?;
                }
                Err(Errno::NOENT) => {}
                Err(err) => return Err(io_err(err.into())),
            }
            drop(file);
            renameat(&parent_fd, temp_name, &parent_fd, file_name)
                .map_err(|err| io_err(err.into()))?;
            Ok(())
        })();
        if commit.is_err() {
            let _ = unlinkat(&parent_fd, temp_name, AtFlags::empty());
        }
        commit
    }

    #[cfg(not(unix))]
    fn commit_atomic_write(
        &self,
        canonical_parent: &Path,
        file_name: &OsStr,
        temp_name: &str,
        bytes: &[u8],
    ) -> std::result::Result<(), TransportError> {
        let path = canonical_parent.join(file_name);
        let temp = canonical_parent.join(temp_name);
        let commit = (|| -> std::result::Result<(), TransportError> {
            let io_err = |error: std::io::Error| TransportError::NotSent {
                detail: format!("write failed before commit: {error}"),
                retryable: true,
            };
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)
                .map_err(io_err)?;
            file.write_all(bytes).map_err(io_err)?;
            file.sync_all().map_err(io_err)?;
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) => {
                    if !metadata.is_file() {
                        return Err(TransportError::Refused {
                            detail: format!("{} is not a regular file", path.display()),
                        });
                    }
                    file.set_permissions(metadata.permissions())
                        .map_err(io_err)?;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(io_err(err)),
            }
            drop(file);
            std::fs::rename(&temp, &path).map_err(io_err)?;
            Ok(())
        })();
        if commit.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        commit
    }

    fn relative(&self, absolute_path: &str) -> String {
        let path = Path::new(absolute_path);
        path.strip_prefix(&self.root)
            .or_else(|_| path.strip_prefix(&self.declared_root))
            .map(|rest| rest.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| absolute_path.to_string())
    }

    fn version_from_open(
        &self,
        normalized: &Path,
        mut file: File,
        metadata: std::fs::Metadata,
    ) -> std::result::Result<FileVersion, TransportError> {
        let digest = sha256_file(&mut file).map_err(|error| TransportError::Refused {
            detail: format!(
                "cannot read {} for versioning: {error}",
                normalized.display()
            ),
        })?;
        Ok(FileVersion {
            node_id: self.node_id.clone(),
            resource_id: self.resource_id.clone(),
            filesystem_id: self.filesystem_id.clone(),
            relative: self.relative(&normalized.to_string_lossy()),
            size: metadata.len(),
            mtime_ms: mtime_ms(&metadata),
            content_sha256: Some(digest),
            generation: None,
            authority: VersionAuthority::Local,
        })
    }

    fn version_for(
        &self,
        absolute_path: &str,
    ) -> std::result::Result<Option<FileVersion>, TransportError> {
        match self.resolve_target(absolute_path)? {
            ResolvedTarget::Existing {
                normalized,
                canonical,
            } => match self.open_confined_regular_file(&canonical) {
                Ok((file, metadata)) => {
                    Ok(Some(self.version_from_open(&normalized, file, metadata)?))
                }
                Err(OpenRegularError::NotFound) => Ok(None),
                Err(OpenRegularError::Refused(detail)) => Err(TransportError::Refused { detail }),
                Err(OpenRegularError::Io(error)) => Err(TransportError::Refused {
                    detail: format!("cannot stat {}: {error}", normalized.display()),
                }),
            },
            ResolvedTarget::Absent { .. } | ResolvedTarget::MissingParent { .. } => Ok(None),
        }
    }

    /// Run one already-approved shell command inside the root with null stdin
    /// and stdout/stderr concurrently drained and capped at `HARD_READ_MAX_BYTES`.
    /// No wall-clock timeout is enforced because callers provide none and may
    /// run long-lived workspace commands.
    pub fn run_command(&self, command: &str) -> std::result::Result<CommandOutput, TransportError> {
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(command).current_dir(&self.root);
        let cap = super::ssh::StreamCapture::Bounded(crate::workspace_file::HARD_READ_MAX_BYTES);
        let output =
            super::ssh::run_command_bounded(cmd, super::ssh::StdinSource::Null, cap, cap, None)
                .map_err(|error| match error {
                    super::ssh::BoundedRunError::Spawn(err) => TransportError::NotSent {
                        detail: format!("could not start the command: {err}"),
                        retryable: true,
                    },
                    super::ssh::BoundedRunError::Wait(err) => TransportError::Unknown {
                        detail: format!("command execution failed: {err}"),
                    },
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
        let canonical = match self.resolve_target(absolute_path)? {
            ResolvedTarget::Existing { canonical, .. } => canonical,
            ResolvedTarget::Absent {
                canonical_parent,
                file_name,
            } => {
                return Err(TransportError::NotSent {
                    detail: format!(
                        "{} does not exist",
                        canonical_parent.join(file_name).display()
                    ),
                    retryable: false,
                });
            }
            ResolvedTarget::MissingParent { parent } => {
                return Err(TransportError::Refused {
                    detail: format!("parent {} is not accessible", parent.display()),
                });
            }
        };
        let (mut file, _) =
            self.open_confined_regular_file(&canonical)
                .map_err(|error| match error {
                    OpenRegularError::NotFound => TransportError::NotSent {
                        detail: format!("{} does not exist", canonical.display()),
                        retryable: false,
                    },
                    OpenRegularError::Refused(detail) => TransportError::Refused { detail },
                    OpenRegularError::Io(err) => TransportError::NotSent {
                        detail: format!("cannot read {}: {err}", canonical.display()),
                        retryable: false,
                    },
                })?;
        // `WorkspaceTransport::read` has no caller-supplied byte limit (unlike
        // `workspace_file::FileRead`); keep regular-file reads unbounded while
        // enforcing root confinement, `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, and
        // `fstat` `is_file()`.
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::PermissionDenied => TransportError::Refused {
                    detail: format!("permission denied reading {}", canonical.display()),
                },
                _ => TransportError::NotSent {
                    detail: format!("cannot read {}: {error}", canonical.display()),
                    retryable: false,
                },
            })?;
        Ok(bytes)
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
        let (exists, canonical_parent, file_name, current) = match self
            .resolve_target(absolute_path)?
        {
            ResolvedTarget::Existing {
                normalized,
                canonical,
            } => {
                let (Some(parent), Some(name)) = (canonical.parent(), canonical.file_name()) else {
                    return Err(TransportError::Refused {
                        detail: "write target has no parent directory".into(),
                    });
                };
                if canonical == self.root {
                    return Err(TransportError::Refused {
                        detail: format!("{} is not a regular file", canonical.display()),
                    });
                }
                let version = match self.open_confined_regular_file(&canonical) {
                    Ok((file, metadata)) => self.version_from_open(&normalized, file, metadata)?,
                    Err(OpenRegularError::NotFound) => {
                        return Err(TransportError::VersionConflict {
                            current_digest: None,
                        });
                    }
                    Err(OpenRegularError::Refused(detail)) => {
                        return Err(TransportError::Refused { detail });
                    }
                    Err(OpenRegularError::Io(error)) => {
                        return Err(TransportError::Refused {
                            detail: format!("cannot stat {}: {error}", normalized.display()),
                        });
                    }
                };
                (
                    true,
                    parent.to_path_buf(),
                    name.to_os_string(),
                    Some(version),
                )
            }
            ResolvedTarget::Absent {
                canonical_parent,
                file_name,
            } => (false, canonical_parent, file_name, None),
            ResolvedTarget::MissingParent { parent } => {
                return Err(TransportError::Refused {
                    detail: format!("parent {} is not accessible", parent.display()),
                });
            }
        };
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

        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_name = format!(".tofu-write.{}.{counter}", std::process::id());
        self.commit_atomic_write(&canonical_parent, &file_name, &temp_name, bytes)?;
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

fn sha256_file(file: &mut File) -> std::io::Result<String> {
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

    #[cfg(unix)]
    #[test]
    fn symlink_pointing_outside_root_is_refused_by_stat_read_and_write() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, b"top-secret").unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o640)).unwrap();

        let link = root.path().join("leak.txt");
        symlink(&secret, &link).unwrap();
        let link_str = link.to_string_lossy().into_owned();
        let transport = transport(root.path());

        let stat_err = transport.stat(&link_str).unwrap_err();
        assert!(
            matches!(stat_err, TransportError::Refused { .. }),
            "stat must refuse symlink escaping root, got {stat_err:?}"
        );
        let read_err = transport.read(&link_str).unwrap_err();
        assert!(
            matches!(read_err, TransportError::Refused { .. }),
            "read must refuse symlink escaping root, got {read_err:?}"
        );
        let write_err = transport.write(&link_str, None, b"overwrite").unwrap_err();
        assert!(
            matches!(write_err, TransportError::Refused { .. }),
            "write must refuse symlink escaping root, got {write_err:?}"
        );
        assert_eq!(std::fs::read(&secret).unwrap(), b"top-secret");
        assert_eq!(
            std::fs::symlink_metadata(&secret)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_escaping_root_is_refused() {
        use std::os::unix::fs::symlink;

        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let target = outside.path().join("does-not-exist.txt");
        let link = root.path().join("dangling.txt");
        symlink(&target, &link).unwrap();
        let link_str = link.to_string_lossy().into_owned();
        let transport = transport(root.path());

        assert!(
            matches!(
                transport.stat(&link_str),
                Err(TransportError::Refused { .. })
            ),
            "stat must refuse dangling symlink escaping root"
        );
        assert!(
            matches!(
                transport.read(&link_str),
                Err(TransportError::Refused { .. })
            ),
            "read must refuse dangling symlink escaping root"
        );
        assert!(
            matches!(
                transport.write(&link_str, None, b"boom"),
                Err(TransportError::Refused { .. })
            ),
            "write must refuse dangling symlink escaping root"
        );
        assert!(!target.exists());
    }

    #[cfg(unix)]
    #[test]
    fn missing_file_under_escaping_dir_symlink_is_refused_while_plain_missing_dir_stats_none() {
        use std::os::unix::fs::symlink;

        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let dir_link = root.path().join("out");
        symlink(outside.path(), &dir_link).unwrap();
        let transport = transport(root.path());

        let escaped = dir_link.join("nested").join("nope.txt");
        assert!(matches!(
            transport.stat(escaped.to_string_lossy().as_ref()),
            Err(TransportError::Refused { .. })
        ));

        let dangling_dir = root.path().join("dangling-dir");
        symlink(outside.path().join("missing"), &dangling_dir).unwrap();
        assert!(matches!(
            transport.stat(dangling_dir.join("file.txt").to_string_lossy().as_ref()),
            Err(TransportError::Refused { .. })
        ));

        let plain_missing = root.path().join("no-such-dir").join("file.txt");
        assert_eq!(
            transport
                .stat(plain_missing.to_string_lossy().as_ref())
                .unwrap(),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn fifo_inside_root_is_refused_without_blocking() {
        use std::time::Duration;

        let root = tempdir().unwrap();
        let fifo = root.path().join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo should execute");
        assert!(status.success());

        let root_path = root.path().to_path_buf();
        let fifo_str = fifo.to_string_lossy().into_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let t = transport(&root_path);
            let _ = tx.send((t.read(&fifo_str), t.stat(&fifo_str)));
        });
        let (read_res, stat_res) = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(pair) => pair,
            Err(_) => {
                // Unblock the writerless FIFO open before failing the test.
                let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                panic!("LocalTransport::read/stat blocked on a FIFO");
            }
        };
        let _ = handle.join();
        assert!(matches!(read_res, Err(TransportError::Refused { .. })));
        assert!(matches!(stat_res, Err(TransportError::Refused { .. })));
    }

    #[cfg(unix)]
    #[test]
    fn run_command_uses_null_stdin_and_caps_runaway_output() {
        let dir = tempdir().unwrap();
        let transport = transport(dir.path());
        let cat = transport.run_command("cat").unwrap();
        assert_eq!(cat.status, 0);
        assert!(cat.stdout.is_empty());

        let kib = (crate::workspace_file::HARD_READ_MAX_BYTES / 1024) + 16;
        let cmd = format!(
            "dd if=/dev/zero bs=1024 count={kib} 2>/dev/null; dd if=/dev/zero bs=1024 count={kib} >&2 2>/dev/null"
        );
        let out = transport.run_command(&cmd).unwrap();
        assert_eq!(out.status, 0);
        assert_eq!(out.stdout.len(), crate::workspace_file::HARD_READ_MAX_BYTES);
        assert_eq!(out.stderr.len(), crate::workspace_file::HARD_READ_MAX_BYTES);
    }

    #[cfg(unix)]
    #[test]
    fn write_preserves_existing_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let transport = transport(dir.path());
        let target = dir.path().join("script.sh");
        let target_str = target.to_string_lossy().into_owned();
        let first = transport.write(&target_str, None, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o750)).unwrap();
        let current = transport.stat(&target_str).unwrap().unwrap();
        assert_eq!(current.content_sha256, first.version.content_sha256);
        transport
            .write(&target_str, Some(&current), b"#!/bin/sh\necho ok\n")
            .unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&target)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o750
        );
    }

    #[test]
    fn read_and_write_round_trip_regular_file_larger_than_hard_read_max_bytes() {
        let dir = tempdir().unwrap();
        let transport = transport(dir.path());
        let target = dir.path().join("blob.bin");
        let target_str = target.to_string_lossy().into_owned();
        let payload = vec![0x5a_u8; crate::workspace_file::HARD_READ_MAX_BYTES + 128];
        let written = transport.write(&target_str, None, &payload).unwrap();
        assert_eq!(written.version.size, payload.len() as u64);
        assert_eq!(transport.read(&target_str).unwrap(), payload);
    }
}
