//! Pin a selected owner's enabled tool declaration at the MCP transport boundary.

use super::*;

pub(super) struct ScopedRead {
    name: String,
    proof: String,
    #[cfg(feature = "native-network")]
    settings: std::path::PathBuf,
}

fn declaration<'a>(state: &'a State, name: &str) -> Option<(&'a Value, &'a Value, String)> {
    let info = state.tool_index.get(name)?;
    let identity = replay_identity(Some(info))?;
    let server = info["server_name"].as_str()?;
    let tool = info["tool_name"].as_str()?;
    let config = state.configs.get(server)?;
    if parse_namespaced_name(name)?.0 != server
        || config.get("enabled").is_some_and(|value| value != true)
        || disabled_tools(&state.configs, server).contains(tool)
        || state
            .quarantined_tools
            .get(server)
            .is_some_and(|map| map.contains_key(tool))
        || info["openai_def"]["function"]["name"] != name
    {
        return None;
    }
    let exact = json!([identity, info["openai_def"], config]);
    Some((
        info,
        config,
        sha256_hex(&pyjson::dumps(&exact, pyjson::COMPACT_SORTED)),
    ))
}

pub(super) fn require_current(
    state: &State,
    server: &str,
    tool: &str,
    read: &ScopedRead,
) -> Result<(), CallError> {
    let changed = || CallError::Invalid("The approved MCP read declaration changed".into());
    let (info, config, proof) = declaration(state, &read.name).ok_or_else(changed)?;
    if info["server_name"] != server || info["tool_name"] != tool || proof != read.proof {
        return Err(changed());
    }
    #[cfg(feature = "native-network")]
    {
        tofu_core_utils::mcp_settings::McpSettingsFile::open(&read.settings)
            .and_then(|file| file.confirm(server, config))
            .map_err(|_| changed())?;
    }
    #[cfg(not(feature = "native-network"))]
    let _ = config;
    Ok(())
}

#[cfg(feature = "native-network")]
impl Bridge {
    pub(crate) fn automation_read_catalog(&self, servers: &[&str]) -> Value {
        let state = self.lock();
        let rows: Vec<_> = state
            .tool_index
            .keys()
            .filter_map(|name| {
                let (info, _, proof) = declaration(&state, name)?;
                let server = info["server_name"].as_str()?;
                servers.contains(&server).then(|| {
                    json!({
                        "server":server,"definition":info["openai_def"],"proof":proof,
                    })
                })
            })
            .collect();
        json!(rows)
    }

    pub(crate) async fn automation_read(
        &self,
        name: &str,
        proof: &str,
        arguments: Value,
        settings: &std::path::Path,
        cancel: CancellationToken,
    ) -> Result<CallOutput, CallError> {
        if proof.len() != 64 || !arguments.is_object() {
            return Err(CallError::Invalid(
                "Invalid automation MCP read arguments".into(),
            ));
        }
        let read = ScopedRead {
            name: name.into(),
            proof: proof.into(),
            settings: settings.to_owned(),
        };
        self.call_tool_authorized(
            name,
            arguments,
            CallOptions {
                cancel: Some(cancel),
                retry_on_disconnect: Some(false),
                ..Default::default()
            },
            Some(&read),
        )
        .await
    }
}

#[cfg(all(test, feature = "native-network"))]
mod tests {
    use super::*;

    #[test]
    fn an_enabled_automation_read_binds_the_exact_schema_and_saved_configuration() {
        let root = std::env::temp_dir().join(format!(
            "tofu-automation-mcp-{:016x}",
            getrandom::u64().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        let settings = root.join("7.json");
        let config = json!({"enabled":true,"transport":"stdio","command":"fixture"});
        std::fs::write(&settings, json!({"docs":config}).to_string()).unwrap();
        let mut state = State::default();
        state.configs.insert("docs".into(), config);
        let name = "mcp__docs__read";
        state.tool_index.insert(name.into(), json!({
            "server_name":"docs","tool_name":"read","namespaced_name":name,
            "schema_hash":"fixture-v1","read_only_hint":true,
            "openai_def":{"type":"function","function":{"name":name,"parameters":{"type":"object"}}},
        }));
        let read = ScopedRead {
            name: name.into(),
            proof: declaration(&state, name).unwrap().2,
            settings,
        };
        assert!(require_current(&state, "docs", "read", &read).is_ok());
        assert!(require_current(&state, "other", "read", &read).is_err());
        state.tool_index.get_mut(name).unwrap()["openai_def"]["function"]["parameters"]
            ["description"] = json!("changed");
        assert!(require_current(&state, "docs", "read", &read).is_err());
        state.tool_index.get_mut(name).unwrap()["openai_def"]["function"]["parameters"] =
            json!({"type":"object"});
        assert!(require_current(&state, "docs", "read", &read).is_ok());
        std::fs::write(
            &read.settings,
            json!({"docs":{"enabled":false}}).to_string(),
        )
        .unwrap();
        assert!(require_current(&state, "docs", "read", &read).is_err());
        state.tool_index.get_mut(name).unwrap()["read_only_hint"] = json!(false);
        assert!(declaration(&state, name).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }
}
