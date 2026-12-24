//! Resolve one exact managed credential from the automation's storage scope.
use super::*;
use tofu_storage_client::CredentialFiles;

mod archive;
mod metadata;

pub(super) fn check(
    controller: &Run<'_>,
    run: &Value,
    step: &str,
    parent_cancel: &CancelToken,
) -> Result<Value, String> {
    let deadline = run["deadlineAt"]
        .as_f64()
        .ok_or("The skill-source check has no deadline")?;
    let remaining = Duration::try_from_secs_f64((deadline - now_secs()).max(0.0))
        .map_err(|_| "The skill-source deadline is invalid")?;
    if remaining.is_zero() || parent_cancel.is_cancelled() {
        return Err("The skill-source check was withdrawn".into());
    }
    let cancel = CancelToken::new();
    let forwarded = cancel.clone();
    let _stop = parent_cancel.on_cancel(move || {
        forwarded.cancel("automation_skill_check_cancelled");
    });
    std::thread::scope(|scope| {
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let expiry = cancel.clone();
        scope.spawn(move || {
            if wait.recv_timeout(remaining) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                expiry.cancel("automation_skill_check_deadline");
            }
        });
        let result = check_packages(controller, run, step, &cancel);
        drop(done);
        result
    })
}

fn check_packages(
    controller: &Run<'_>,
    run: &Value,
    step: &str,
    cancel: &CancelToken,
) -> Result<Value, String> {
    use super::skill_snapshots::{self, Revision};
    let arguments = &run["steps"][step]["arguments"];
    let names = arguments["names"]
        .as_array()
        .ok_or("The skill-source check has no names")?;
    let source = load(controller, run)?;
    let node = installed("node")?;
    let cli = installed("mtskills")?;
    let store = skill_snapshots::open_artifacts(&controller.ctx.data_root)?;
    let data_root = controller
        .ctx
        .data_root
        .canonicalize()
        .map_err(|_| "The skill archive data directory is unavailable")?;
    let scratch = controller
        .ctx
        .skill_transfer_scratch
        .get_or_init(|| {
            let root = data_root.join("automation-skill-transfers");
            let checked = tofu_knowledge_studio::skills::automation_artifacts::op_check_dir(
                &json!({"path":root,"create":true}),
            )
            .map_err(|_| "The private skill transfer workspace is unavailable")?;
            if checked["ok"] != true {
                return Err("The skill transfer workspace is not private".into());
            }
            crate::engine::scratch::ScratchRoot::open_at(root)
                .map_err(|_| "The private skill transfer workspace is unavailable".into())
        })
        .as_ref()
        .map_err(Clone::clone)?;
    let owner =
        i64::try_from(controller.ctx.owner_user_id).map_err(|_| "Invalid skill source owner")?;
    let tenant = (!controller.tenant.is_empty()).then_some(controller.tenant);
    let mut revisions = Vec::with_capacity(names.len());
    for name in names {
        if cancel.is_cancelled() {
            return Err("The skill-source check was withdrawn".into());
        }
        let name = name.as_str().ok_or("Invalid skill source name")?;
        let stage = archive::ArchiveStage::open(
            scratch,
            controller.ctx.owner_user_id,
            controller.id,
            &data_root,
        )?;
        let admitted = network_host(controller)?
            .request(
                "native_skill_metadata_admit",
                json!({
                    "owner_user_id":controller.ctx.owner_user_id,"environment":source.environment,
                }),
                Some(cancel),
            )
            .map_err(|_| "The managed skill metadata route is unavailable")?;
        if admitted["direct"] != true {
            return Err(
                "The installed skill metadata CLI requires an admitted direct route".into(),
            );
        }
        let selected = metadata::search(&node, &cli, stage.path(), &source, name, cancel)?;
        let source_id = selected["sourceId"]
            .as_str()
            .ok_or("Missing selected skill source identity")?;
        let archive = stage.fetch(controller, &source, source_id, cancel)?;
        let maximum = provider_policy()["archives"]["maximumBytes"]
            .as_u64()
            .expect("skill archive byte maximum");
        let staged = tofu_knowledge_studio::skills::installer::op_stage_snapshot(&json!({
            "archive_path":archive,"extract_dir":stage.path().join("unpacked"),
            "parent_directory":stage.path(),"max_bytes":maximum,
        }))
        .map_err(|_| "The managed skill archive failed complete package validation")?;
        let root = staged["root"]
            .as_str()
            .ok_or("Missing sealed skill package root")?;
        let seal = &staged["seal"];
        let digest = seal["content_sha256"]
            .as_str()
            .ok_or("Missing sealed skill package digest")?;
        if staged["metadata"]["name"] != name {
            return Err("The skill archive name differs from the selected source".into());
        }
        store
            .promote(owner, tenant, std::path::Path::new(root), seal)
            .map_err(|_| "The complete skill package could not be durably published")?;
        let version = staged["metadata"]["version"]
            .as_str()
            .filter(|version| !version.is_empty() && version.chars().count() <= 200)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("sha256:{digest}"));
        revisions.push(Revision {
            skill_id: name.to_owned(),
            version,
            digest: digest.to_owned(),
            source_id: source_id.to_owned(),
        });
    }
    if cancel.is_cancelled() || load(controller, run)?.revision != source.revision {
        return Err("The skill-source check was withdrawn or its source changed".into());
    }
    revisions.sort_by(|left, right| left.skill_id.cmp(&right.skill_id));
    let snapshot =
        skill_snapshots::identity(controller.ctx.owner_user_id, controller.tenant, &revisions);
    let previous = previous_snapshot(controller, run, step)?;
    let changed = previous
        .as_deref()
        .map_or(arguments["initialize"] == "process", |id| id != snapshot);
    Ok(
        json!({"snapshotId":snapshot,"revisions":revisions,"changed":changed,"baselineEstablished":previous.is_none()}),
    )
}

