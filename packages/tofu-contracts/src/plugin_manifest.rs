//! Declarative pure-Rust plugin manifest contract (`tofu-plugin.toml`, API v1).
//!
//! Mirrors `contracts/plugin_manifest_v1.schema.json`. Shared between
//! `tofu-cli` (`tofu plugin init/list/verify`) and `tofu-front-host` (skill and
//! plugin discovery) without Python entry points.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const PLUGIN_MANIFEST_FILENAME: &str = "tofu-plugin.toml";
pub const PLUGIN_API_VERSION_V1: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    pub plugin: PluginMetadata,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<PluginMcpSection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<PluginChannelSection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<PluginProviderSection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<PluginSkillsSection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<PluginStorageSection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<PluginUiSection>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginMetadata {
    pub id: String,
    pub name: String,
    pub version: String,
    pub api_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginMcpSection {
    pub transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginChannelSection {
    pub protocol_version: u32,
    pub adapter_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginProviderSection {
    pub provider_id: String,
    pub protocol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_type: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginSkillsSection {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginStorageSection {
    pub namespace: String,
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operations: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginUiSection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slots: Vec<PluginUiSlot>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginUiSlot {
    pub slot: String,
    pub id: String,
    pub title: String,
    pub entry: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
}

pub fn is_valid_slug(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 2 || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'.' | b'_' | b'-'))
}

pub fn is_valid_semver(value: &str) -> bool {
    let core = value.split(['-', '+']).next().unwrap_or("");
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

pub fn is_safe_relative_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return false;
    }
    if trimmed.contains('\\') {
        return false;
    }
    for segment in trimmed.split('/') {
        if segment == ".." {
            return false;
        }
    }
    true
}

impl PluginManifest {
    /// Return the effective declared capability set derived from populated
    /// sections and explicit `[plugin].capabilities`.
    pub fn effective_capabilities(&self) -> Vec<String> {
        let mut caps: BTreeSet<String> = self.plugin.capabilities.iter().cloned().collect();
        if self.mcp.is_some() {
            caps.insert("mcp".to_owned());
        }
        if self.channel.is_some() {
            caps.insert("channel".to_owned());
        }
        if self.provider.is_some() {
            caps.insert("provider".to_owned());
        }
        if self.skills.is_some() {
            caps.insert("skills".to_owned());
        }
        if self.storage.is_some() {
            caps.insert("storage".to_owned());
        }
        if self.ui.is_some() {
            caps.insert("ui".to_owned());
        }
        caps.into_iter().collect()
    }

    /// Validate all structural, security, and cross-section invariants.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if !is_valid_slug(&self.plugin.id) {
            errors.push(format!(
                "plugin.id '{}' must be 2..=64 lowercase alphanumeric/._- characters starting with a-z or 0-9",
                self.plugin.id
            ));
        }
        if self.plugin.name.trim().is_empty() || self.plugin.name.chars().count() > 120 {
            errors.push("plugin.name must be 1..=120 non-empty characters".to_owned());
        }
        if !is_valid_semver(&self.plugin.version) {
            errors.push(format!(
                "plugin.version '{}' must follow semantic versioning (MAJOR.MINOR.PATCH)",
                self.plugin.version
            ));
        }
        if self.plugin.api_version != PLUGIN_API_VERSION_V1 {
            errors.push(format!(
                "plugin.api_version must be {PLUGIN_API_VERSION_V1}, got {}",
                self.plugin.api_version
            ));
        }
        let mut seen_caps = BTreeSet::new();
        for cap in &self.plugin.capabilities {
            if !matches!(
                cap.as_str(),
                "mcp" | "channel" | "provider" | "skills" | "storage" | "ui"
            ) {
                errors.push(format!(
                    "plugin.capabilities contains unknown capability '{cap}'"
                ));
            }
            if !seen_caps.insert(cap.as_str()) {
                errors.push(format!(
                    "plugin.capabilities contains duplicate entry '{cap}'"
                ));
            }
        }
        if let Some(mcp) = &self.mcp {
            match mcp.transport.as_str() {
                "stdio" => {
                    if mcp
                        .command
                        .as_deref()
                        .map(str::trim)
                        .unwrap_or("")
                        .is_empty()
                    {
                        errors.push(
                            "mcp.command is required when mcp.transport = \"stdio\"".to_owned(),
                        );
                    }
                }
                "streamable-http" => {
                    let url = mcp.url.as_deref().map(str::trim).unwrap_or("");
                    if !(url.starts_with("http://") || url.starts_with("https://")) {
                        errors.push("mcp.url must be an http(s) URL when mcp.transport = \"streamable-http\"".to_owned());
                    }
                }
                other => {
                    errors.push(format!(
                        "mcp.transport '{other}' must be 'stdio' or 'streamable-http'"
                    ));
                }
            }
        }
        if let Some(channel) = &self.channel {
            if channel.protocol_version != 1 {
                errors.push(format!(
                    "channel.protocol_version must be 1, got {}",
                    channel.protocol_version
                ));
            }
            if !is_valid_slug(&channel.adapter_id) {
                errors.push(format!(
                    "channel.adapter_id '{}' is not a valid identifier",
                    channel.adapter_id
                ));
            }
            let has_cmd = channel
                .command
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
            let has_webhook = channel
                .webhook_path
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
            if !has_cmd && !has_webhook {
                errors.push("channel must declare either command or webhook_path".to_owned());
            }
        }
        if let Some(provider) = &self.provider {
            if !is_valid_slug(&provider.provider_id) {
                errors.push(format!(
                    "provider.provider_id '{}' is not a valid identifier",
                    provider.provider_id
                ));
            }
            if !matches!(
                provider.protocol.as_str(),
                "openai"
                    | "openai_chat"
                    | "openai_responses"
                    | "anthropic"
                    | "anthropic_messages"
                    | "local"
            ) {
                errors.push(format!(
                    "provider.protocol '{}' is not a supported native protocol",
                    provider.protocol
                ));
            }
            if let Some(auth) = provider.auth_type.as_deref() {
                if !matches!(auth, "api_key" | "bearer" | "oauth" | "none") {
                    errors.push(format!("provider.auth_type '{auth}' is unsupported"));
                }
            }
        }
        if let Some(skills) = &self.skills {
            if skills.paths.is_empty() {
                errors.push(
                    "skills.paths must list at least one relative skill directory".to_owned(),
                );
            }
            for p in &skills.paths {
                if !is_safe_relative_path(p) {
                    errors.push(format!(
                        "skills.paths entry '{p}' must be a relative path without '..'"
                    ));
                }
            }
        }
        if let Some(storage) = &self.storage {
            if !is_valid_slug(&storage.namespace) {
                errors.push(format!(
                    "storage.namespace '{}' must be a valid namespace slug",
                    storage.namespace
                ));
            }
            if storage.version == 0 {
                errors.push("storage.version must be >= 1".to_owned());
            }
            if let Some(mp) = storage.manifest_path.as_deref() {
                if !is_safe_relative_path(mp) {
                    errors.push(format!(
                        "storage.manifest_path '{mp}' must be a relative path without '..'"
                    ));
                }
            }
        }
        if let Some(ui) = &self.ui {
            let mut slot_ids = BTreeSet::new();
            for slot in &ui.slots {
                if !matches!(
                    slot.slot.as_str(),
                    "page" | "sidebar" | "settings-panel" | "toolbar"
                ) {
                    errors.push(format!(
                        "ui.slots[].slot '{}' must be one of page, sidebar, settings-panel, toolbar",
                        slot.slot
                    ));
                }
                if !is_valid_slug(&slot.id) {
                    errors.push(format!("ui.slots[].id '{}' is not a valid slug", slot.id));
                }
                if !slot_ids.insert(slot.id.as_str()) {
                    errors.push(format!("ui.slots contains duplicate id '{}'", slot.id));
                }
                if slot.title.trim().is_empty() {
                    errors.push(format!("ui.slots['{}'].title must be non-empty", slot.id));
                }
                if !is_safe_relative_path(&slot.entry) {
                    errors.push(format!(
                        "ui.slots['{}'].entry '{}' must be a relative path without '..'",
                        slot.id, slot.entry
                    ));
                }
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_manifest_passes_and_collects_capabilities() {
        let manifest = PluginManifest {
            plugin: PluginMetadata {
                id: "acme.analytics".into(),
                name: "Acme Analytics".into(),
                version: "1.0.0".into(),
                api_version: 1,
                description: Some("Analytics plugin".into()),
                author: Some("Acme".into()),
                license: Some("MIT".into()),
                homepage: None,
                capabilities: vec!["mcp".into()],
            },
            mcp: Some(PluginMcpSection {
                transport: "stdio".into(),
                command: Some("acme-mcp".into()),
                args: vec!["--serve".into()],
                url: None,
                env: BTreeMap::new(),
                tools_prefix: Some("acme".into()),
                scopes: vec!["mcp:serve".into()],
            }),
            channel: None,
            provider: None,
            skills: Some(PluginSkillsSection {
                paths: vec!["skills".into()],
            }),
            storage: Some(PluginStorageSection {
                namespace: "acme.analytics".into(),
                version: 1,
                manifest_path: Some("storage_manifest.json".into()),
                tables: vec!["events".into()],
                operations: vec!["get_row".into(), "put_row".into()],
            }),
            ui: Some(PluginUiSection {
                api_namespace: Some("acme".into()),
                slots: vec![PluginUiSlot {
                    slot: "page".into(),
                    id: "dashboard".into(),
                    title: "Analytics".into(),
                    entry: "ui/entry.js".into(),
                    icon: Some("chart".into()),
                    route: Some("/plugins/acme".into()),
                }],
            }),
        };
        assert_eq!(manifest.validate(), Ok(()));
        assert_eq!(
            manifest.effective_capabilities(),
            vec!["mcp", "skills", "storage", "ui"]
        );
    }

    #[test]
    fn rejects_path_traversal_and_bad_slugs() {
        let manifest = PluginManifest {
            plugin: PluginMetadata {
                id: "Bad/Id".into(),
                name: "".into(),
                version: "1.0".into(),
                api_version: 2,
                description: None,
                author: None,
                license: None,
                homepage: None,
                capabilities: vec!["unknown".into()],
            },
            mcp: Some(PluginMcpSection {
                transport: "stdio".into(),
                command: None,
                args: vec![],
                url: None,
                env: BTreeMap::new(),
                tools_prefix: None,
                scopes: vec![],
            }),
            channel: None,
            provider: None,
            skills: Some(PluginSkillsSection {
                paths: vec!["../escape".into()],
            }),
            storage: None,
            ui: None,
        };
        let errs = manifest.validate().expect_err("invalid manifest must fail");
        assert!(errs.len() >= 6, "expected multiple errors, got: {errs:?}");
    }
}
