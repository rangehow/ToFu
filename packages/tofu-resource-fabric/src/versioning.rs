//! File version semantics for remote reads and writes.
//!
//! A version token names the authority that produced it (node, resource,
//! filesystem, relative path) plus the observed size/mtime and, when the
//! adapter can provide it, a content hash. A write carries the token it read;
//! a mismatch means re-read and merge, never overwrite.
//!
//! Weaker adapters are explicit: with no hash, equal size and mtime is still
//! `unknown`, not `fresh`, because an in-place edit within the timestamp
//! resolution would otherwise be invisible.

use crate::access::AccessKind;
use crate::domain::MAX_FILESYSTEM_ID_BYTES;
use crate::error::{codes, FabricError, Result};
use crate::ids::{NodeId, ResourceId};
use crate::path::normalize_relative;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionAuthority {
    Local,
    Native,
    Ssh,
}

impl VersionAuthority {
    pub fn access_kind(self) -> AccessKind {
        match self {
            Self::Local => AccessKind::Local,
            Self::Native => AccessKind::Native,
            Self::Ssh => AccessKind::Ssh,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileVersion {
    pub node_id: NodeId,
    pub resource_id: ResourceId,
    pub filesystem_id: String,
    pub relative: String,
    pub size: u64,
    /// Milliseconds since the Unix epoch as the owning filesystem reports it.
    pub mtime_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_sha256: Option<String>,
    /// Optional monotonic backend revision (native node / versioned storage).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    pub authority: VersionAuthority,
}

impl FileVersion {
    pub fn validate(&self) -> Result<()> {
        normalize_relative(&self.relative)?;
        if self.filesystem_id.is_empty() || self.filesystem_id.len() > MAX_FILESYSTEM_ID_BYTES {
            return Err(FabricError::new(
                codes::INVALID,
                "filesystem_id must be 1..=128 bytes",
            ));
        }
        if let Some(hash) = &self.content_sha256 {
            if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(FabricError::new(
                    codes::INVALID,
                    "content_sha256 must be 64 hexadecimal characters",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum VersionState {
    /// The write may proceed. `strong` is true when a digest (or absence on
    /// both sides) proved equality.
    Fresh {
        strong: bool,
    },
    Conflict {
        current: Option<FileVersion>,
    },
    Unknown {
        reason: String,
    },
}

impl VersionState {
    pub fn is_fresh(&self) -> bool {
        matches!(self, Self::Fresh { .. })
    }
}

/// Compare the version a caller read with the version observed now.
pub fn check_write(
    expected: Option<&FileVersion>,
    current: Option<&FileVersion>,
) -> Result<VersionState> {
    if let Some(version) = expected {
        version.validate()?;
    }
    if let Some(version) = current {
        version.validate()?;
    }
    match (expected, current) {
        (None, None) => Ok(VersionState::Fresh { strong: true }),
        (None, Some(current)) => Ok(VersionState::Conflict {
            current: Some(current.clone()),
        }),
        (Some(expected), None) => {
            if expected.generation == Some(0) {
                // A backend that represents absence with generation zero is
                // explicit; otherwise the file disappeared.
                Ok(VersionState::Fresh { strong: true })
            } else {
                Ok(VersionState::Conflict { current: None })
            }
        }
        (Some(expected), Some(current)) => {
            if !same_file(expected, current) {
                return Ok(VersionState::Unknown {
                    reason: format!(
                        "expected {}:{} but observed {}:{}",
                        expected.node_id, expected.relative, current.node_id, current.relative
                    ),
                });
            }
            if let (Some(left), Some(right)) = (expected.generation, current.generation) {
                if left != right {
                    return Ok(VersionState::Conflict {
                        current: Some(current.clone()),
                    });
                }
            }
            match (&expected.content_sha256, &current.content_sha256) {
                (Some(left), Some(right)) if left == right => {
                    Ok(VersionState::Fresh { strong: true })
                }
                (Some(_), Some(_)) => Ok(VersionState::Conflict {
                    current: Some(current.clone()),
                }),
                _ => {
                    if expected.size != current.size {
                        return Ok(VersionState::Conflict {
                            current: Some(current.clone()),
                        });
                    }
                    if expected.mtime_ms != current.mtime_ms {
                        return Ok(VersionState::Unknown {
                            reason: "no content digest and the modification time changed".into(),
                        });
                    }
                    Ok(VersionState::Unknown {
                        reason: "no content digest; re-read before overwriting".into(),
                    })
                }
            }
        }
    }
}

/// Two tokens name the same file when they share storage identity and path.
/// A shared DolphinFS/NFS mount is one authority even from two nodes; two
/// unrelated nodes with the same absolute path are not.
fn same_file(left: &FileVersion, right: &FileVersion) -> bool {
    left.filesystem_id == right.filesystem_id
        && crate::workspace::same_absolute(&left.relative, &right.relative)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::NodeId;

    fn version(hash: Option<&str>, size: u64, mtime: i64) -> FileVersion {
        FileVersion {
            node_id: NodeId::parse("backend-server").unwrap(),
            resource_id: ResourceId::parse("backend").unwrap(),
            filesystem_id: "fs-backend".into(),
            relative: "src/main.py".into(),
            size,
            mtime_ms: mtime,
            content_sha256: hash.map(str::to_string),
            generation: None,
            authority: VersionAuthority::Ssh,
        }
    }

    #[test]
    fn equal_digests_are_a_strong_fresh_result() {
        let state = check_write(
            Some(&version(Some(&"a".repeat(64)), 10, 100)),
            Some(&version(Some(&"a".repeat(64)), 10, 200)),
        )
        .unwrap();
        assert_eq!(state, VersionState::Fresh { strong: true });
    }

    #[test]
    fn a_changed_digest_is_a_conflict() {
        let state = check_write(
            Some(&version(Some(&"a".repeat(64)), 10, 100)),
            Some(&version(Some(&"b".repeat(64)), 10, 100)),
        )
        .unwrap();
        assert!(matches!(state, VersionState::Conflict { .. }));
    }

    #[test]
    fn changed_size_without_digests_is_a_conflict() {
        let state =
            check_write(Some(&version(None, 10, 100)), Some(&version(None, 11, 100))).unwrap();
        assert!(matches!(state, VersionState::Conflict { .. }));
    }

    #[test]
    fn same_size_and_mtime_without_digest_is_unknown_not_fresh() {
        let state =
            check_write(Some(&version(None, 10, 100)), Some(&version(None, 10, 100))).unwrap();
        assert!(matches!(state, VersionState::Unknown { .. }));
    }

    #[test]
    fn a_new_file_conflicts_with_a_create_expectation() {
        let state = check_write(None, Some(&version(None, 10, 100))).unwrap();
        assert!(matches!(state, VersionState::Conflict { .. }));
    }

    #[test]
    fn the_same_absolute_path_on_unrelated_nodes_is_not_comparable() {
        let mut other = version(Some(&"a".repeat(64)), 10, 100);
        other.node_id = NodeId::parse("frontend-server").unwrap();
        other.filesystem_id = "fs-frontend".into();
        let state =
            check_write(Some(&version(Some(&"a".repeat(64)), 10, 100)), Some(&other)).unwrap();
        assert!(matches!(state, VersionState::Unknown { .. }));
    }

    #[test]
    fn a_shared_filesystem_is_comparable_across_nodes() {
        let mut other = version(Some(&"a".repeat(64)), 10, 100);
        other.node_id = NodeId::parse("shared-server").unwrap();
        let state =
            check_write(Some(&version(Some(&"a".repeat(64)), 10, 100)), Some(&other)).unwrap();
        assert!(matches!(state, VersionState::Fresh { strong: true }));
    }

    #[test]
    fn a_generation_change_is_a_conflict_even_with_equal_content() {
        let mut expected = version(Some(&"a".repeat(64)), 10, 100);
        expected.generation = Some(3);
        let mut current = version(Some(&"a".repeat(64)), 10, 100);
        current.generation = Some(4);
        let state = check_write(Some(&expected), Some(&current)).unwrap();
        assert!(matches!(state, VersionState::Conflict { .. }));
    }
}
