//! Bind a queued launch to its admitted storage selector without storing credentials.

use super::{obj, Inner, LifecycleManager};
use crate::envpolicy::Env;
use crate::json::{Object, ObjectExt};
use crate::resource_policy::{
    configured_storage_connection, deployment_storage_backend, persistent_data_path,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub(super) struct StorageSelection {
    pub fingerprint: String,
    pub local_lease: bool,
    legacy_fingerprint: String,
}

impl StorageSelection {
    fn matches(&self, fingerprint: &str) -> bool {
        self.fingerprint == fingerprint || self.legacy_fingerprint == fingerprint
    }
}

pub(super) fn configured_scope_id(environment: &Env, key: &str) -> Result<u64, String> {
    let Some(raw) = environment
        .get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    else {
        return Ok(1);
    };
    raw.parse()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| format!("{key} must be a positive integer"))
}

/// Resolve the storage authority and pin automatic personal-backend selection
/// before either preparation or child launch uses the environment.
pub(super) fn select_storage(
    project: &Path,
    environment: &mut Env,
) -> Result<StorageSelection, String> {
    let connection = configured_storage_connection(environment).map(|path| project.join(path));
    let backend = if connection.is_some() {
        None
    } else {
        Some(deployment_storage_backend(project, environment)?)
    };
    let tenant = if backend.as_deref() == Some("tofudb") {
        Some(configured_scope_id(environment, "TOFUDB_TENANT_ID")?)
    } else {
        None
    };
    let selector = json!({
        "version": 1,
        "backend": backend,
        "connectionFile": connection.as_ref().map(|path| path.to_string_lossy()),
        "owner": configured_scope_id(environment, "TOFUDB_OWNER_ID")?,
        "tenant": tenant,
    });
    // Older in-process managers used serde_json's preserve_order feature.
    let legacy = format!(
        r#"{{"version":{},"backend":{},"connectionFile":{},"owner":{},"tenant":{}}}"#,
        selector["version"],
        selector["backend"],
        selector["connectionFile"],
        selector["owner"],
        selector["tenant"],
    );
    let local_backend = backend.filter(|backend| matches!(backend.as_str(), "sqlite" | "tofudb"));
    let local_lease = local_backend.is_some();
    if let Some(backend) = local_backend {
        environment.insert("TOFU_PERSONAL_STORAGE_BACKEND".into(), backend);
    }
    Ok(StorageSelection {
        fingerprint: canonical_fingerprint(selector),
        local_lease,
        legacy_fingerprint: hex::encode(Sha256::digest(legacy.as_bytes())),
    })
}

fn canonical_fingerprint(mut value: Value) -> String {
    value.sort_all_objects();
    hex::encode(Sha256::digest(value.to_string().as_bytes()))
}

pub(super) fn installation_binding(data_directory: &Path, selection_sha256: &str) -> String {
    canonical_fingerprint(json!({
        "dataDirectory": data_directory.to_string_lossy(),
        "storageSelectionSha256": selection_sha256,
    }))
}

/// Bind an installation to the selected directory and authority before preparation.
pub fn bind_install_storage(project: &Path, environment: &mut Env) -> Result<String, String> {
    let data_directory = persistent_data_path(project, environment);
    let selection = select_storage(project, environment)?;
    Ok(installation_binding(
        &data_directory,
        &selection.fingerprint,
    ))
}

fn worker_storage_selection(worker: &Object) -> Option<(&Path, &str)> {
    let data_directory = worker.get("dataDirectory")?.as_str().map(Path::new)?;
    let selection = worker.get("storageSelectionSha256")?.as_str()?;
    (data_directory.is_absolute() && crate::certification::is_sha256(selection))
        .then_some((data_directory, selection))
}

pub(super) fn worker_installation_binding(worker: &Object) -> Option<String> {
    let (directory, selection) = worker_storage_selection(worker)?;
    Some(installation_binding(directory, selection))
}

impl LifecycleManager {
    pub(super) fn installation_worker_selection(
        &self,
        s: &Inner,
        worker: &Object,
        expected: &str,
    ) -> Option<String> {
        let (data_directory, recorded) = worker_storage_selection(worker)?;
        if installation_binding(data_directory, recorded) == expected {
            return Some(recorded.to_owned());
        }
        // Reconstruct a canonical selector only when the current settings still
        // prove the existing worker's recorded v1 selection.
        self.worker_environment(&Self::server_env_for_recovery(s), self.port(s))
            .and_then(|mut env| select_storage(&self.project, &mut env))
            .ok()
            .filter(|selection| {
                selection.matches(recorded)
                    && installation_binding(data_directory, &selection.fingerprint) == expected
            })
            .map(|selection| selection.fingerprint)
    }

