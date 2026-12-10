#![forbid(unsafe_code)]
//! Single-target `ScopedDirective` gateway for the `L0` Global Router.
//!
//! Responsibility: the only legal primitive for `L0` to hand work down to a
//! project is one exact-path [`ScopedDirective`]. This module physically
//! rejects wildcard/multi-project fan-out, reserved system workspaces, legacy
//! relay-loop headers inside the objective, and over-long chat transcripts.
//!
//! Entry points: [`build_validated_scoped_directive`],
//! [`mark_directive_revoked`], [`guard_legacy_broadcast_disabled`],
//! [`normalize_exact_project_path`].
//!
//! Invariants: deterministic ids (SHA-256 over explicit identity), no clock
//! reads (every timestamp is an explicit `now_ms`), no broadcast and no
//! `include_workers` injection any more.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MAX_CLEAN_OBJECTIVE_CHARS: usize = 4_000;
pub const MAX_CONSTRAINTS_COUNT: usize = 32;

const FORBIDDEN_LOOP_MARKERS: [&str; 4] = [
    "[ROUTER_EVIDENCE",
    "[PROJECT_NOTICE",
    "[PEER_INBOX",
    "[SWARM_INBOX",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopedDirective {
    pub directive_id: String,
    pub owner_id: i64,
    pub source_router_conv_id: String,
    pub source_turn_id: String,
    pub target_project_path: String,
    pub clean_objective: String,
    pub constraints: Vec<String>,
    pub origin_kind: DirectiveOriginKind,
    pub created_at_ms: i64,
    pub revoked_at_ms: Option<i64>,
    pub revoke_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DirectiveOriginKind {
    GlobalRouterTriage,
    DirectProjectChat,
    OptimisticMemoRework { memo_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EmitDirectiveInput {
    pub owner_id: i64,
    pub source_router_conv_id: String,
    pub source_turn_id: String,
    pub target_project_path: String,
    pub clean_objective: String,
    #[serde(default)]
    pub constraints: Vec<String>,
    pub origin_kind: DirectiveOriginKind,
    pub now_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum RouterTurnReceipt {
    ZeroFanoutReply {
        source_turn_id: String,
        untouched_project_count: usize,
    },
    UnicastDirectiveEmitted {
        directive_id: String,
        target_project_path: String,
        untouched_project_count: usize,
        created_at_ms: i64,
    },
    DirectiveRevoked {
        directive_id: String,
        target_project_path: String,
        revoked_at_ms: i64,
    },
}

pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn normalize_exact_project_path(raw: &str) -> Result<String, String> {
    let replaced = raw.trim().replace('\\', "/");
    if replaced.is_empty() {
        return Err("target_project_path cannot be empty".into());
    }
    let lowered = replaced.to_ascii_lowercase();
    if lowered == "*" || lowered == "all" || lowered == "." || lowered == ".." {
        return Err(format!(
            "Broadcast or wildcard target '{raw}' is permanently disabled; specify one exact project path"
        ));
    }
    if replaced.contains('\0') || replaced.contains('*') || replaced.contains('?') {
        return Err(format!(
            "Invalid wildcard characters in target_project_path: '{raw}'"
        ));
    }
    if replaced.split('/').any(|seg| seg == "..") {
        return Err(format!("Path traversal '..' is forbidden in '{raw}'"));
    }
    // Canonicalize duplicate slashes and `.` segments so every spelling of
    // one project (`/a//b`, `/a/./b`, `/a/b/`) maps to a single identity —
    // otherwise the same project mints distinct decision/directive ids
    // and the single-card dedup can be bypassed by respelling the path.
    let leading_slash = replaced.starts_with('/');
    let segments: Vec<&str> = replaced
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect();
    if segments.is_empty() {
        return Ok("/".to_owned());
    }
    let joined = segments.join("/");
    if leading_slash {
        Ok(format!("/{joined}"))
    } else {
        Ok(joined)
    }
}

pub fn compute_directive_id(
    owner_id: i64,
    source_turn_id: &str,
    target_project_path: &str,
    origin_kind: &DirectiveOriginKind,
) -> String {
    let origin_tag = match origin_kind {
        DirectiveOriginKind::GlobalRouterTriage => "triage".to_owned(),
        DirectiveOriginKind::DirectProjectChat => "direct".to_owned(),
        DirectiveOriginKind::OptimisticMemoRework { memo_id } => format!("rework:{memo_id}"),
    };
    let digest = sha256_hex(&format!(
        "{owner_id}:{source_turn_id}:{target_project_path}:{origin_tag}"
    ));
    format!("dir:{}", &digest[..32])
}

pub fn build_validated_scoped_directive(
    input: EmitDirectiveInput,
    bound_project_paths: &BTreeSet<String>,
    reserved_system_paths: &BTreeSet<String>,
) -> Result<(ScopedDirective, RouterTurnReceipt), String> {
    if input.source_turn_id.trim().is_empty() {
        return Err("source_turn_id cannot be empty".into());
    }
    let target = normalize_exact_project_path(&input.target_project_path)?;
    if reserved_system_paths.contains(&target) {
        return Err(format!(
            "Reserved system workspace '{target}' cannot receive project directives"
        ));
    }
    if !bound_project_paths.contains(&target) {
        return Err(format!(
            "Target project '{target}' is not registered under owner {}",
            input.owner_id
        ));
    }

    let objective = input.clean_objective.trim().to_owned();
    let char_count = objective.chars().count();
    if char_count == 0 || char_count > MAX_CLEAN_OBJECTIVE_CHARS {
        return Err(format!(
            "clean_objective must contain 1..={MAX_CLEAN_OBJECTIVE_CHARS} chars, got {char_count}"
        ));
    }
    for marker in FORBIDDEN_LOOP_MARKERS {
        if objective.contains(marker) {
            return Err(format!(
                "clean_objective contains forbidden relay loop header '{marker}'"
            ));
        }
    }
    if input.constraints.len() > MAX_CONSTRAINTS_COUNT {
        return Err(format!(
            "constraints count {} exceeds max {MAX_CONSTRAINTS_COUNT}",
            input.constraints.len()
        ));
    }

    let clean_constraints: Vec<String> = input
        .constraints
        .into_iter()
        .map(|c| c.trim().to_owned())
        .filter(|c| !c.is_empty())
        .collect();

    let directive_id = compute_directive_id(
        input.owner_id,
        input.source_turn_id.trim(),
        &target,
        &input.origin_kind,
    );

    let untouched = bound_project_paths.len().saturating_sub(1);
    let directive = ScopedDirective {
        directive_id: directive_id.clone(),
        owner_id: input.owner_id,
        source_router_conv_id: input.source_router_conv_id,
        source_turn_id: input.source_turn_id.trim().to_owned(),
        target_project_path: target.clone(),
        clean_objective: objective,
        constraints: clean_constraints,
        origin_kind: input.origin_kind,
        created_at_ms: input.now_ms,
        revoked_at_ms: None,
        revoke_reason: None,
    };
    let receipt = RouterTurnReceipt::UnicastDirectiveEmitted {
        directive_id,
        target_project_path: target,
        untouched_project_count: untouched,
        created_at_ms: input.now_ms,
    };
    Ok((directive, receipt))
}

pub fn mark_directive_revoked(
    directive: &mut ScopedDirective,
    reason: &str,
    now_ms: i64,
) -> Result<RouterTurnReceipt, String> {
    let clean_reason = reason.trim();
    if clean_reason.is_empty() {
        return Err("revoke reason cannot be empty".into());
    }
    if directive.revoked_at_ms.is_none() {
        directive.revoked_at_ms = Some(now_ms);
        directive.revoke_reason = Some(clean_reason.to_owned());
    }
    Ok(RouterTurnReceipt::DirectiveRevoked {
        directive_id: directive.directive_id.clone(),
        target_project_path: directive.target_project_path.clone(),
        revoked_at_ms: directive.revoked_at_ms.unwrap_or(now_ms),
    })
}

/// 拦截任何旧式广播调用的硬卫兵函数（挂载在旧 broadcast RPC 入口处直接拒绝群发与 Worker 注入）
pub fn guard_legacy_broadcast_disabled(
    targets: &[String],
    include_workers: bool,
) -> Result<(), String> {
    if include_workers {
        return Err(
            "Worker mailbox broadcast (include_workers=true) is permanently disabled to protect KV cache and task isolation"
                .into(),
        );
    }
    if targets.len() != 1 {
        return Err(format!(
            "Multi-project broadcast (targets len={}) is permanently disabled; emit one ScopedDirective per project",
            targets.len()
        ));
    }
    let _ = normalize_exact_project_path(&targets[0])?;
    Err("Legacy broadcast_project_message is retired; call router.directive.emit instead".into())
}
