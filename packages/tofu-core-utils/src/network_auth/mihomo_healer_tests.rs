use super::*;
use std::io::{BufRead, Read};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

struct MockMihomoState {
    selected: String,
    proxies_override: Option<Value>,
    rules: Value,
    configs_put: Vec<Value>,
    configs_patch: Vec<Value>,
    selections_log: Vec<(String, String)>,
    delays: std::collections::HashMap<String, Option<u64>>,
}

fn spawn_mock_mihomo(
    state: Arc<Mutex<MockMihomoState>>,
) -> (ControllerEndpoint, thread::JoinHandle<()>) {
    spawn_mock_mihomo_with_configs(
        state,
        json!({"mode": "rule", "mixed-port": 7890, "log-level": "info"}),
    )
}

fn spawn_mock_mihomo_with_configs(
    state: Arc<Mutex<MockMihomoState>>,
    configs_response: Value,
) -> (ControllerEndpoint, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(false).unwrap();
    let handle = thread::spawn(move || {
        for stream in listener.incoming().take(64) {
            let Ok(mut stream) = stream else { break };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0u8; content_len];
            if content_len > 0 {
                let _ = reader.read_exact(&mut body);
            }
            let parts: Vec<&str> = req_line.split_whitespace().collect();
            let method = parts.first().copied().unwrap_or("GET");
            let path = parts.get(1).copied().unwrap_or("/");

            let (status, resp_body) = {
                let mut st = state.lock().unwrap();
                if method == "GET" && path == "/version" {
                    (200, json!({"version": "v1.19.0"}).to_string())
                } else if method == "GET" && path == "/rules" {
                    (200, json!({"rules": st.rules}).to_string())
                } else if method == "GET" && path == "/proxies" {
                    let proxies = st.proxies_override.clone().unwrap_or_else(|| {
                        json!({
                            "PROXY": {
                                "type": "Selector",
                                "now": st.selected,
                                "all": ["dead-hk", "🇯🇵 东京-02", "us-west-03"]
                            },
                            "dead-hk": {"type": "Shadowsocks"},
                            "🇯🇵 东京-02": {"type": "Trojan"},
                            "us-west-03": {"type": "Vmess"},
                            "DIRECT": {"type": "Direct"}
                        })
                    });
                    (200, json!({ "proxies": proxies }).to_string())
                } else if method == "GET" && path == "/configs" {
                    (200, configs_response.to_string())
                } else if method == "GET"
                    && path.starts_with("/proxies/")
                    && path.contains("/delay")
                {
                    let encoded_name = path
                        .trim_start_matches("/proxies/")
                        .split("/delay")
                        .next()
                        .unwrap_or("");
                    let decoded = percent_encoding::percent_decode_str(encoded_name)
                        .decode_utf8_lossy()
                        .into_owned();
                    match st.delays.get(&decoded).copied().flatten() {
                        Some(ms) => (200, json!({"delay": ms}).to_string()),
                        None => (504, json!({"message": "timeout"}).to_string()),
                    }
                } else if method == "PUT" && path.starts_with("/proxies/") {
                    let group =
                        percent_encoding::percent_decode_str(path.trim_start_matches("/proxies/"))
                            .decode_utf8_lossy()
                            .into_owned();
                    let req_json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let name = req_json["name"].as_str().unwrap_or("").to_owned();
                    st.selected = name.clone();
                    st.selections_log.push((group, name));
                    (204, String::new())
                } else if method == "PUT" && path.starts_with("/configs") {
                    let req_json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    st.configs_put.push(req_json);
                    (204, String::new())
                } else if method == "PATCH" && path == "/configs" {
                    let req_json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    st.configs_patch.push(req_json);
                    (204, String::new())
                } else {
                    (404, json!({"error": "not found"}).to_string())
                }
            };
            let resp = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    let ep = ControllerEndpoint::parse_loopback(&format!("127.0.0.1:{port}"), None).unwrap();
    (ep, handle)
}

fn unused_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

fn write_temp_yaml(tag: &str, content: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tofu-mihomo-healer-test-{}-{}-{}",
        std::process::id(),
        tag,
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.yaml");
    std::fs::write(&path, content).unwrap();
    path
}

#[test]
fn refuses_non_loopback_controller_url() {
    let lan_err = ControllerEndpoint::parse_loopback("http://192.168.1.5:9090", None)
        .expect_err("LAN IP must be refused");
    assert!(
        lan_err.to_lowercase().contains("loopback") || lan_err.to_lowercase().contains("local"),
        "unexpected LAN rejection message: {lan_err}"
    );

    let remote_err = ControllerEndpoint::parse_loopback("http://evil.example:9090", None)
        .expect_err("remote hostname must be refused");
    assert!(
        remote_err.to_lowercase().contains("loopback")
            || remote_err.to_lowercase().contains("local"),
        "unexpected remote host rejection message: {remote_err}"
    );

    let ep = ControllerEndpoint::parse_loopback("127.0.0.1:9090", Some("  secret-token  ".into()))
        .expect("loopback controller must succeed");
    assert_eq!(ep.host, "127.0.0.1");
    assert_eq!(ep.port, 9090);
    assert_eq!(ep.base_url, "http://127.0.0.1:9090");
    assert_eq!(ep.secret.as_deref(), Some("  secret-token  "));
}

#[test]
fn extracts_config_paths_from_both_object_and_string_discoveries() {
    let discovered = json!({
        "configs": [
            {"pid": 7983, "config_path": "/var/lib/example/mihomo/config/config.yaml"},
            "/etc/mihomo/config.yaml",
            {"pid": 7984, "config_path": "/var/lib/example/mihomo/config/config.yaml"},
            {"pid": 7985, "config_path": "   "}
        ]
    });
    assert_eq!(
        extract_discovered_config_paths(&discovered),
        vec![
            "/var/lib/example/mihomo/config/config.yaml".to_owned(),
            "/etc/mihomo/config.yaml".to_owned(),
        ]
    );
}

#[test]
fn rotates_dead_node_to_fastest_alive_unicode_node_and_rolls_back_on_probe_failure() {
    let mut delays = std::collections::HashMap::new();
    delays.insert("🇯🇵 东京-02".to_owned(), Some(68));
    delays.insert("us-west-03".to_owned(), Some(210));
    let state = Arc::new(Mutex::new(MockMihomoState {
        selected: "dead-hk".to_owned(),
        proxies_override: None,
        rules: json!([
            {"type": "DomainSuffix", "payload": "openai.com", "proxy": "PROXY"}
        ]),
        configs_put: Vec::new(),
        configs_patch: Vec::new(),
        selections_log: Vec::new(),
        delays,
    }));
    let (ep, _handle) = spawn_mock_mihomo(Arc::clone(&state));
    let client = LoopbackControllerClient::new(ep);

    // 1. Failing end-to-end probe must roll back to `dead-hk`.
    let rolled = heal_origin(&client, "https://api.openai.com/v1/responses", |_| false);
    assert_eq!(
        rolled,
        HealOutcome::RolledBack {
            group: "PROXY".into(),
            restored: "dead-hk".into(),
            tried: 2,
        }
    );
    assert_eq!(state.lock().unwrap().selected, "dead-hk");

    // 2. Passing probe selects the fastest alive CJK/emoji node (`🇯🇵 东京-02`).
    let rotated = heal_origin(&client, "https://api.openai.com/v1/responses", |_| true);
    assert_eq!(
        rotated,
        HealOutcome::NodeRotated {
            group: "PROXY".into(),
            previous: "dead-hk".into(),
            selected: "🇯🇵 东京-02".into(),
            delay_ms: Some(68),
        }
    );
    assert_eq!(state.lock().unwrap().selected, "🇯🇵 东京-02");
}

#[test]
fn refuses_partial_runtime_reload_when_config_path_is_missing() {
    let state = Arc::new(Mutex::new(MockMihomoState {
        selected: "🇯🇵 东京-02".to_owned(),
        proxies_override: None,
        rules: json!([
            {"type": "DomainSuffix", "payload": "chatgpt.com", "proxy": "DIRECT"}
        ]),
        configs_put: Vec::new(),
        configs_patch: Vec::new(),
        selections_log: Vec::new(),
        delays: std::collections::HashMap::new(),
    }));
    let (ep, _handle) = spawn_mock_mihomo(Arc::clone(&state));
    let ep = ep.with_egress_port(unused_loopback_port());
    let client = LoopbackControllerClient::new(ep);

    let outcome = heal_origin(&client, "https://chatgpt.com/backend-api", |_| true);
    assert!(matches!(outcome, HealOutcome::NoAction { .. }));
    assert!(state.lock().unwrap().configs_put.is_empty());
}

#[test]
fn injects_in_memory_tofu_egress_listener_when_rule_misroutes_direct() {
    let yaml = "\
mixed-port: 7890
mode: rule
proxies:
  - name: 🇯🇵 东京-02
type: trojan
server: jp.example.net
port: 443
proxy-groups:
  - name: PROXY
type: select
proxies:
  - 🇯🇵 东京-02
rules:
  - DOMAIN-SUFFIX,chatgpt.com,DIRECT
  - MATCH,PROXY
";
    let cfg_path = write_temp_yaml("direct", yaml);
    let state = Arc::new(Mutex::new(MockMihomoState {
        selected: "🇯🇵 东京-02".to_owned(),
        proxies_override: None,
        rules: json!([
            {"type": "DomainSuffix", "payload": "chatgpt.com", "proxy": "DIRECT"},
            {"type": "Match", "payload": "", "proxy": "PROXY"}
        ]),
        configs_put: Vec::new(),
        configs_patch: Vec::new(),
        selections_log: Vec::new(),
        delays: std::collections::HashMap::new(),
    }));
    let (ep, _handle) = spawn_mock_mihomo(Arc::clone(&state));
    let egress_port = unused_loopback_port();
    let ep = ep
        .with_config_path(cfg_path.to_string_lossy().into_owned())
        .with_egress_port(egress_port);
    let client = LoopbackControllerClient::new(ep);

    let outcome = heal_origin(&client, "https://chatgpt.com/backend-api", |_| true);
    assert_eq!(
        outcome,
        HealOutcome::EgressBypassInjected {
            group: "PROXY".into(),
            listener_url: format!("http://127.0.0.1:{egress_port}"),
        }
    );
    let st = state.lock().unwrap();
    assert_eq!(st.configs_put.len(), 1);
    let payload_str = st.configs_put[0]["payload"].as_str().unwrap();
    assert!(payload_str.contains("tofu-egress"));
    assert!(payload_str.contains(&egress_port.to_string()));
    assert!(payload_str.contains("proxies:"));
    assert!(payload_str.contains("rules:"));
    // Verify user Selector selection and runtime mode were restored after in-memory reload.
    assert!(st
        .selections_log
        .contains(&("PROXY".to_owned(), "🇯🇵 东京-02".to_owned())));
    assert_eq!(st.configs_patch.len(), 1);
    assert_eq!(st.configs_patch[0]["mode"], "rule");
    // Verify disk config was never modified.
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), yaml);
    std::fs::remove_dir_all(cfg_path.parent().unwrap()).unwrap();
}

