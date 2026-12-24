//! Single declarative registry of external coding CLI runtimes supported by ToFu.
//!
//! All external CLI adapters (`AcpRuntime`, `CodexRuntime`, `ClaudeRuntime`) and
//! every ToFu caller (interactive chat, Leads, Delegated Workers, Agent Swarms,
//! `resource_brief`, and Resource Hub) resolve `(driver, subscription)` pairs,
//! executable locations, launch arguments, and capabilities from this single
//! authority instead of duplicating hardcoded match tables.

use crate::process::resolve_cli_executable_with_extra_dirs;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Wire protocol spoken by an external CLI runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalProtocol {
    /// Industry-standard Agent Client Protocol (JSON-RPC 2.0 over stdio, v1).
    Acp,
    /// OpenAI Codex app-server JSON-RPC v2 (`codex app-server --listen stdio://`).
    CodexAppServer,
    /// Claude Code CLI NDJSON stream (`claude -p --output-format stream-json`).
    ClaudeStreamJson,
}

impl ExternalProtocol {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Acp => "acp-v1",
            Self::CodexAppServer => "codex-app-server-v2",
            Self::ClaudeStreamJson => "claude-stream-json-v1",
        }
    }
}

/// How an ACP agent expects runtime model selection during a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AcpModelSelectMethod {
    /// Inspect the `session/new` / `session/resume` response: if the agent
    /// exposed its model catalog under `configOptions`, call
    /// `session/set_config_option`; otherwise call `session/set_model`.
    Auto,
    /// Always use `session/set_model` (e.g. Antigravity `agy acp`).
    SetModel,
    /// Always use `session/set_config_option` (e.g. OpenCode `opencode acp`).
    SetConfigOption,
}

/// Static declarative descriptor for one external CLI runtime driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExternalRuntimeSpec {
    /// Canonical driver ID carried in `RuntimeBinding.driver` and
    /// `externalRuntime.runtime`.
    pub driver: &'static str,
    /// Canonical subscription / vendor ID carried in `externalRuntime.subscription`.
    pub subscription: &'static str,
    /// Accepted alias subscription names (e.g. `"openai"` -> `"codex"`).
    pub subscription_aliases: &'static [&'static str],
    /// Human-readable label for UI, Resource Hub, and safe error envelopes.
    pub display_name: &'static str,
    /// Brand icon identifier shared with frontend `brandIconHtml`.
    pub brand: &'static str,
    /// Wire protocol driver implementation.
    pub protocol: ExternalProtocol,
    /// Default CLI binary name searched on `PATH` and standard user bin dirs.
    /// Empty for [`CUSTOM_ACP_DRIVER`], which requires `binding.executable`.
    pub executable: &'static str,
    /// Default launch arguments when `protocol == ExternalProtocol::Acp`.
    pub acp_args: &'static [&'static str],
    /// Model-selection RPC strategy when `protocol == ExternalProtocol::Acp`.
    pub acp_model_select: AcpModelSelectMethod,
    /// Additional user `$HOME`-relative bin directories for locating the binary.
    pub extra_home_bins: &'static [&'static str],
    /// Typed `missing_cli` issue identifier returned by `probe()`.
    pub missing_cli_issue: &'static str,
    /// Descriptive metadata: the vendor CLI exposes some CLI-only allowance or
    /// personal quota (e.g. Antigravity personal weekly quota, Command Code $1
    /// Go CLI allowance, Kiro Free, Copilot Free, Gemini CLI). This NEVER makes
    /// any model free: only an explicit per-model `free` marker from the
    /// authoritative vendor catalog (OpenCode) counts as free supply.
    pub has_free_or_cli_quota: bool,
    /// True when execution requires a ToFu-side verified local CLI account row
    /// in `model_routing` (currently Antigravity personal CLI).
    pub requires_verified_account: bool,
    /// True when the driver can safely execute read-only workers under
    /// `approval_mode = "deny"` / sandbox confinement.
    pub supports_read_only_worker: bool,
    /// Optional fallback model ID when a worker invokes this CLI without an
    /// explicit model or cached catalog (empty means defer to CLI default).
    pub default_worker_model: &'static str,
    /// Copyable official install command shown in Settings when the binary is
    /// not installed (empty when the vendor uses a dedicated installer or portal).
    pub install_command: &'static str,
    /// Official vendor documentation URL for CLI installation and authentication.
    pub docs_url: &'static str,
}

