use std::collections::BTreeSet;

use super::inspect::short_hash;
use crate::test_behavior::WorkspaceGraph;

pub(super) const RUNTIME_CRATES: [(&str, &str, &str); 5] = [
    ("server", "tofu-server", "tofu-server"),
    ("engine", "tofu-core-rs", "tofu-engine"),
    ("sql_authority", "tofu-sql-authority", "tofu-sql-authority"),
    ("tofu_db", "tofu-db", "tofu-db"),
    ("manager", "tofu-manager", "tofu-manager"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ShipMode {
    NoOp,
    ReverifyOnly,
    FrontendOnly,
    Incremental,
    Full,
}

impl ShipMode {
    pub(super) fn as_str(&self) -> &'static str {
        match self {
            Self::NoOp => "no-op",
            Self::ReverifyOnly => "reverify-only",
            Self::FrontendOnly => "frontend-only",
            Self::Incremental => "incremental",
            Self::Full => "full",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BuildSelection {
    pub frontend: bool,
    pub server: bool,
    pub engine: bool,
    pub sql_authority: bool,
    pub tofu_db: bool,
    pub manager: bool,
}

impl BuildSelection {
    pub(super) fn any_rust(&self) -> bool {
        self.server || self.engine || self.sql_authority || self.tofu_db || self.manager
    }

    pub(super) fn all_rust(&self) -> bool {
        self.server && self.engine && self.sql_authority && self.tofu_db && self.manager
    }

    pub(super) fn cargo_build_args(&self) -> Vec<String> {
        let mut args = vec![
            "build".to_owned(),
            "--locked".to_owned(),
            "--offline".to_owned(),
            "--release".to_owned(),
        ];
        // `tofu-server` embeds `tofu-engine` via argv[0] multicall dispatch
        // (`packages/tofu-server/src/bin/tofu_server.rs`), so whenever `server`
        // is selected we link `tofu-server` once and hardlink `tofu-engine` to it.
        let need_standalone_engine = self.engine && !self.server;
        let flags = [
            (self.server, "tofu-server", "tofu-server"),
            (need_standalone_engine, "tofu-core-rs", "tofu-engine"),
            (
                self.sql_authority,
                "tofu-sql-authority",
                "tofu-sql-authority",
            ),
            (self.tofu_db, "tofu-db", "tofu-db"),
            (self.manager, "tofu-manager", "tofu-manager"),
        ];
        for (selected, pkg, bin) in flags {
            if selected {
                args.push("-p".to_owned());
                args.push(pkg.to_owned());
                args.push("--bin".to_owned());
                args.push(bin.to_owned());
            }
        }
        args
    }

    /// `tofu-server` embeds `tofu-engine` (and `tofu-mcp-host`) via argv[0]
    /// multicall dispatch at zero extra build/link cost. Whenever `server` is
    /// built, `engine` MUST be refreshed via hardlink to the newly compiled
    /// `tofu-server` so a split stale `tofu-engine` is never left behind.
    pub(super) fn uses_multicall_engine(&self) -> bool {
        self.server
    }

    pub(super) fn built_roles(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.frontend {
            out.push("frontend");
        }
        if self.server {
            out.push("server");
        }
        if self.engine || self.uses_multicall_engine() {
            out.push("engine");
        }
        if self.sql_authority {
            out.push("sql_authority");
        }
        if self.tofu_db {
            out.push("tofu_db");
        }
        if self.manager {
            out.push("manager");
        }
        out
    }

    pub(super) fn reused_roles(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if !self.frontend {
            out.push("frontend");
        }
        if !self.server {
            out.push("server");
        }
        if !(self.engine || self.uses_multicall_engine()) {
            out.push("engine");
        }
        if !self.sql_authority {
            out.push("sql_authority");
        }
        if !self.tofu_db {
            out.push("tofu_db");
        }
        if !self.manager {
            out.push("manager");
        }
        out
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LiveSnapshot {
    pub server_up: bool,
    pub server_pid: Option<u32>,
    pub live_boot_id: Option<String>,
    pub manager_up: bool,
    pub running_revision: Option<String>,
    pub running_binary_sha: Option<String>,
    pub release_slot_sha: Option<String>,
    pub release_slot_verified: bool,
    pub frontend_bundle_present: bool,
    pub disk_frontend_manifest_sha: Option<String>,
    pub release_slot_frontend_manifest_sha: Option<String>,
    pub live_frontend_ok: bool,
    pub live_frontend_degraded: bool,
    pub manager_running_sha: Option<String>,
    pub manager_published_sha: Option<String>,
    pub manager_published: Option<bool>,
    pub manager_identity: Option<String>,
    pub manager_allowed_projects: Vec<String>,
    pub manager_source_project_path: Option<String>,
    pub has_slot_server: bool,
    pub has_slot_engine: bool,
    pub has_slot_sql_authority: bool,
    pub has_slot_manager: bool,
    pub has_tofu_db: bool,
    /// Candidate file on disk, used by ship-plan.
    pub tofu_db_sha: Option<String>,
    /// Manager selection for the current server, used by live verdicts.
    pub running_tofu_db_sha: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShipPlan {
    pub mode: ShipMode,
    pub build: BuildSelection,
    pub changed_files: Vec<String>,
    pub reasons: Vec<String>,
    pub activate_manager: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProbeSpec {
    pub raw: String,
    pub method: String,
    pub path: String,
    pub expected_statuses: Vec<u16>,
    pub json_expect: Option<(String, String)>,
}

#[derive(Clone, Debug)]
pub(super) struct ProbeOutcome {
    pub(super) spec: String,
    pub(super) ok: bool,
    pub(super) status: u16,
    pub(super) elapsed_ms: u64,
    pub(super) detail: String,
}

#[derive(Clone, Debug)]
pub(super) struct VerifyCmdOutcome {
    pub(super) cmd: String,
    pub(super) ok: bool,
    pub(super) exit_code: i32,
    pub(super) elapsed_ms: u64,
    pub(super) output_tail: String,
}

// ── Exact Cargo-Graph Change-Impact Ship Planner ────────────────────────────

pub(super) fn is_frontend_path(rel: &str) -> bool {
    rel.starts_with("frontend/")
        || rel == "index.html"
        || rel == "package.json"
        || rel == "package-lock.json"
        || rel == "tsconfig.json"
        || rel.starts_with("vite.config.")
        || rel.starts_with("contracts/")
        || rel.starts_with("static/settings_panels/")
        || rel == "static/styles.css"
        || rel == "static/project-integration.css"
        || (rel.starts_with("scripts/compose_frontend_") && rel.ends_with(".mjs"))
        || matches!(
            rel,
            "scripts/build_frontend.mjs"
                | "scripts/gen_i18n_contract.mjs"
                | "scripts/frontend_vendor_assets.mjs"
                | "scripts/compose_settings_panels.mjs"
                | "scripts/vite_asset_manifest.mjs"
                | "scripts/vite_asset_publication.mjs"
                | "scripts/gen_system_note_presentation.mjs"
                | "scripts/check_note_presentation_parity.mjs"
                | "scripts/frontend_bundle_canary.mjs"
                | "scripts/check_frontend_tdz.mjs"
        )
}

pub(super) fn is_doc_or_integration_test_only(rel: &str) -> bool {
    if rel.ends_with(".md") || rel.starts_with("docs/") {
        return true;
    }
    // `packages/<crate>/tests/<file>.rs` does not compile into any release [[bin]].
    if (rel.starts_with("packages/") || rel.starts_with("plugins/")) && rel.contains("/tests/") {
        return true;
    }
    false
}

pub(super) fn is_workspace_manifest_path(rel: &str) -> bool {
    rel == "Cargo.toml" || rel == "Cargo.lock" || rel.starts_with(".cargo/") || rel == "VERSION"
}

/// Non-crate assets (under `lib/`, `frontend/`, or `static/`) embedded directly
/// into Rust binaries via `include_str!` / `include_bytes!`. Any change here
/// must invalidate the exact consuming workspace crates so `make ship` never
/// emits a false `NoOp` or `FrontendOnly`.
pub(super) fn compiled_in_lib_crates(rel: &str) -> &'static [&'static str] {
    if rel.starts_with("lib/model_info/data/") {
        &["tofu-front-host"]
    } else if rel == "lib/model_info/media_model_facts.json" {
        &["tofu-media-studio", "tofu-model-routing"]
    } else if rel.starts_with("lib/model_info/") {
        &["tofu-front-host", "tofu-media-studio", "tofu-model-routing"]
    } else if rel.starts_with("lib/motion_video/") {
        &["tofu-media-studio"]
    } else if rel == "frontend/src/i18n/languages.json" {
        &["tofu-contracts"]
    } else if rel == "frontend/src/application-shell/trading-replays.html"
        || rel == "static/icons/tofu-welcome.svg"
        || rel == "static/icons/tofu.ico"
    {
        &["tofu-front-host"]
    } else {
        &[]
    }
}

pub(crate) fn compute_ship_plan(
    graph: &WorkspaceGraph,
    changed_files: &[String],
    live: &LiveSnapshot,
    force_full: bool,
    force_frontend_only: bool,
    skip_frontend: bool,
) -> ShipPlan {
    let mut build = BuildSelection::default();
    let mut reasons = Vec::new();

    if force_frontend_only {
        build.frontend = !skip_frontend;
        reasons.push("explicit --frontend-only".into());
        return ShipPlan {
            mode: ShipMode::FrontendOnly,
            build,
            changed_files: changed_files.to_vec(),
            reasons,
            activate_manager: false,
        };
    }

    let has_reusable_slot = live.release_slot_sha.is_some()
        && live.has_slot_server
        && live.has_slot_engine
        && live.has_slot_sql_authority;
    let slot_matches_live = live.server_up
        && live.running_binary_sha.is_some()
        && live.running_binary_sha == live.release_slot_sha;

    if force_full {
        build = BuildSelection {
            frontend: !skip_frontend,
            server: true,
            engine: true,
            sql_authority: true,
            tofu_db: true,
            manager: true,
        };
        reasons.push("explicit --full build requested".into());
    } else if !has_reusable_slot || live.running_revision.is_none() {
        build = BuildSelection {
            frontend: !skip_frontend,
            server: true,
            engine: true,
            sql_authority: true,
            tofu_db: true,
            manager: true,
        };
        reasons.push(
            "no complete published release slot with a known source revision to reuse".into(),
        );
    } else {
        let mut touched_crates = BTreeSet::new();
        for rel in changed_files {
            if is_workspace_manifest_path(rel) {
                build.server = true;
                build.engine = true;
                build.sql_authority = true;
                build.tofu_db = true;
                build.manager = true;
                reasons.push(format!(
                    "workspace root change '{rel}' -> rebuild all 5 runtime binaries"
                ));
                continue;
            }
            if is_frontend_path(rel) && !skip_frontend {
                build.frontend = true;
            }
            if rel.starts_with("contracts/") {
                touched_crates.insert("tofu-contracts".to_owned());
                continue;
            }
            if is_doc_or_integration_test_only(rel) {
                continue;
            }
            let embedded_consumers = compiled_in_lib_crates(rel);
            if !embedded_consumers.is_empty() {
                for consumer in embedded_consumers {
                    touched_crates.insert((*consumer).to_owned());
                }
                continue;
            }
            if let Some(owner) = graph.owner_of(rel) {
                touched_crates.insert(owner.name.clone());
            }
        }

        for crate_name in &touched_crates {
            let mut affected = graph.dependents_of(crate_name, true);
            affected.insert(crate_name.clone());
            for (role, runtime_crate, _) in RUNTIME_CRATES {
                if affected.contains(runtime_crate) {
                    match role {
                        "server" => build.server = true,
                        "engine" => build.engine = true,
                        "sql_authority" => build.sql_authority = true,
                        "tofu_db" => build.tofu_db = true,
                        "manager" => build.manager = true,
                        _ => {}
                    }
                }
            }
        }
        if build.server && !build.engine {
            build.engine = true;
            reasons.push(
                "tofu-server embeds tofu-engine via argv[0] multicall -> refresh engine hardlink at zero extra build cost"
                    .into(),
            );
        }
        if !touched_crates.is_empty() {
            reasons.push(format!(
                "changed crates [{}] -> Cargo graph requires [{}]",
                touched_crates.into_iter().collect::<Vec<_>>().join(", "),
                build.built_roles().join(", ")
            ));
        }

        if !skip_frontend {
            if !live.frontend_bundle_present {
                build.frontend = true;
                reasons.push("static/vite bundle missing on disk -> build frontend".into());
            } else if let Some(expected) = live.release_slot_frontend_manifest_sha.as_deref() {
                if live.disk_frontend_manifest_sha.as_deref() != Some(expected) {
                    build.frontend = true;
                    let observed = live
                        .disk_frontend_manifest_sha
                        .as_deref()
                        .map_or("unreadable/missing", short_hash);
                    reasons.push(format!(
                        "static/vite manifest ({observed}) differs from release slot receipt ({}) -> rebuild frontend",
                        short_hash(expected),
                    ));
                }
            } else if (build.any_rust() || !slot_matches_live)
                && !live.release_slot_verified
                && live.disk_frontend_manifest_sha.is_none()
            {
                build.frontend = true;
                reasons.push(
                    "unverified release slot and unreadable/missing static/vite manifest -> rebuild frontend"
                        .into(),
                );
            }
        }
        if !live.has_slot_manager && build.any_rust() {
            build.manager = true;
            reasons.push("no published manager-current slot -> build manager".into());
        }
        if !live.has_tofu_db && build.any_rust() && !build.tofu_db {
            build.tofu_db = true;
            reasons.push("target/release/tofu-db missing on disk -> build tofu_db".into());
        }
    }

    let manager_sha_drifted = match (&live.manager_running_sha, &live.manager_published_sha) {
        (Some(running), Some(pub_sha)) => running != pub_sha,
        (Some(_), None) => true,
        _ => false,
    };
    let manager_path_drifted = live.has_slot_manager
        && (live.manager_published == Some(false)
            || matches!(
                live.manager_identity.as_deref(),
                Some("path-replaced" | "path-missing")
            ));
    let manager_drifted = manager_sha_drifted || manager_path_drifted;

    if build.any_rust() && manager_drifted && !build.manager {
        if manager_sha_drifted || !live.has_slot_manager {
            // Ensure manager-current is aligned with the running manager before confirming a Rust release.
            build.manager = true;
            reasons.push(
                "running tofu-manager differs from manager-current -> publish & activate manager"
                    .into(),
            );
        } else {
            reasons.push(
                "running tofu-manager is not executing the live published manager-current inode -> activate manager"
                    .into(),
            );
        }
    }

    let mode = if build.all_rust() {
        ShipMode::Full
    } else if build.any_rust() {
        ShipMode::Incremental
    } else if !slot_matches_live {
        // Live server is down or serving a different binary than current slot ->
        // ALWAYS republish/restart through Incremental (never ReverifyOnly, which
        // runs in place without restarting or confirming live binary digests).
        build.server = !live.has_slot_server;
        if build.server {
            build.engine = true;
        }
        reasons
            .push("live server does not match current release slot -> republish & restart".into());
        ShipMode::Incremental
    } else if build.frontend {
        if reasons.is_empty() {
            reasons.push("only frontend files changed -> zero-downtime frontend refresh".into());
        }
        ShipMode::FrontendOnly
    } else if !live.release_slot_verified || live.live_frontend_degraded || !live.live_frontend_ok {
        reasons.push(
            "binaries already match HEAD; reverifying receipt & live frontend in place".into(),
        );
        ShipMode::ReverifyOnly
    } else if manager_drifted && live.has_slot_manager {
        reasons.push(if manager_path_drifted && !manager_sha_drifted {
            "running tofu-manager is not executing the live published manager-current inode -> activate manager"
                .into()
        } else {
            "running tofu-manager differs from manager-current -> activate manager".into()
        });
        ShipMode::Incremental
    } else {
        reasons.push(
            "live server, binaries, frontend, and deploy receipt are already up to date".into(),
        );
        ShipMode::NoOp
    };

    let activate_manager = build.manager || manager_drifted;

    ShipPlan {
        mode,
        build,
        changed_files: changed_files.to_vec(),
        reasons,
        activate_manager,
    }
}