#[test]
fn detects_transitive_selector_to_direct_and_skips_direct_global_group() {
    let yaml = "\
mixed-port: 17890
external-controller: 127.0.0.1:19090
secret: test-secret
authentication:
  - 'tofu:p@ss:word'
mode: rule
proxies:
  - name: 🇺🇲 美国W01 | IEPL | x1.5
type: trojan
server: us.example.net
port: 443
proxy-groups:
  - name: 🔰 选择节点
type: select
proxies:
  - 🇺🇸 美国
  - name: 🇺🇸 美国
type: url-test
proxies:
  - 🇺🇲 美国W01 | IEPL | x1.5
  - name: 🇨🇳 国内网站
type: select
proxies:
  - DIRECT
  - 🔰 选择节点
  - name: 🐟 漏网之鱼
type: select
proxies:
  - 🔰 选择节点
  - DIRECT
rules:
  - DST-PORT,53,DIRECT
  - IP-CIDR,10.0.0.0/8,DIRECT
  - DOMAIN-SUFFIX,qq.com,🇨🇳 国内网站
  - MATCH,🐟 漏网之鱼
";
    let cfg_path = write_temp_yaml("transitive-direct", yaml);
    let mut delays = std::collections::HashMap::new();
    delays.insert("🐟 漏网之鱼".to_owned(), Some(120));
    let state = Arc::new(Mutex::new(MockMihomoState {
        selected: "DIRECT".to_owned(),
        proxies_override: Some(json!({
            "GLOBAL": {
                "type": "Selector",
                "now": "DIRECT",
                "all": ["DIRECT", "🔰 选择节点"]
            },
            "🇨🇳 国内网站": {
                "type": "Selector",
                "now": "DIRECT",
                "all": ["DIRECT", "🔰 选择节点"]
            },
            "🐟 漏网之鱼": {
                "type": "Selector",
                "now": "🔰 选择节点",
                "all": ["🔰 选择节点", "DIRECT"]
            },
            "🔰 选择节点": {
                "type": "Selector",
                "now": "🇺🇸 美国",
                "all": ["🇺🇸 美国"]
            },
            "🇺🇸 美国": {
                "type": "URLTest",
                "now": "🇺🇲 美国W01 | IEPL | x1.5",
                "all": ["🇺🇲 美国W01 | IEPL | x1.5"]
            },
            "🇺🇲 美国W01 | IEPL | x1.5": {"type": "Trojan"},
            "DIRECT": {"type": "Direct"},
            "REJECT": {"type": "Reject"}
        })),
        rules: json!([
            {"type": "DstPort", "payload": "53", "proxy": "DIRECT"},
            {"type": "IPCIDR", "payload": "10.0.0.0/8", "proxy": "DIRECT"},
            {"type": "DomainSuffix", "payload": "qq.com", "proxy": "🇨🇳 国内网站"},
            {"type": "Match", "payload": "", "proxy": "🐟 漏网之鱼"}
        ]),
        configs_put: Vec::new(),
        configs_patch: Vec::new(),
        selections_log: Vec::new(),
        delays,
    }));
    let (ep, _handle) = spawn_mock_mihomo(Arc::clone(&state));
    let egress_port = unused_loopback_port();
    let ep = ep
        .with_config_path(cfg_path.to_string_lossy().into_owned())
        .with_egress_port(egress_port);
    let client = LoopbackControllerClient::new(ep);

    let outcome = heal_origin(&client, "https://openws.work.weixin.qq.com/", |_| true);
    assert_eq!(
        outcome,
        HealOutcome::EgressBypassInjected {
            group: "🐟 漏网之鱼".into(),
            listener_url: format!("http://tofu:p%40ss%3Aword@127.0.0.1:{egress_port}"),
        }
    );

    let st = state.lock().unwrap();
    assert_eq!(st.configs_put.len(), 1);
    let payload_str = st.configs_put[0]["payload"].as_str().unwrap();
    assert!(payload_str.contains("proxies:"));
    assert!(payload_str.contains("rules:"));
    assert!(payload_str.contains("listeners:"));
    assert!(payload_str.contains("name: \"tofu-egress\""));
    assert!(payload_str.contains("listen: \"127.0.0.1\""));
    assert!(payload_str.contains(&format!("port: {egress_port}")));
    assert!(payload_str.contains("proxy: \"🐟 漏网之鱼\""));
    // Verify zero-indent authentication list was also preserved & parsed cleanly.
    let zero_indent_auth =
        parse_authentication_from_yaml_text("authentication:\n- alice:p@ss\nmode: rule\n");
    assert_eq!(zero_indent_auth, vec!["alice:p@ss".to_owned()]);
    // Verify re-injecting into a YAML that already contains listeners replaces only `tofu-egress`.
    let reinjected = inject_listener_into_yaml_text(
        payload_str,
        "tofu-egress",
        "127.0.0.1",
        17895,
        "🔰 选择节点",
    );
    assert_eq!(reinjected.matches("name: \"tofu-egress\"").count(), 1);
    assert!(reinjected.contains("proxy: \"🔰 选择节点\""));
    // Must have restored user selectors including 🇨🇳 国内网站 -> DIRECT and 🐟 漏网之鱼 -> 🔰 选择节点.
    assert!(st
        .selections_log
        .contains(&("🇨🇳 国内网站".to_owned(), "DIRECT".to_owned())));
    assert!(st
        .selections_log
        .contains(&("🐟 漏网之鱼".to_owned(), "🔰 选择节点".to_owned())));
    // Disk config must remain untouched.
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), yaml);
    std::fs::remove_dir_all(cfg_path.parent().unwrap()).unwrap();
}