fn network_host<'a>(controller: &'a Run<'_>) -> Result<&'a McpHostClient, String> {
    controller
        .ctx
        .mcp_client
        .as_deref()
        .filter(|host| host.has_native_network(controller.ctx.owner_user_id))
        .ok_or_else(|| "The owner-bound skill transport is unavailable".into())
}

fn installed(name: &str) -> Result<std::path::PathBuf, String> {
    use std::os::unix::fs::PermissionsExt;
    let path =
        std::env::var_os("PATH").ok_or("The installed skill metadata runtime is unavailable")?;
    std::env::split_paths(&path)
        .filter(|path| path.is_absolute())
        .map(|dir| dir.join(name))
        .find(|path| {
            path.metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
        .ok_or_else(|| format!("The installed skill metadata runtime is missing {name}"))
}

fn previous_snapshot(
    controller: &Run<'_>,
    run: &Value,
    step: &str,
) -> Result<Option<String>, String> {
    let owner = controller.ctx.owner_user_id;
    let prefix = repo_prefix_op(&json!({"owner_id":owner,"tenant":controller.tenant}))
        .map_err(|error| error.message)?;
    let prefix = prefix.as_str().ok_or("Invalid automation run owner")?;
    let definition = run["definitionId"]
        .as_str()
        .ok_or("Missing skill inventory definition")?;
    let created = run["createdAt"]
        .as_f64()
        .ok_or("Missing skill inventory creation time")?;
    let id = run["id"]
        .as_str()
        .ok_or("Missing skill inventory run identity")?;
    let history = format!("{prefix}{definition}:");
    let mut before = format!("{history}{:016}:{id}", (created * 1000.0) as u64);
    loop {
        let page = controller.query("record.list", json!({
            "user_id":owner,"automation_tenant":controller.tenant,"namespace":namespace("history"),
            "prefix":history,"before_key":before,
        }))?;
        let rows = page
            .as_array()
            .ok_or("Invalid skill inventory history page")?;
        let Some(last) = rows.last() else {
            return Ok(None);
        };
        for row in rows {
            let prior_id = row["value"]["id"]
                .as_str()
                .ok_or("Invalid skill inventory history pointer")?;
            let prior = controller.query("record.get", json!({
                "user_id":owner,"automation_tenant":controller.tenant,"namespace":namespace("run"),
                "key":format!("{prefix}{prior_id}"),
            }))?;
            let prior = &prior["value"];
            if prior["id"] != prior_id
                || prior["ownerId"] != owner
                || prior["definitionId"] != definition
                || prior["tenantId"].as_str().unwrap_or_default() != controller.tenant
            {
                return Err("The skill inventory history pointer differs from its run".into());
            }
            let prior_step = &prior["steps"][step];
            if let Some(snapshot) = prior_step["output"]["snapshotId"].as_str().filter(|_| {
                prior_step["status"] == "succeeded"
                    && prior_step["arguments"]["provider"] == "mtskills"
            }) {
                return Ok(Some(snapshot.to_owned()));
            }
        }
        let next = last["key"]
            .as_str()
            .filter(|key| key.starts_with(&history) && *key < before.as_str())
            .ok_or("The skill inventory history cursor did not advance")?;
        before = next.to_owned();
    }
}

pub(super) struct Source {
    pub(super) revision: u64,
    pub(super) environment: String,
    pub(super) token: String,
}

pub(super) fn provider_policy() -> &'static Value {
    static POLICY: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    POLICY.get_or_init(|| {
        serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/automation_skill_sources_v1.json"
        )))
        .expect("valid embedded automation skill-source policy")
    })
}