pub const CUSTOM_ACP_DRIVER: &str = "acp_custom";

/// True only when the vendor CLI provides an authoritative per-model `free`
/// marker (OpenCode). Installation, health, or an existing vendor CLI quota
/// never classifies another CLI's models as free.
pub fn driver_has_authoritative_free_models(driver: &str) -> bool {
    driver.trim().eq_ignore_ascii_case("opencode_acp")
}

impl ExternalRuntimeSpec {
    /// True only for OpenCode, whose vendor catalog carries per-model `free`
    /// evidence. All other CLIs are independent non-free authorized paths.
    pub fn has_authoritative_free_models(&self) -> bool {
        driver_has_authoritative_free_models(self.driver)
    }
}

const BUILTIN_SPECS: &[ExternalRuntimeSpec] = &[
    ExternalRuntimeSpec {
        driver: "acp",
        subscription: "antigravity",
        subscription_aliases: &["agy", "google_antigravity"],
        display_name: "Antigravity (CLI)",
        brand: "antigravity",
        protocol: ExternalProtocol::Acp,
        executable: "agy",
        acp_args: &["acp", "--sandbox"],
        acp_model_select: AcpModelSelectMethod::SetModel,
        extra_home_bins: &[".antigravity/bin"],
        missing_cli_issue: "antigravity_cli_missing",
        has_free_or_cli_quota: true,
        requires_verified_account: true,
        supports_read_only_worker: true,
        default_worker_model: "",
        install_command: "",
        docs_url: "https://antigravity.google",
    },
    ExternalRuntimeSpec {
        driver: "opencode_acp",
        subscription: "opencode",
        subscription_aliases: &["opencode_go"],
        display_name: "OpenCode (CLI)",
        brand: "opencode",
        protocol: ExternalProtocol::Acp,
        executable: "opencode",
        acp_args: &["acp"],
        acp_model_select: AcpModelSelectMethod::SetConfigOption,
        extra_home_bins: &[".opencode/bin"],
        missing_cli_issue: "opencode_cli_missing",
        has_free_or_cli_quota: true,
        requires_verified_account: false,
        supports_read_only_worker: true,
        default_worker_model: "",
        install_command: "curl -fsSL https://opencode.ai/install | bash",
        docs_url: "https://opencode.ai/docs",
    },
    ExternalRuntimeSpec {
        driver: "codex_app_server",
        subscription: "codex",
        subscription_aliases: &["openai"],
        display_name: "Codex (CLI)",
        brand: "openai",
        protocol: ExternalProtocol::CodexAppServer,
        executable: "codex",
        acp_args: &[],
        acp_model_select: AcpModelSelectMethod::Auto,
        extra_home_bins: &[],
        missing_cli_issue: "codex_cli_missing",
        has_free_or_cli_quota: false,
        requires_verified_account: false,
        supports_read_only_worker: true,
        default_worker_model: "gpt-5.3-codex",
        install_command: "npm i -g @openai/codex",
        docs_url: "https://developers.openai.com/codex/cli",
    },
    ExternalRuntimeSpec {
        driver: "claude_code",
        subscription: "claude",
        subscription_aliases: &["anthropic"],
        display_name: "Claude Code (CLI)",
        brand: "claude",
        protocol: ExternalProtocol::ClaudeStreamJson,
        executable: "claude",
        acp_args: &[],
        acp_model_select: AcpModelSelectMethod::Auto,
        extra_home_bins: &[".claude/local"],
        missing_cli_issue: "claude_cli_missing",
        has_free_or_cli_quota: false,
        requires_verified_account: false,
        supports_read_only_worker: true,
        default_worker_model: "claude-sonnet-4-6",
        install_command: "npm i -g @anthropic-ai/claude-code",
        docs_url: "https://docs.anthropic.com/en/docs/claude-code/overview",
    },
    ExternalRuntimeSpec {
        driver: "command_code_acp",
        subscription: "command_code",
        subscription_aliases: &["command-code", "cmd"],
        display_name: "Command Code (CLI)",
        brand: "commandcode",
        protocol: ExternalProtocol::Acp,
        executable: "cmd",
        acp_args: &["acp"],
        acp_model_select: AcpModelSelectMethod::Auto,
        extra_home_bins: &[".command-code/bin"],
        missing_cli_issue: "command_code_cli_missing",
        has_free_or_cli_quota: true,
        requires_verified_account: false,
        supports_read_only_worker: true,
        default_worker_model: "",
        install_command: "npm i -g @commandcode/cli",
        docs_url: "https://commandcode.ai/docs/reference/cli/models",
    },
    ExternalRuntimeSpec {
        driver: "qwen_acp",
        subscription: "qwen",
        subscription_aliases: &["qwen-code", "qwen_code"],
        display_name: "Qwen Code (CLI)",
        brand: "qwen",
        protocol: ExternalProtocol::Acp,
        executable: "qwen",
        acp_args: &["--acp"],
        acp_model_select: AcpModelSelectMethod::Auto,
        extra_home_bins: &[],
        missing_cli_issue: "qwen_cli_missing",
        has_free_or_cli_quota: false,
        requires_verified_account: false,
        supports_read_only_worker: true,
        default_worker_model: "",
        install_command: "npm i -g @qwen-code/qwen-code",
        docs_url: "https://github.com/QwenLM/qwen-code",
    },
    ExternalRuntimeSpec {
        driver: "kiro_acp",
        subscription: "kiro",
        subscription_aliases: &["kiro-cli", "kiro_cli"],
        display_name: "Kiro (CLI)",
        brand: "kiro",
        protocol: ExternalProtocol::Acp,
        executable: "kiro-cli",
        acp_args: &["acp"],
        acp_model_select: AcpModelSelectMethod::Auto,
        extra_home_bins: &[".kiro/bin"],
        missing_cli_issue: "kiro_cli_missing",
        has_free_or_cli_quota: true,
        requires_verified_account: false,
        supports_read_only_worker: true,
        default_worker_model: "",
        install_command: "",
        docs_url: "https://kiro.dev/docs/cli/",
    },
    ExternalRuntimeSpec {
        driver: "copilot_acp",
        subscription: "copilot",
        subscription_aliases: &["github-copilot", "github_copilot"],
        display_name: "GitHub Copilot (CLI)",
        brand: "github",
        protocol: ExternalProtocol::Acp,
        executable: "copilot",
        acp_args: &["--acp", "--stdio"],
        acp_model_select: AcpModelSelectMethod::Auto,
        extra_home_bins: &[],
        missing_cli_issue: "copilot_cli_missing",
        has_free_or_cli_quota: true,
        requires_verified_account: false,
        supports_read_only_worker: true,
        default_worker_model: "",
        install_command: "npm i -g @github/copilot",
        docs_url: "https://docs.github.com/en/copilot/how-tos/use-copilot-agents/use-copilot-cli",
    },
    ExternalRuntimeSpec {
        driver: "gemini_acp",
        subscription: "gemini",
        subscription_aliases: &["gemini-cli", "gemini_cli"],
        display_name: "Gemini CLI",
        brand: "google",
        protocol: ExternalProtocol::Acp,
        executable: "gemini",
        acp_args: &["--acp"],
        acp_model_select: AcpModelSelectMethod::Auto,
        extra_home_bins: &[],
        missing_cli_issue: "gemini_cli_missing",
        has_free_or_cli_quota: true,
        requires_verified_account: false,
        supports_read_only_worker: true,
        default_worker_model: "",
        install_command: "npm i -g @google/gemini-cli",
        docs_url: "https://github.com/google-gemini/gemini-cli",
    },
    ExternalRuntimeSpec {
        driver: CUSTOM_ACP_DRIVER,
        subscription: "custom_acp",
        subscription_aliases: &["custom"],
        display_name: "Custom ACP (CLI)",
        brand: "acp",
        protocol: ExternalProtocol::Acp,
        executable: "",
        acp_args: &["acp"],
        acp_model_select: AcpModelSelectMethod::Auto,
        extra_home_bins: &[],
        missing_cli_issue: "custom_acp_cli_missing",
        has_free_or_cli_quota: false,
        requires_verified_account: false,
        supports_read_only_worker: true,
        default_worker_model: "",
        install_command: "",
        docs_url: "https://agentclientprotocol.com",
    },
];