#[test]
fn heal_geo_blocked_origin_skips_hk_nodes_even_when_faster() {
    let mut delays = std::collections::HashMap::new();
    delays.insert("🇭🇰 香港-02".into(), Some(15));
    delays.insert("hk-fast-03".into(), Some(20));
    delays.insert("🇯🇵 东京-02".into(), Some(85));
    delays.insert("🇺🇸 美国-01".into(), Some(140));
    let state = Arc::new(Mutex::new(MockMihomoState {
        selected: "🇭🇰 香港-01".into(),
        proxies_override: Some(json!({
            "PROXY": {
                "type": "Selector",
                "now": "🇭🇰 香港-01",
                "all": ["🇭🇰 香港-01", "🇭🇰 香港-02", "hk-fast-03", "🇯🇵 东京-02", "🇺🇸 美国-01"]
            },
            "🇭🇰 香港-01": {"type": "Trojan"},
            "🇭🇰 香港-02": {"type": "Trojan"},
            "hk-fast-03": {"type": "Trojan"},
            "🇯🇵 东京-02": {"type": "Trojan"},
            "🇺🇸 美国-01": {"type": "Trojan"}
        })),
        rules: json!([
            {"type": "DomainSuffix", "payload": "googleapis.com", "proxy": "PROXY"}
        ]),
        configs_put: Vec::new(),
        configs_patch: Vec::new(),
        selections_log: Vec::new(),
        delays,
    }));
    let (endpoint, _srv) = spawn_mock_mihomo(Arc::clone(&state));
    let client = LoopbackControllerClient::new(endpoint);
    let outcome = heal_geo_blocked_origin(
        &client,
        "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
        |_| true,
    );
    assert_eq!(
        outcome,
        HealOutcome::NodeRotated {
            group: "PROXY".into(),
            previous: "🇭🇰 香港-01".into(),
            selected: "🇯🇵 东京-02".into(),
            delay_ms: Some(85),
        }
    );
}

