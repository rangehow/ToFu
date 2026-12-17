//! Bind a queued launch to its admitted storage selector without storing credentials.

use super::{obj, Inner, LifecycleManager};
use crate::envpolicy::Env;
use crate::json::{Object, ObjectExt};
use crate::resource_policy::{configured_storage_connection, deployment_storage_backend};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

pub(super) struct StorageSelection {
    pub fingerprint: String,
    pub local_lease: bool,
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

impl LifecycleManager {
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
        let connection =
            configured_storage_connection(environment).map(|path| self.project.join(path));
        let backend = if connection.is_some() {
            None
        } else {
            Some(deployment_storage_backend(&self.project, environment)?)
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
        let fingerprint = hex::encode(Sha256::digest(selector.to_string().as_bytes()));
        if expected.is_some_and(|value| value.as_str() != Some(&fingerprint)) {
            return Err("storage authority selection changed; restore the admitted settings or explicitly start/restart with the new selection".into());
        }
        // Preserve an automatically detected local backend through the artifact
        // preflight and resident preparation, even if the directory changes.
        let local_backend =
            backend.filter(|backend| matches!(backend.as_str(), "sqlite" | "tofudb"));
        let local_lease = local_backend.is_some();
        if let Some(backend) = local_backend {
            environment.insert("TOFU_PERSONAL_STORAGE_BACKEND".into(), backend);
        }
        Ok(StorageSelection {
            fingerprint,
            local_lease,
        })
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