pub(super) fn load(controller: &Run<'_>, run: &Value) -> Result<Source, String> {
    if !run["principal"]["scopes"]
        .as_array()
        .is_some_and(|scopes| scopes.iter().any(|scope| scope == "skills:read"))
    {
        return Err("The frozen automation grant has no skill-source read authority".into());
    }
    let owner =
        i64::try_from(controller.ctx.owner_user_id).map_err(|_| "Invalid skill source owner")?;
    let schema = storage_schema();
    let source_id = schema["x-skillSource"]["id"]
        .as_str()
        .expect("skill-source identity");
    let record_key = tofu_knowledge_studio::skills::automation_records::source_key(
        source_id,
        owner,
        controller.tenant,
    );
    let binding = controller.query("record.get", json!({
        "user_id":owner,"automation_tenant":controller.tenant,"namespace":namespace("skillSource"),"key":record_key,
    }))?;
    let files = CredentialFiles::in_config_dir(&controller.ctx.data_root.join("config"));
    read_source(owner, controller.tenant, &binding, |name| {
        files
            .read_vault_entry(name)
            .map_err(|_| "The managed skill credential could not be opened".into())
    })
}

fn read_source(
    owner: i64,
    tenant: &str,
    binding: &Value,
    read_secret: impl FnOnce(&str) -> Result<Option<String>, String>,
) -> Result<Source, String> {
    use tofu_knowledge_studio::skills::automation_records::validate_owned_source_record;
    let record = binding["value"]
        .as_object()
        .ok_or("No managed skill source has been configured")?;
    let revision = binding["version"]
        .as_u64()
        .filter(|revision| *revision > 0)
        .ok_or("The managed skill source has no accepted revision")?;
    let schema = storage_schema();
    validate_owned_source_record(record, owner, tenant, schema)
        .map_err(|_| "The managed skill source configuration failed ownership validation")?;
    if record["active"] != true {
        return Err("The managed skill source is inactive".into());
    }
    let reference = record["credentialRef"]
        .as_str()
        .ok_or("No managed skill credential is selected")?;
    let token = read_secret(&format!("skill.{reference}"))?
        .ok_or("The selected skill credential is unavailable")?;
    let maximum = provider_policy()["metadata"]["maximumCredentialCharacters"]
        .as_u64()
        .expect("skill credential bound");
    if token.is_empty()
        || token.len() as u64 > maximum
        || !token.bytes().all(|byte| (33..=126).contains(&byte))
    {
        return Err("The selected skill credential has an invalid format".into());
    }
    let domain = &schema["x-skillSource"]["credentialSealDomain"];
    let sealed = json!([domain, owner, tenant, token]);
    let seal = format!("{:x}", Sha256::digest(sealed.to_string().as_bytes()));
    if record["credentialSeal"] != seal {
        return Err("The selected skill credential differs from its accepted version".into());
    }
    let environment = record["environment"]
        .as_str()
        .ok_or("Invalid source environment")?
        .to_owned();
    Ok(Source {
        revision,
        environment,
        token,
    })
}