#[test]
fn explicit_rotation_probes_current_node_first_and_keeps_healthy_node() {
    let mut delays = std::collections::HashMap::new();
    delays.insert("🇺🇲 美国Z01 | IEPL | x1.5".into(), Some(140));
    delays.insert("🇸🇬 新加坡Z01 | IEPL | x2".into(), Some(70));
    let state = Arc::new(Mutex::new(MockMihomoState {
        selected: "🇺🇲 美国Z01 | IEPL | x1.5".into(),
        proxies_override: Some(json!({
            "🔰 选择节点": {
                "type": "Selector",
                "now": "🇺🇲 美国Z01 | IEPL | x1.5",
                "all": ["🇺🇲 美国Z01 | IEPL | x1.5", "🇸🇬 新加坡Z01 | IEPL | x2"]
            },
            "🇺🇲 美国Z01 | IEPL | x1.5": {"type": "Vmess"},
            "🇸🇬 新加坡Z01 | IEPL | x2": {"type": "Vmess"}
        })),
        rules: json!([
            {"type": "DomainSuffix", "payload": "chatgpt.com", "proxy": "🔰 选择节点"}
        ]),
        configs_put: Vec::new(),
        configs_patch: Vec::new(),
        selections_log: Vec::new(),
        delays,
    }));
    let (endpoint, _srv) = spawn_mock_mihomo(Arc::clone(&state));
    let client = LoopbackControllerClient::new(endpoint);
    let outcome = heal_origin(
        &client,
        "https://chatgpt.com/backend-api/wham/usage",
        |_| true,
    );
    assert!(
        matches!(outcome, HealOutcome::NoAction { .. }),
        "working current node must never be rotated, got {outcome:?}"
    );
    let st = state.lock().unwrap();
    assert_eq!(st.selected, "🇺🇲 美国Z01 | IEPL | x1.5");
    assert!(st.selections_log.is_empty());
}