    pub(super) fn remember_installation_worker_selection(s: &mut Inner, selection: Option<String>) {
        if let (Some(selection), Some(worker)) = (
            selection,
            s.state.get_mut("worker").and_then(Value::as_object_mut),
        ) {
            worker.insert("storageSelectionSha256".into(), json!(selection));
        }
    }

    fn storage_selection_record(s: &Inner) -> Option<&Value> {
        ["worker", "replacementRetry"].into_iter().find_map(|key| {
            let record = s.state.get(key)?;
            record
                .get("storageSelectionSha256")
                .filter(|value| !value.is_null())
                .map(|_| record)
        })
    }

    pub(super) fn storage_selection_for_recovery(s: &Inner) -> Option<&Value> {
        Self::storage_selection_record(s)?.get("storageSelectionSha256")
    }

    /// Resolve the same selector as native preparation. The witness names the
    /// configured connection slot, so refreshing its connection document is allowed.
    pub(super) fn prepare_storage_selection(
        &self,
        environment: &mut Env,
        expected: Option<&Value>,
    ) -> Result<StorageSelection, String> {
        let selection = select_storage(&self.project, environment)?;
        if expected.is_some_and(|value| !value.as_str().is_some_and(|sha| selection.matches(sha))) {
            return Err("storage authority selection changed; restore the admitted settings or explicitly start/restart with the new selection".into());
        }
        Ok(selection)
    }

    pub(super) fn remember_replacement_storage_selection(
        s: &mut Inner,
        fingerprint: &str,
        local_lease: Option<bool>,
    ) {
        let mut retry = s.state.obj_of("replacementRetry");
        retry.insert("storageSelectionSha256".into(), json!(fingerprint));
        retry.insert("localStorageLease".into(), json!(local_lease));
        s.state
            .insert("replacementRetry".into(), Value::Object(retry));
    }

    pub(super) fn local_storage_lease_directory(&self, s: &Inner) -> Option<PathBuf> {
        if let Some(local_lease) = Self::storage_selection_record(s)
            .and_then(|record| record.get("localStorageLease"))
            .and_then(Value::as_bool)
        {
            return local_lease.then(|| self.storage_data_dir(s));
        }
        // Records written by earlier managers did not include the lease mode.
        let mut environment = self
            .worker_environment(&Self::server_env_for_recovery(s), self.port(s))
            .ok()?;
        let selection = self
            .prepare_storage_selection(&mut environment, Self::storage_selection_for_recovery(s))
            .ok()?;
        selection.local_lease.then(|| self.storage_data_dir(s))
    }

    pub(super) fn refuse_recovery_storage_selection(
        &self,
        s: &mut Inner,
        source: &str,
        error: &str,
    ) -> Object {
        s.state
            .insert("pendingRecoverySource".into(), json!(source));
        Self::set_observed(s, "conflict", error);
        self.save_logged(s);
        obj(json!({"ok": false, "message": error}))
    }

    pub(super) fn verified_recovery_worker_environment(&self, s: &Inner) -> Result<Env, String> {
        let mut environment =
            self.worker_environment(&Self::server_env_for_recovery(s), self.port(s))?;
        if let Some(expected) = Self::storage_selection_for_recovery(s) {
            self.prepare_storage_selection(&mut environment, Some(expected))?;
        }
        Ok(environment)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_fingerprint_is_canonical_and_accepts_old_insertion_order() {
        let mut environment = Env::from([(
            "TOFU_STORAGE_CONNECTION_FILE".into(),
            "authority.json".into(),
        )]);
        let selection = select_storage(Path::new(""), &mut environment).unwrap();
        let canonical = hex::encode(Sha256::digest(
            br#"{"backend":null,"connectionFile":"authority.json","owner":1,"tenant":null,"version":1}"#,
        ));
        let legacy = hex::encode(Sha256::digest(
            br#"{"version":1,"backend":null,"connectionFile":"authority.json","owner":1,"tenant":null}"#,
        ));
        assert_eq!(selection.fingerprint, canonical);
        assert!(selection.matches(&legacy));
        assert!(selection.matches(&canonical));
    }
}