/// Snapshot of a CLI runtime discovered on the host via fast filesystem lookup
/// (zero subprocess spawning).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledCliInfo {
    pub driver: String,
    pub subscription: String,
    pub display_name: String,
    pub protocol: ExternalProtocol,
    pub executable_name: String,
    pub executable_path: PathBuf,
    pub has_free_or_cli_quota: bool,
    pub requires_verified_account: bool,
}

/// Return every registered external runtime specification.
pub fn all_specs() -> &'static [ExternalRuntimeSpec] {
    BUILTIN_SPECS
}

/// Look up an external runtime specification by its canonical `driver` ID.
pub fn find_spec_by_driver(driver: &str) -> Option<&'static ExternalRuntimeSpec> {
    let trimmed = driver.trim();
    BUILTIN_SPECS.iter().find(|spec| spec.driver == trimmed)
}

/// Look up an external runtime specification by canonical `subscription` or alias.
pub fn find_spec_by_subscription(subscription: &str) -> Option<&'static ExternalRuntimeSpec> {
    let lower = subscription.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    BUILTIN_SPECS.iter().find(|spec| {
        spec.subscription == lower
            || spec
                .subscription_aliases
                .iter()
                .any(|alias| *alias == lower)
    })
}

/// Validate a `(driver, optional subscription)` selection pair against the
/// registry. When `subscription` is `None` (or empty), the canonical
/// subscription for `driver` is implied; when `Some`, it must match the
/// driver's canonical subscription or one of its declared aliases.
pub fn resolve_pair(
    driver: &str,
    subscription: Option<&str>,
) -> Option<&'static ExternalRuntimeSpec> {
    let spec = find_spec_by_driver(driver)?;
    match subscription.map(str::trim).filter(|s| !s.is_empty()) {
        None => Some(spec),
        Some(sub) => {
            let lower = sub.to_ascii_lowercase();
            if spec.subscription == lower
                || spec
                    .subscription_aliases
                    .iter()
                    .any(|alias| *alias == lower)
            {
                Some(spec)
            } else {
                None
            }
        }
    }
}