#[test]
fn explicit_rotation_excludes_download_free_and_info_nodes_beyond_first_twelve() {
    let mut delays = std::collections::HashMap::new();
    // Download-only, free, and subscription-info nodes respond fastest to /delay,
    // yet must NEVER be selected; real healthy node sits past index 12.
    delays.insert("🇯🇵 日本Z05 | 下载专用 | x0.01".into(), Some(80));
    delays.insert("🇯🇵 日本Z06 | 下载专用 | x0.01".into(), Some(85));
    delays.insert("🇯🇵 免费-日本5-Ver.9".into(), Some(90));
    delays.insert("剩余流量：120 GB".into(), Some(50));
    delays.insert("🇸🇬 新加坡Z01 | IEPL | x2".into(), Some(150));

    let all_nodes = vec![
        "🇭🇰 香港Z01",
        "🇯🇵 日本Z01 | IEPL",
        "🇭🇰 香港Z02 | IEPL",
        "🇯🇵 日本Z02 | IEPL",
        "🇭🇰 香港Z03 | IEPL",
        "🇯🇵 日本Z03 | IEPL",
        "🇭🇰 香港Z04 | IEPL",
        "🇯🇵 日本Z04 | IEPL",
        "🇭🇰 香港Z05 | IEPL",
        "🇯🇵 日本Z05 | 下载专用 | x0.01",
        "🇭🇰 香港Z06 | x0.8",
        "🇯🇵 日本Z06 | 下载专用 | x0.01",
        "🇯🇵 免费-日本5-Ver.9",
        "剩余流量：120 GB",
        "🇸🇬 新加坡Z01 | IEPL | x2",
    ];
    let mut proxies_map = serde_json::Map::new();
    proxies_map.insert(
        "🔰 选择节点".into(),
        json!({
            "type": "Selector",
            "now": "🇭🇰 香港Z01",
            "all": all_nodes,
        }),
    );
    for node in &all_nodes {
        proxies_map.insert((*node).into(), json!({"type": "Vmess"}));
    }

    let state = Arc::new(Mutex::new(MockMihomoState {
        selected: "🇭🇰 香港Z01".into(),
        proxies_override: Some(Value::Object(proxies_map)),
        rules: json!([
            {"type": "DomainSuffix", "payload": "openai.com", "proxy": "🔰 选择节点"}
        ]),
        configs_put: Vec::new(),
        configs_patch: Vec::new(),
        selections_log: Vec::new(),
        delays,
    }));
    let (endpoint, _srv) = spawn_mock_mihomo(Arc::clone(&state));
    let client = LoopbackControllerClient::new(endpoint);
    let outcome = heal_origin(&client, "https://api.openai.com/v1/responses", |_| true);
    assert_eq!(
        outcome,
        HealOutcome::NodeRotated {
            group: "🔰 选择节点".into(),
            previous: "🇭🇰 香港Z01".into(),
            selected: "🇸🇬 新加坡Z01 | IEPL | x2".into(),
            delay_ms: Some(150),
        }
    );
}

#[test]
fn explicit_geo_block_rotation_excludes_download_and_free_nodes() {
    let mut delays = std::collections::HashMap::new();
    delays.insert("🇯🇵 日本Z05 | 下载专用 | x0.01".into(), Some(50));
    delays.insert("🇯🇵 免费-日本5-Ver.9".into(), Some(60));
    delays.insert("🇸🇬 新加坡Z01 | IEPL | x2".into(), Some(110));
    let state = Arc::new(Mutex::new(MockMihomoState {
        selected: "🇭🇰 香港Z01".into(),
        proxies_override: Some(json!({
            "🔰 选择节点": {
                "type": "Selector",
                "now": "🇭🇰 香港Z01",
                "all": [
                    "🇭🇰 香港Z01",
                    "🇯🇵 日本Z05 | 下载专用 | x0.01",
                    "🇯🇵 免费-日本5-Ver.9",
                    "🇸🇬 新加坡Z01 | IEPL | x2"
                ]
            },
            "🇭🇰 香港Z01": {"type": "Vmess"},
            "🇯🇵 日本Z05 | 下载专用 | x0.01": {"type": "Vmess"},
            "🇯🇵 免费-日本5-Ver.9": {"type": "Vmess"},
            "🇸🇬 新加坡Z01 | IEPL | x2": {"type": "Vmess"}
        })),
        rules: json!([
            {"type": "DomainSuffix", "payload": "googleapis.com", "proxy": "🔰 选择节点"}
        ]),
        configs_put: Vec::new(),
        configs_patch: Vec::new(),
        selections_log: Vec::new(),
        delays,
    }));
    let (endpoint, _srv) = spawn_mock_mihomo(Arc::clone(&state));
    let client = LoopbackControllerClient::new(endpoint);
    let outcome = heal_geo_blocked_origin(
        &client,
        "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
        |_| true,
    );
    assert_eq!(
        outcome,
        HealOutcome::NodeRotated {
            group: "🔰 选择节点".into(),
            previous: "🇭🇰 香港Z01".into(),
            selected: "🇸🇬 新加坡Z01 | IEPL | x2".into(),
            delay_ms: Some(110),
        }
    );
}

