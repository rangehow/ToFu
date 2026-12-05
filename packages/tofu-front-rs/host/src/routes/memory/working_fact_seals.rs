//! Revalidate historical quotes already sealed in the owned working-facts aggregate.
use crate::routes::RouteStorageError;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::time::Instant;
use tofu_memory::working_facts::canonical_digest;
#[cfg(unix)]
use tofu_resource_fabric::migration::{FileAccess, ScopedFilesystem};

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
struct FileSeal {
    root: String,
    identity: [u64; 2],
    path: String,
}

impl FileSeal {
    fn from_source(source: &Value, seal: &Value) -> Option<Self> {
        let path = seal["path"].as_str()?;
        let root = seal["root"].as_str()?;
        let [device, inode] = seal["rootIdentity"].as_array()?.as_slice() else {
            return None;
        };
        if source["path"] != path
            || !Path::new(root).is_absolute()
            || seal["taskId"].as_str().is_none_or(str::is_empty)
            || seal["callId"].as_str().is_none_or(str::is_empty)
        {
            return None;
        }
        Some(Self {
            root: root.to_owned(),
            identity: [device.as_u64()?, inode.as_u64()?],
            path: path.to_owned(),
        })
    }

    #[cfg(unix)]
    fn digest(&self, deadline: Instant) -> io::Result<String> {
        let root = Path::new(&self.root);
        let candidate = Path::new(&self.path);
        let relative = if candidate.is_absolute() {
            candidate
                .strip_prefix(root)
                .map_err(|error| io::Error::new(io::ErrorKind::PermissionDenied, error))?
        } else {
            candidate
        };
        let relative = relative
            .to_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid sealed path"))?;
        let authorize = |access: FileAccess<'_>| match access {
            FileAccess::Read(path) if path == relative => Ok(()),
            _ => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        };
        let check = || {
            if Instant::now() >= deadline {
                Err(io::Error::from(io::ErrorKind::TimedOut))
            } else {
                Ok(())
            }
        };
        check()?;
        ScopedFilesystem::open(root, &authorize)?.digest_file(relative, self.identity, check)
    }

    #[cfg(not(unix))]
    fn digest(&self, _deadline: Instant) -> io::Result<String> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

#[derive(Default)]
pub(super) struct SealedSources {
    files: BTreeMap<String, String>,
    tools: BTreeSet<String>,
}

pub(super) struct SealSelection<'a> {
    document: &'a Map<String, Value>,
    files: BTreeMap<String, FileSeal>,
    tools: BTreeSet<String>,
}

impl<'a> SealSelection<'a> {
    pub(super) fn new(document: &'a Map<String, Value>) -> Self {
        Self {
            document,
            files: BTreeMap::new(),
            tools: BTreeSet::new(),
        }
    }

    pub(super) fn include(&mut self, source: &Value) {
        let field = match source["kind"].as_str() {
            Some("file") => "_fileSources",
            Some("tool_result") => "_toolSources",
            _ => return,
        };
        let Some(seals) = self.document.get(field).and_then(Value::as_object) else {
            return;
        };
        let key = canonical_digest(source);
        let Some(seal) = seals.get(&key) else {
            return;
        };
        if field == "_fileSources" {
            if let Some(file) = FileSeal::from_source(source, seal) {
                self.files.insert(key, file);
            }
        } else if ["taskId", "resultId"]
            .into_iter()
            .all(|field| seal[field].as_str().is_some_and(|id| !id.is_empty()))
        {
            self.tools.insert(key);
        }
    }

    pub(super) async fn load(self, deadline: Instant) -> Result<SealedSources, RouteStorageError> {
        let Self { files, tools, .. } = self;
        if files.is_empty() {
            return Ok(SealedSources {
                files: BTreeMap::new(),
                tools,
            });
        }
        let files = tokio::task::spawn_blocking(move || {
            let mut physical = BTreeMap::new();
            let mut observed = BTreeMap::new();
            for (key, file) in files {
                let digest = physical
                    .entry(file)
                    .or_insert_with_key(|file| file.digest(deadline));
                match digest {
                    Ok(version) => {
                        observed.insert(key, version.clone());
                    }
                    Err(error) if error.kind() == io::ErrorKind::TimedOut => return None,
                    Err(_) => {}
                }
            }
            Some(observed)
        })
        .await
        .map_err(|_| {
            RouteStorageError::new(
                "database_internal",
                "File source reader failed",
                false,
                None,
                None,
            )
        })?
        .ok_or_else(super::working_fact_sources::acquisition_timeout)?;
        Ok(SealedSources { files, tools })
    }
}

impl SealedSources {
    pub(super) fn state(&self, source: &Value) -> Option<(&'static str, &'static str)> {
        match source["kind"].as_str()? {
            "file" => self.files.get(&canonical_digest(source)).map(|version| {
                if source["version"] == version.as_str() {
                    ("observed", "")
                } else {
                    ("stale", "source_version_changed")
                }
            }),
            "tool_result" => self
                .tools
                .contains(&canonical_digest(source))
                .then_some(("observed", "historical_tool_observation")),
            _ => None,
        }
    }
}