/// True when `driver` is served by [`crate::acp::AcpRuntime`].
pub fn is_acp_driver(driver: &str) -> bool {
    find_spec_by_driver(driver).is_some_and(|spec| spec.protocol == ExternalProtocol::Acp)
}

/// Locate the CLI binary for `spec` using `explicit` override or `environment`
/// (`PATH` + standard toolchain/user bin dirs + `spec.extra_home_bins`).
pub fn find_cli_executable_in_env(
    spec: &ExternalRuntimeSpec,
    explicit: &str,
    environment: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    if explicit.trim().is_empty() && spec.executable.is_empty() {
        return None;
    }
    resolve_cli_executable_with_extra_dirs(
        explicit,
        spec.executable,
        environment,
        spec.extra_home_bins,
    )
}

/// Locate the CLI binary for `spec` in the current process environment.
pub fn find_cli_executable(spec: &ExternalRuntimeSpec) -> Option<PathBuf> {
    let env: BTreeMap<String, String> = std::env::vars().collect();
    find_cli_executable_in_env(spec, "", &env)
}

/// Discover all registered external CLIs currently installed on the host using
/// the supplied environment map (fast `stat`-only lookup; never spawns CLIs).
pub fn discover_installed_clis_in_env(
    environment: &BTreeMap<String, String>,
) -> Vec<InstalledCliInfo> {
    let mut out = Vec::new();
    for spec in BUILTIN_SPECS {
        if spec.executable.is_empty() {
            continue;
        }
        if let Some(path) = find_cli_executable_in_env(spec, "", environment) {
            out.push(InstalledCliInfo {
                driver: spec.driver.to_owned(),
                subscription: spec.subscription.to_owned(),
                display_name: spec.display_name.to_owned(),
                protocol: spec.protocol,
                executable_name: spec.executable.to_owned(),
                executable_path: path,
                has_free_or_cli_quota: spec.has_free_or_cli_quota,
                requires_verified_account: spec.requires_verified_account,
            });
        }
    }
    out
}