#[test]
fn readonly_selector_policy_never_mutates_host_selector_group() {
    let mut delays = std::collections::HashMap::new();
    delays.insert("🇯🇵 日本Z05 | 下载专用 | x0.01".into(), Some(80));
    delays.insert("🇸🇬 新加坡Z01 | IEPL | x2".into(), Some(120));
    let state = Arc::new(Mutex::new(MockMihomoState {
        selected: "🇺🇲 美国Z01 | IEPL | x1.5".into(),
        proxies_override: Some(json!({
            "🔰 选择节点": {
                "type": "Selector",
                "now": "🇺🇲 美国Z01 | IEPL | x1.5",
                "all": [
                    "🇺🇲 美国Z01 | IEPL | x1.5",
                    "🇯🇵 日本Z05 | 下载专用 | x0.01",
                    "🇸🇬 新加坡Z01 | IEPL | x2"
                ]
            },
            "🇺🇲 美国Z01 | IEPL | x1.5": {"type": "Vmess"},
            "🇯🇵 日本Z05 | 下载专用 | x0.01": {"type": "Vmess"},
            "🇸🇬 新加坡Z01 | IEPL | x2": {"type": "Vmess"}
        })),
        rules: json!([
            {"type": "DomainSuffix", "payload": "chatgpt.com", "proxy": "🔰 选择节点"}
        ]),
        configs_put: Vec::new(),
        configs_patch: Vec::new(),
        selections_log: Vec::new(),
        delays,
    }));
    let (endpoint, _srv) = spawn_mock_mihomo(Arc::clone(&state));
    let client = LoopbackControllerClient::new(endpoint);
    let outcome =
        heal_origin_readonly_selector(&client, "https://chatgpt.com/backend-api/wham/usage");
    assert!(
        matches!(outcome, HealOutcome::NoAction { .. }),
        "read-only selector policy must not rotate host selector, got {outcome:?}"
    );
    let st = state.lock().unwrap();
    assert_eq!(st.selected, "🇺🇲 美国Z01 | IEPL | x1.5");
    assert!(st.selections_log.is_empty());
    assert!(st.configs_put.is_empty());
}

#[test]
fn tofu_egress_bypass_is_idempotent_when_listener_already_active() {
    // Bind a real loopback listener simulating an already-running tofu-egress.
    let active_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let active_port = active_listener.local_addr().unwrap().port();
    let yaml = "\
mixed-port: 17890
authentication:
  - 'tofu:p@ss:word'
mode: rule
";
    let cfg_path = write_temp_yaml("idempotent-egress", yaml);
    let mut delays = std::collections::HashMap::new();
    delays.insert("🐟 漏网之鱼".into(), Some(120));
    let state = Arc::new(Mutex::new(MockMihomoState {
        selected: "DIRECT".to_owned(),
        proxies_override: Some(json!({
            "🇨🇳 国内网站": {
                "type": "Selector",
                "now": "DIRECT",
                "all": ["DIRECT", "🔰 选择节点"]
            },
            "🐟 漏网之鱼": {
                "type": "Selector",
                "now": "🔰 选择节点",
                "all": ["🔰 选择节点", "DIRECT"]
            },
            "🔰 选择节点": {
                "type": "Selector",
                "now": "🇺🇲 美国Z01 | IEPL | x1.5",
                "all": ["🇺🇲 美国Z01 | IEPL | x1.5"]
            },
            "🇺🇲 美国Z01 | IEPL | x1.5": {"type": "Vmess"},
            "DIRECT": {"type": "Direct"}
        })),
        rules: json!([
            {"type": "DomainSuffix", "payload": "qq.com", "proxy": "🇨🇳 国内网站"},
            {"type": "Match", "payload": "", "proxy": "🐟 漏网之鱼"}
        ]),
        configs_put: Vec::new(),
        configs_patch: Vec::new(),
        selections_log: Vec::new(),
        delays,
    }));
    let (ep, _handle) = spawn_mock_mihomo_with_configs(
        Arc::clone(&state),
        json!({
            "mode": "rule",
            "mixed-port": 7890,
            "log-level": "info",
            "listeners": [
                {"name": "tofu-egress", "type": "mixed", "port": active_port, "listen": "127.0.0.1"}
            ]
        }),
    );
    let ep = ep
        .with_config_path(cfg_path.to_string_lossy().into_owned())
        .with_egress_port(active_port);
    let client = LoopbackControllerClient::new(ep);

    let outcome = heal_origin_readonly_selector(&client, "https://openws.work.weixin.qq.com/");
    assert_eq!(
        outcome,
        HealOutcome::EgressBypassInjected {
            group: "🐟 漏网之鱼".into(),
            listener_url: format!("http://tofu:p%40ss%3Aword@127.0.0.1:{active_port}"),
        }
    );
    let st = state.lock().unwrap();
    assert!(
        st.configs_put.is_empty(),
        "must NOT send PUT /configs?force=true when tofu-egress is already active in runtime /configs"
    );
    assert!(st.selections_log.is_empty());
    // A rogue TCP listener on `active_port` WITHOUT a controller-declared
    // `tofu-egress` listener must NEVER be treated as active.
    assert!(!is_egress_listener_active(
        active_port,
        &json!({"mode": "rule", "mixed-port": 7890})
    ));
    drop(active_listener);
    std::fs::remove_dir_all(cfg_path.parent().unwrap()).unwrap();
}

