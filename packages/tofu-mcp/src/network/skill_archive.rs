//! The native host downloads one managed skill archive through its exact network route.
use super::NetworkClient;
use crate::callback::BindingCalls;
use crate::errors::CallError;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

fn policy() -> &'static Value {
    static POLICY: OnceLock<Value> = OnceLock::new();
    POLICY.get_or_init(|| {
        serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/automation_skill_sources_v1.json"
        )))
        .expect("valid embedded automation skill-source policy")
    })
}

pub(crate) async fn admit_metadata(
    binding: &dyn BindingCalls,
    environment: &str,
) -> Result<Value, CallError> {
    let origin = policy()["environments"][environment]["origin"]
        .as_str()
        .ok_or_else(|| CallError::Invalid("Invalid managed skill source environment".into()))?;
    let routes = binding
        .ask(
            "network.route_candidates",
            json!({"url":origin,"scope":"global"}),
        )
        .await?;
    // The installed metadata CLI owns its request implementation. It receives
    // a direct declaration only when the shared policy's preferred route is direct.
    Ok(json!({"direct": preferred_route_is_direct(&routes)}))
}

fn preferred_route_is_direct(routes: &Value) -> bool {
    routes
        .as_array()
        .and_then(|routes| routes.first())
        .is_some_and(|route| {
            route["mode"] == "direct"
                && route.get("proxy_url") == Some(&Value::Null)
                && route["report_token"]
                    .as_str()
                    .is_some_and(|ticket| !ticket.is_empty())
        })
}

fn archive_location(
    environment: &str,
    identity: &str,
) -> Result<(String, &'static str), CallError> {
    if identity.is_empty()
        || identity.len() > 200
        || !identity.as_bytes()[0].is_ascii_alphanumeric()
        || !identity
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
    {
        return Err(CallError::Invalid(
            "The skill source identifier is invalid".into(),
        ));
    }
    let entry = &policy()["environments"][environment];
    let origin = entry["origin"]
        .as_str()
        .filter(|origin| origin.starts_with("https://"))
        .ok_or_else(|| CallError::Invalid("Invalid managed skill source environment".into()))?;
    let sso = entry["ssoEnvironment"]
        .as_str()
        .expect("configured skill source SSO environment");
    let path = policy()["archives"]["byIdPath"]
        .as_str()
        .expect("configured skill archive path");
    Ok((
        format!(
            "{origin}{}?channel=cli",
            path.replace("{sourceId}", identity)
        ),
        sso,
    ))
}

fn archive_path(data_root: &Path, directory: &str, owner: u64) -> Result<PathBuf, CallError> {
    let invalid = || CallError::Invalid("Invalid owned skill archive staging directory".into());
    let mut parts = directory.split('/');
    let (Some(engine), Some(lease), Some(transfer), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(invalid());
    };
    let kernel_identity = engine
        .strip_prefix("engine-")
        .and_then(|part| part.split_once('-'));
    let positive = |part: &str| part.parse::<u64>().is_ok_and(|value| value > 0);
    if !kernel_identity.is_some_and(|(pid, start)| positive(pid) && positive(start)) {
        return Err(invalid());
    }
    let (hash, suffix) = lease
        .split_once('-')
        .map_or((lease, None), |(hash, suffix)| (hash, Some(suffix)));
    if hash.len() != 12
        || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        || suffix.is_some_and(|suffix| !positive(suffix))
    {
        return Err(invalid());
    }
    let serial = transfer
        .strip_prefix("skill-source-")
        .filter(|value| value.len() == 6)
        .ok_or_else(invalid)?;
    if !serial.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err(invalid());
    }
    let uid = fs::metadata("/proc/self").map_err(|_| invalid())?.uid();
    let root = data_root.join("automation-skill-transfers");
    let engine = root.join(engine);
    let lease = engine.join(lease);
    let stage = lease.join(transfer);
    for path in [&root, &engine, &lease, &stage] {
        let metadata = fs::symlink_metadata(path).map_err(|_| invalid())?;
        if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
            return Err(invalid());
        }
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(lease.join(".tofu-scratch.json"))
        .map_err(|_| invalid())?;
    let limit = crate::queue_policy::BYTE_LIMIT as u64;
    if !file.metadata().is_ok_and(|metadata| {
        metadata.is_file()
            && metadata.uid() == uid
            && metadata.mode() & 0o077 == 0
            && metadata.len() <= limit
    }) {
        return Err(invalid());
    }
    let mut buf = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|_| invalid())?;
    if buf.len() as u64 > limit {
        return Err(invalid());
    }
    let marker: Value = serde_json::from_slice(&buf).map_err(|_| invalid())?;
    if marker["kind"] != "task"
        || marker["owner_user_id"] != owner
        || !marker["task_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("automation-run:"))
    {
        return Err(invalid());
    }
    Ok(stage.join("archive.zip"))
}