/// Discover all registered external CLIs currently installed on this host.
pub fn discover_installed_clis() -> Vec<InstalledCliInfo> {
    let env: BTreeMap<String, String> = std::env::vars().collect();
    discover_installed_clis_in_env(&env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_all_registered_drivers_and_rejects_mismatched_pairs() {
        assert_eq!(
            resolve_pair("acp", Some("antigravity")).map(|s| s.executable),
            Some("agy")
        );
        assert_eq!(
            resolve_pair("opencode_acp", Some("opencode")).map(|s| s.executable),
            Some("opencode")
        );
        assert_eq!(
            resolve_pair("codex_app_server", Some("openai")).map(|s| s.subscription),
            Some("codex")
        );
        assert_eq!(
            resolve_pair("codex_app_server", None).map(|s| s.subscription),
            Some("codex")
        );
        assert_eq!(
            resolve_pair("claude_code", Some("anthropic")).map(|s| s.subscription),
            Some("claude")
        );
        assert_eq!(
            resolve_pair("command_code_acp", Some("command-code")).map(|s| s.executable),
            Some("cmd")
        );
        assert_eq!(
            resolve_pair("qwen_acp", Some("qwen_code")).map(|s| s.acp_args),
            Some(&["--acp"][..])
        );
        assert_eq!(
            resolve_pair("kiro_acp", Some("kiro")).map(|s| s.executable),
            Some("kiro-cli")
        );
        assert_eq!(
            resolve_pair("copilot_acp", Some("github_copilot")).map(|s| s.acp_args),
            Some(&["--acp", "--stdio"][..])
        );
        assert_eq!(
            resolve_pair("gemini_acp", Some("gemini-cli")).map(|s| s.executable),
            Some("gemini")
        );
        assert_eq!(
            resolve_pair("acp_custom", Some("custom_acp")).map(|s| s.protocol),
            Some(ExternalProtocol::Acp)
        );

        // Cross-vendor mismatches fail closed.
        assert_eq!(resolve_pair("acp", Some("opencode")), None);
        assert_eq!(resolve_pair("opencode_acp", Some("antigravity")), None);
        assert_eq!(resolve_pair("command_code_acp", Some("codex")), None);
        assert_eq!(resolve_pair("unknown_driver", None), None);
    }

    #[test]
    fn every_spec_has_unique_driver_and_subscription() {
        let mut drivers = std::collections::BTreeSet::new();
        let mut subs = std::collections::BTreeSet::new();
        for spec in all_specs() {
            assert!(
                drivers.insert(spec.driver),
                "duplicate driver {}",
                spec.driver
            );
            assert!(
                subs.insert(spec.subscription),
                "duplicate subscription {}",
                spec.subscription
            );
            assert!(!spec.display_name.is_empty());
            assert!(!spec.missing_cli_issue.is_empty());
        }
    }

    #[test]
    fn only_opencode_has_authoritative_free_models() {
        for spec in all_specs() {
            assert_eq!(
                spec.has_authoritative_free_models(),
                spec.driver == "opencode_acp",
                "unexpected free authority for {}",
                spec.driver
            );
        }
        assert!(driver_has_authoritative_free_models("opencode_acp"));
        assert!(!driver_has_authoritative_free_models("acp"));
        assert!(!driver_has_authoritative_free_models("command_code_acp"));
        assert!(!driver_has_authoritative_free_models("gemini_acp"));
    }

    #[cfg(unix)]
    #[test]
    fn discover_installed_clis_in_env_detects_extra_home_bins_without_spawning() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let local_bin = dir.path().join(".local/bin");
        let kiro_bin = dir.path().join(".kiro/bin");
        std::fs::create_dir_all(&local_bin).unwrap();
        std::fs::create_dir_all(&kiro_bin).unwrap();

        for path in [
            local_bin.join("cmd"),
            local_bin.join("qwen"),
            kiro_bin.join("kiro-cli"),
        ] {
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let env = BTreeMap::from([
            ("HOME".to_owned(), dir.path().to_string_lossy().into_owned()),
            ("PATH".to_owned(), String::new()),
        ]);
        let found = discover_installed_clis_in_env(&env);
        let drivers: Vec<&str> = found.iter().map(|i| i.driver.as_str()).collect();
        assert!(drivers.contains(&"command_code_acp"), "got {drivers:?}");
        assert!(drivers.contains(&"qwen_acp"), "got {drivers:?}");
        assert!(drivers.contains(&"kiro_acp"), "got {drivers:?}");
    }
}