#[test]
fn probe_proxy_delay_strips_userinfo_path_query_and_fragment() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_bg = Arc::clone(&seen);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let srv = thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !stop_bg.load(std::sync::atomic::Ordering::Relaxed)
            && std::time::Instant::now() < deadline
        {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).unwrap_or(0) > 0 {
                        let target = req_line
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or_default()
                            .to_owned();
                        seen_bg.lock().unwrap().push(target);
                    }
                    let body = r#"{"delay":42}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let ep = ControllerEndpoint::parse_loopback(&format!("127.0.0.1:{port}"), None).unwrap();
    let client = LoopbackControllerClient::new(ep);

    let delay = client.probe_proxy_delay(
        "node-1",
        "https://alice:TOPSECRET@api.example.com:8443/v1/private?key=QUERYSECRET#FRAGSECRET",
        500,
    );
    assert_eq!(delay, Some(42));
    assert_eq!(
        client.probe_proxy_delay("node-1", "ftp://alice:SECRET@files.example.com/a", 500),
        None
    );
    assert_eq!(
        client.probe_proxy_delay("node-1", "https://alice:SECRET@[::1:8443/bad", 500),
        None
    );

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    srv.join().unwrap();
    let requests = seen.lock().unwrap();
    assert_eq!(
        requests.len(),
        1,
        "only http/https URLs may be probed: {requests:?}"
    );
    let req = &requests[0];
    assert!(
        req.starts_with(&format!(
            "/proxies/node-1/delay?url={}&timeout=500",
            encode_query_value("https://api.example.com:8443/")
        )),
        "expected origin-only probe URL, got: {req}"
    );
    for leaked in ["alice", "TOPSECRET", "private", "QUERYSECRET", "FRAGSECRET"] {
        assert!(!req.contains(leaked), "probe leaked {leaked} in {req}");
    }
}

#[test]
fn origin_probe_url_strips_sensitive_components_and_rejects_non_http() {
    assert_eq!(
        origin_probe_url("https://u:p@api.example.com:8443/v1?k=v#frag").as_deref(),
        Some("https://api.example.com:8443/")
    );
    assert_eq!(
        origin_probe_url("https://u:p@api.example.com:443/v1").as_deref(),
        Some("https://api.example.com/")
    );
    assert_eq!(
        origin_probe_url("  HTTP://Example.COM:80/secret  ").as_deref(),
        Some("http://example.com/")
    );
    assert_eq!(
        origin_probe_url("http://[::1]:8080/a/b?x=1").as_deref(),
        Some("http://[::1]:8080/")
    );
    for bad in [
        "",
        "   ",
        "not-a-url",
        "ftp://example.com/file",
        "socks5://u:p@proxy.example:1080",
        "ws://example.com/socket",
        "javascript:alert(1)",
        "data:text/plain,hi",
        "https://u:p@[::1:443/bad",
    ] {
        assert_eq!(origin_probe_url(bad), None, "input={bad}");
    }
}