pub(crate) async fn download(
    network: &NetworkClient,
    data_root: &Path,
    owner: u64,
    request: &Value,
    cancel: &CancellationToken,
) -> Result<Value, CallError> {
    let string = |key| {
        request[key]
            .as_str()
            .ok_or_else(|| CallError::Invalid("Invalid managed skill archive request".into()))
    };
    let (url, sso) = archive_location(string("environment")?, string("source_id")?)?;
    let destination = archive_path(data_root, string("stage")?, owner)?;
    let token = string("credential")?;
    let maximum_token_bytes = policy()["metadata"]["maximumCredentialCharacters"]
        .as_u64()
        .expect("skill credential maximum");
    if token.is_empty()
        || token.len() as u64 > maximum_token_bytes
        || !token.bytes().all(|b| (33..=126).contains(&b))
    {
        return Err(CallError::Invalid(
            "The selected skill credential is invalid".into(),
        ));
    }
    let maximum_bytes = policy()["archives"]["maximumBytes"]
        .as_u64()
        .expect("skill archive byte contract");
    let deadline = Instant::now()
        + Duration::from_secs(
            policy()["archives"]["timeoutSeconds"]
                .as_u64()
                .expect("skill archive deadline"),
        );
    let exchange = async {
        let mut response = network
            .send(&url, |client| {
                client
                    .get(&url)
                    .header("access-token", token)
                    .header("X-MTSKILLS-SSO-Env", sso)
            })
            .await
            .map_err(|_| CallError::Transport("The managed skill source is unavailable".into()))?;
        if response.status().as_u16() != 200 {
            return Err(CallError::Error(
                "The managed skill source did not return a complete archive".into(),
            ));
        }
        let declared = response.content_length();
        if declared.is_some_and(|size| size > maximum_bytes) {
            return Err(CallError::Invalid(
                "The skill archive exceeds its declared byte limit".into(),
            ));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| {
            CallError::Transport("The skill archive transfer was interrupted".into())
        })? {
            if (bytes.len() as u64).saturating_add(chunk.len() as u64) > maximum_bytes {
                return Err(CallError::Invalid(
                    "The skill archive exceeds its declared byte limit".into(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.is_empty() || declared.is_some_and(|size| size != bytes.len() as u64) {
            return Err(CallError::Error(
                "The managed skill source returned an incomplete archive".into(),
            ));
        }
        Ok(bytes)
    };
    let bytes = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(CallError::Cancelled("Skill archive download cancelled".into())),
        reply = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), exchange) => reply
            .map_err(|_| CallError::Transport("The managed skill archive deadline elapsed".into()))??,
    };
    // Keep user data volume writes off the single MCP network event loop.
    let (writer, receipt) = tokio::sync::oneshot::channel();
    let cancelled = cancel.clone();
    std::thread::Builder::new()
        .name("skill-archive-write".into())
        .spawn(move || {
            let result = write_archive(&destination, &bytes, deadline, &cancelled);
            let _ = writer.send(result);
        })
        .map_err(|_| CallError::Unavailable("The skill archive writer could not start".into()))?;
    receipt.await.map_err(|_| {
        CallError::Unavailable("The skill archive writer stopped unexpectedly".into())
    })?
}

fn write_archive(
    destination: &Path,
    bytes: &[u8],
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Value, CallError> {
    let unavailable = || CallError::Error("The complete skill archive could not be staged".into());
    if cancel.is_cancelled() || Instant::now() >= deadline {
        return Err(CallError::Cancelled(
            "Skill archive staging cancelled or expired".into(),
        ));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(destination)
        .map_err(|_| unavailable())?;
    let mut digest = Sha256::new();
    let chunk = policy()["archives"]["chunkBytes"]
        .as_u64()
        .expect("skill archive chunk bytes") as usize;
    let staged = (|| {
        for part in bytes.chunks(chunk) {
            if cancel.is_cancelled() || Instant::now() >= deadline {
                return Err(CallError::Cancelled(
                    "Skill archive staging cancelled or expired".into(),
                ));
            }
            file.write_all(part).map_err(|_| unavailable())?;
            digest.update(part);
        }
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err(CallError::Cancelled(
                "Skill archive staging cancelled or expired".into(),
            ));
        }
        Ok(json!({"bytes":bytes.len(),"sha256":format!("{:x}",digest.finalize())}))
    })();
    if staged.is_err() {
        drop(file);
        let _ = fs::remove_file(destination);
    }
    staged
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, DirBuilderExt};

    #[test]
    fn metadata_admission_preserves_the_shared_preferred_route() {
        let direct = json!({"mode":"direct","proxy_url":null,"report_token":"ticket"});
        let proxy =
            json!({"mode":"proxy","proxy_url":"http://proxy.invalid:8080","report_token":"ticket"});
        assert!(preferred_route_is_direct(&json!([direct, proxy])));
        assert!(!preferred_route_is_direct(&json!([proxy, direct])));
        assert!(!preferred_route_is_direct(
            &json!([{"mode":"direct","proxy_url":null}])
        ));
        assert!(!preferred_route_is_direct(&json!([])));
    }

    #[test]
    fn the_registered_archive_origin_and_private_stage_own_the_transfer() {
        let (url, sso) = archive_location("test", "module.1").unwrap();
        assert_eq!(
            url,
            "https://friday.ai.test.internal.example.com/mcphub-api/skill/module.1/download?channel=cli"
        );
        assert_eq!(sso, "test");
        assert!(archive_location("test", "../../other").is_err());
        assert!(archive_location("unknown", "module").is_err());

        let serial = getrandom::u64().unwrap();
        let root = std::env::temp_dir().join(format!("tofu-skill-archive-{serial:016x}"));
        let transfers = root.join("automation-skill-transfers");
        let lease = transfers.join("engine-7-9/012345abcdef");
        let stage = lease.join("skill-source-a3AbCd");
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&stage)
            .unwrap();
        let mut marker = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(lease.join(".tofu-scratch.json"))
            .unwrap();
        serde_json::to_writer(
            &mut marker,
            &json!({"kind":"task","task_id":"automation-run:fixture","owner_user_id":7}),
        )
        .unwrap();
        symlink(&stage, lease.join("skill-source-ZZ1234")).unwrap();
        assert!(archive_path(&root, "engine-7-9/012345abcdef/skill-source-ZZ1234", 7).is_err());
        assert!(archive_path(&root, "engine-7-9/../skill-source-a3AbCd", 7).is_err());
        let relative = "engine-7-9/012345abcdef/skill-source-a3AbCd";
        assert!(archive_path(&root, relative, 8).is_err());
        let archive = archive_path(&root, relative, 7).unwrap();
        let exact = b"complete fixture archive";
        let live = CancellationToken::new();
        let deadline = Instant::now() + Duration::from_secs(60);
        let receipt = write_archive(&archive, exact, deadline, &live).unwrap();
        assert_eq!(
            receipt,
            json!({"bytes":exact.len(),"sha256":format!("{:x}",Sha256::digest(exact))})
        );
        assert!(write_archive(&archive, b"replacement", deadline, &live).is_err());
        assert_eq!(fs::read(&archive).unwrap(), exact);
        assert_eq!(fs::metadata(&archive).unwrap().mode() & 0o777, 0o600);
        live.cancel();
        let refused = stage.join("cancelled");
        assert!(write_archive(&refused, exact, deadline, &live).is_err());
        assert!(!refused.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn archive_path_rejects_oversize_scratch_marker() {
        let root = tempfile::tempdir().unwrap();
        let relative = "engine-7-9/012345abcdef/skill-source-a3AbCd";
        let lease = root
            .path()
            .join("automation-skill-transfers/engine-7-9/012345abcdef");
        let stage = lease.join("skill-source-a3AbCd");
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&stage)
            .unwrap();
        let base = serde_json::to_vec(
            &json!({"kind":"task","task_id":"automation-run:fixture","owner_user_id":7}),
        )
        .unwrap();
        let marker_path = lease.join(".tofu-scratch.json");
        let write_marker = |bytes: &[u8]| {
            let _ = fs::remove_file(&marker_path);
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&marker_path)
                .unwrap();
            file.write_all(bytes).unwrap();
        };

        let mut exact = base.clone();
        exact.resize(crate::queue_policy::BYTE_LIMIT, b' ');
        write_marker(&exact);
        assert!(archive_path(root.path(), relative, 7).is_ok());

        let mut oversize = base;
        oversize.resize(crate::queue_policy::BYTE_LIMIT + 1, b' ');
        write_marker(&oversize);
        let err = archive_path(root.path(), relative, 7)
            .expect_err("oversize scratch marker must be rejected");
        assert!(matches!(err, CallError::Invalid(_)), "unexpected: {err:?}");
    }
}