#[test]
fn config_reads_reject_oversized_symlink_and_fifo() {
    let dir = tempfile::tempdir().unwrap();
    let yaml =
        "external-controller: 127.0.0.1:19090\nsecret: tok\nauthentication:\n  - \"tofu:pw\"\n";
    let valid_cfg = dir.path().join("config.yaml");
    std::fs::write(&valid_cfg, yaml).unwrap();

    let big_cfg = dir.path().join("big.yaml");
    let mut padded = format!("{yaml}#").into_bytes();
    padded.resize(MAX_FRAME_BODY_BYTES + 1, b'x');
    std::fs::write(&big_cfg, &padded).unwrap();

    let discovered_big = json!({ "configs": [big_cfg.to_string_lossy()] });
    assert!(endpoints_from_discovered_configs(&discovered_big).is_empty());

    let base_ep = ControllerEndpoint::parse_loopback("127.0.0.1:19090", None)
        .unwrap()
        .with_egress_port(17899);
    let big_ep = base_ep
        .clone()
        .with_config_path(big_cfg.to_string_lossy().into_owned());
    assert_eq!(
        build_egress_listener_url(&big_ep, &json!({}), "Proxy"),
        "http://127.0.0.1:17899"
    );
    assert!(build_egress_reload_payload(&big_ep, &json!({}), "Proxy").is_err());

    // Valid regular file still works across all three paths.
    let discovered_ok = json!({ "configs": [valid_cfg.to_string_lossy()] });
    assert_eq!(endpoints_from_discovered_configs(&discovered_ok).len(), 1);
    let ok_ep = base_ep
        .clone()
        .with_config_path(valid_cfg.to_string_lossy().into_owned());
    assert!(build_egress_listener_url(&ok_ep, &json!({}), "Proxy").contains("tofu:pw@"));
    assert!(build_egress_reload_payload(&ok_ep, &json!({}), "Proxy").is_ok());

    #[cfg(unix)]
    {
        let link_cfg = dir.path().join("link.yaml");
        std::os::unix::fs::symlink(&valid_cfg, &link_cfg).unwrap();
        let discovered_link = json!({ "configs": [link_cfg.to_string_lossy()] });
        assert!(endpoints_from_discovered_configs(&discovered_link).is_empty());
        let link_ep = base_ep
            .clone()
            .with_config_path(link_cfg.to_string_lossy().into_owned());
        assert_eq!(
            build_egress_listener_url(&link_ep, &json!({}), "Proxy"),
            "http://127.0.0.1:17899"
        );
        assert!(build_egress_reload_payload(&link_ep, &json!({}), "Proxy").is_err());

        let fifo_cfg = dir.path().join("pipe.yaml");
        crate::json_store::test_make_fifo(&fifo_cfg);
        let fifo_str = fifo_cfg.to_string_lossy().into_owned();
        let discovered_fifo = json!({ "configs": [&fifo_str] });
        assert!(crate::json_store::test_run_nonblocking(
            &fifo_cfg,
            "endpoints_from_discovered_configs",
            move || endpoints_from_discovered_configs(&discovered_fifo),
        )
        .is_empty());
        let fifo_ep_a = base_ep.clone().with_config_path(fifo_str.clone());
        assert_eq!(
            crate::json_store::test_run_nonblocking(
                &fifo_cfg,
                "build_egress_listener_url",
                move || build_egress_listener_url(&fifo_ep_a, &json!({}), "Proxy"),
            ),
            "http://127.0.0.1:17899"
        );
        let fifo_ep_b = base_ep.with_config_path(fifo_str);
        assert!(crate::json_store::test_run_nonblocking(
            &fifo_cfg,
            "build_egress_reload_payload",
            move || build_egress_reload_payload(&fifo_ep_b, &json!({}), "Proxy").is_err(),
        ));
    }
}

#[test]
fn controller_endpoint_security_debug_redaction_and_yaml_indentation() {
    // Reject CR/LF/NUL injection in controller secret.
    assert!(ControllerEndpoint::parse_loopback(
        "127.0.0.1:9090",
        Some("tok\r\nX-Injected: 1".into()),
    )
    .is_err());

    // Reject https:// scheme in normalize_controller_url (loopback HTTP-only client).
    assert!(proxy_control::normalize_controller_url("https://127.0.0.1:9090", true).is_err());

    // Debug output for ControllerEndpoint and HealOutcome must never expose plaintext secrets.
    let ep = ControllerEndpoint::parse_loopback("127.0.0.1:9090", Some("super-secret-tok".into()))
        .unwrap();
    let ep_dbg = format!("{ep:?}");
    assert!(!ep_dbg.contains("super-secret-tok"));
    assert!(ep_dbg.contains("[REDACTED]"));

    let outcome = HealOutcome::EgressBypassInjected {
        group: "Proxy".into(),
        listener_url: "http://tofu:top-secret-pw@127.0.0.1:17895".into(),
    };
    let out_dbg = format!("{outcome:?}");
    assert!(!out_dbg.contains("top-secret-pw"));
    assert!(out_dbg.contains("[REDACTED]"));

    // parse_controller_from_yaml_text must ignore indented nested `secret:` lines.
    let yaml = concat!(
        "proxies:\n",
        "  - name: node-a\n",
        "    secret: nested-node-secret\n",
        "external-controller: 127.0.0.1:19090\n",
        "secret: top-level-secret\n",
    );
    let (ctrl, secret) = parse_controller_from_yaml_text(yaml);
    assert_eq!(ctrl.as_deref(), Some("127.0.0.1:19090"));
    assert_eq!(secret.as_deref(), Some("top-level-secret"));
}
