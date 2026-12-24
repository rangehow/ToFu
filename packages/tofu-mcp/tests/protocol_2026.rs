//! End-to-end MCP 2025/2026 protocol surface tests:
//! - Resources (`list` paginated, `read`, `templates/list` paginated, `subscribe`/`unsubscribe`, `updated`/`list_changed`)
//! - Prompts (`list` paginated, `get`, `list_changed`)
//! - Roots (`roots` capability with `listChanged: true`, `roots/list`, `notifications/roots/list_changed`)
//! - Progress notifications (`_meta.progressToken` attachment & `notifications/progress` forwarding)
//! - Elicitation (`elicitation/create` accept/decline/cancel + schema validation + unattended decline)
//! - Legacy HTTP+SSE transport (`transport == "sse"`) end-to-end over loopback `TcpListener` through `NetworkClient`
//! - Mid-session `notifications/tools/list_changed` live catalog refresh & generation tracking

use async_trait::async_trait;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tofu_mcp::bridge::{Bridge, CallOptions, Hooks, McpRoot};
use tofu_mcp::callback::{BindingCalls, NoBinding};
use tofu_mcp::errors::CallError;
use tofu_mcp::rmcp_session::{
    validate_elicitation_form_content, OwnedEnvContext, RmcpConnector, MCP_CONNECT_TIMEOUT,
};
use tofu_mcp::transport::NoVault;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Notify};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[derive(Default)]
struct RecordingHooks {
    progress: Mutex<Vec<(String, Value)>>,
    notifications: Mutex<Vec<(String, String, Value)>>,
    catalog_changes: Mutex<Vec<(String, u64, Value)>>,
    notify: Notify,
}

impl RecordingHooks {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
}

impl Hooks for RecordingHooks {
    fn policy_path(&self, _owner: u64) -> String {
        "/nonexistent/HOPE_QUEUE_POLICY.json".into()
    }

    fn has_progress_sink(&self) -> bool {
        true
    }

    fn on_progress(&self, server: &str, progress: Value) {
        self.progress
            .lock()
            .unwrap()
            .push((server.to_owned(), progress));
        self.notify.notify_waiters();
    }

    fn on_notification(&self, server: &str, method: &str, params: Value) {
        self.notifications
            .lock()
            .unwrap()
            .push((server.to_owned(), method.to_owned(), params));
        self.notify.notify_waiters();
    }

    fn on_catalog_changed(&self, server: &str, generation: u64, delta: Value) {
        self.catalog_changes
            .lock()
            .unwrap()
            .push((server.to_owned(), generation, delta));
        self.notify.notify_waiters();
    }
}

struct InteractiveBinding {
    elicitation_replies: Mutex<VecDeque<Value>>,
    elicitation_seen: Mutex<Vec<Value>>,
    network_queries: Mutex<Vec<String>>,
    network_reports: Mutex<Vec<(String, bool)>>,
}

impl InteractiveBinding {
    fn with_replies(replies: Vec<Value>) -> Arc<Self> {
        Arc::new(Self {
            elicitation_replies: Mutex::new(replies.into()),
            elicitation_seen: Mutex::new(Vec::new()),
            network_queries: Mutex::new(Vec::new()),
            network_reports: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl BindingCalls for InteractiveBinding {
    async fn ask(&self, method: &str, params: Value) -> Result<Value, CallError> {
        match method {
            "elicitation.create" => {
                self.elicitation_seen.lock().unwrap().push(params);
                let reply = self
                    .elicitation_replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| json!({"action": "decline"}));
                Ok(reply)
            }
            "network.route_candidates" => {
                if let Some(url) = params.get("url").and_then(Value::as_str) {
                    self.network_queries.lock().unwrap().push(url.to_owned());
                }
                Ok(json!([{"route_id": "direct-loopback", "proxy_url": null}]))
            }
            "network.report" => {
                let url = params
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let ok = params.get("ok").and_then(Value::as_bool).unwrap_or(false);
                self.network_reports.lock().unwrap().push((url, ok));
                Ok(Value::Null)
            }
            other => Err(CallError::Unavailable(format!("no handler for {other}"))),
        }
    }

    fn supports_elicitation(&self) -> bool {
        true
    }
}

fn make_connector(
    scratch: &tempfile::TempDir,
    binding: Arc<dyn BindingCalls>,
) -> Arc<RmcpConnector> {
    let mut process_env: tofu_mcp::stdio_env::Env = std::env::vars().collect();
    let cache = scratch.path().join("cache");
    process_env.insert(
        "TOFU_MCP_CACHE_DIR".into(),
        cache.to_string_lossy().into_owned(),
    );
    let base = scratch.path().join("base").to_string_lossy().into_owned();
    let context = Arc::new(move || OwnedEnvContext {
        process_env: process_env.clone(),
        runtime_base: base.clone(),
        repo_root: repo_root().to_string_lossy().into_owned(),
        python_minor: "3.12".into(),
        policy_path: Arc::new(|_| "/nonexistent/HOPE_QUEUE_POLICY.json".into()),
        vault: Arc::new(NoVault),
        pool_proxy: None,
    });
    Arc::new(RmcpConnector {
        context,
        connect_timeout: MCP_CONNECT_TIMEOUT,
        binding,
    })
}

const FULL_SURFACE_MOCK_SERVER_MJS: &str = r#"
import readline from 'node:readline';

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
let initCaps = null;
let serverReqId = 1000;
const pendingClientReplies = new Map();
let rootsChangedCount = 0;
let subscribedUris = new Set();
let progressTokensSeen = [];
let catalogPhase = 1;

function send(msg) {
  process.stdout.write(JSON.stringify(msg) + '\n');
}

function sendServerRequest(method, params) {
  const id = serverReqId++;
  return new Promise((resolve, reject) => {
    pendingClientReplies.set(id, { resolve, reject });
    send({ jsonrpc: '2.0', id, method, params });
  });
}

rl.on('line', async (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);

  // Response from client to server-initiated request (roots/list, elicitation/create)
  if ((msg.result !== undefined || msg.error !== undefined) && msg.id !== undefined) {
    const waiter = pendingClientReplies.get(msg.id);
    if (waiter) {
      pendingClientReplies.delete(msg.id);
      if (msg.error !== undefined) waiter.reject(msg.error);
      else waiter.resolve(msg.result);
    }
    return;
  }

  // Notifications from client
  if (msg.id === undefined) {
    if (msg.method === 'notifications/roots/list_changed') {
      rootsChangedCount += 1;
    }
    return;
  }

  const { id, method, params } = msg;
  if (method === 'server/discover') {
    send({ jsonrpc: '2.0', id, error: { code: -32601, message: 'Method not found' } });
    return;
  }
  if (method === 'initialize') {
    initCaps = params?.capabilities ?? {};
    send({
      jsonrpc: '2.0',
      id,
      result: {
        protocolVersion: '2025-11-25',
        capabilities: {
          tools: { listChanged: true },
          resources: { subscribe: true, listChanged: true },
          prompts: { listChanged: true },
        },
        serverInfo: { name: 'mock-2026', version: '1.0.0' },
      },
    });
    return;
  }
  if (method === 'tools/list') {
    const tools = [
      { name: 'inspect_state', description: 'Return observed caps/state', inputSchema: { type: 'object', properties: {} }, annotations: { readOnlyHint: true } },
      { name: 'long_op', description: 'Emit progress notifications', inputSchema: { type: 'object', properties: {} }, annotations: { readOnlyHint: true } },
      { name: 'query_roots', description: 'Ask client for roots/list', inputSchema: { type: 'object', properties: {} }, annotations: { readOnlyHint: true } },
      { name: 'ask_email', description: 'Trigger form elicitation', inputSchema: { type: 'object', properties: {} } },
      { name: 'trigger_catalog_upgrade', description: 'Add v2 tool and emit tools/list_changed', inputSchema: { type: 'object', properties: {} } },
    ];
    if (catalogPhase >= 2) {
      tools.push({
        name: 'v2_dynamic_tool',
        description: 'Added dynamically via tools/list_changed',
        inputSchema: { type: 'object', properties: { tag: { type: 'string' } } },
        annotations: { readOnlyHint: true },
      });
    }
    send({ jsonrpc: '2.0', id, result: { tools } });
    return;
  }
  if (method === 'resources/list') {
    if (!params?.cursor) {
      send({
        jsonrpc: '2.0',
        id,
        result: {
          resources: [{ uri: 'memo://notes/1', name: 'note-1', mimeType: 'text/plain' }],
          nextCursor: 'res-p2',
        },
      });
    } else {
      send({
        jsonrpc: '2.0',
        id,
        result: {
          resources: [{ uri: 'memo://notes/2', name: 'note-2', mimeType: 'text/markdown' }],
        },
      });
    }
    return;
  }
  if (method === 'resources/read') {
    send({
      jsonrpc: '2.0',
      id,
      result: {
        contents: [{ uri: params.uri, mimeType: 'text/plain', text: `content:${params.uri}` }],
      },
    });
    return;
  }
  if (method === 'resources/templates/list') {
    if (!params?.cursor) {
      send({
        jsonrpc: '2.0',
        id,
        result: {
          resourceTemplates: [{ uriTemplate: 'memo://notes/{id}', name: 'note-tpl' }],
          nextCursor: 'tpl-p2',
        },
      });
    } else {
      send({
        jsonrpc: '2.0',
        id,
        result: {
          resourceTemplates: [{ uriTemplate: 'memo://archive/{year}', name: 'archive-tpl' }],
        },
      });
    }
    return;
  }
  if (method === 'resources/subscribe') {
    subscribedUris.add(params.uri);
    send({ jsonrpc: '2.0', id, result: {} });
    send({ jsonrpc: '2.0', method: 'notifications/resources/updated', params: { uri: params.uri } });
    send({ jsonrpc: '2.0', method: 'notifications/resources/list_changed', params: {} });
    return;
  }
  if (method === 'resources/unsubscribe') {
    subscribedUris.delete(params.uri);
    send({ jsonrpc: '2.0', id, result: {} });
    return;
  }
  if (method === 'prompts/list') {
    if (!params?.cursor) {
      send({
        jsonrpc: '2.0',
        id,
        result: {
          prompts: [{ name: 'summarize', description: 'Summarize a topic', arguments: [{ name: 'topic', required: true }] }],
          nextCursor: 'pr-p2',
        },
      });
    } else {
      send({
        jsonrpc: '2.0',
        id,
        result: {
          prompts: [{ name: 'review', description: 'Code review' }],
        },
      });
    }
    return;
  }
  if (method === 'prompts/get') {
    const topic = params?.arguments?.topic ?? 'general';
    send({
      jsonrpc: '2.0',
      id,
      result: {
        description: `Prompt ${params.name}`,
        messages: [{ role: 'user', content: { type: 'text', text: `Summarize ${topic}` } }],
      },
    });
    send({ jsonrpc: '2.0', method: 'notifications/prompts/list_changed', params: {} });
    return;
  }
  if (method === 'tools/call') {
    const name = params?.name;
    const progressToken = params?._meta?.progressToken ?? null;
    if (progressToken !== null) progressTokensSeen.push(progressToken);

    if (name === 'inspect_state') {
      send({
        jsonrpc: '2.0',
        id,
        result: {
          content: [{
            type: 'text',
            text: JSON.stringify({
              initCaps,
              rootsChangedCount,
              subscribed: Array.from(subscribedUris),
              progressTokensSeen,
            }),
          }],
        },
      });
      return;
    }
    if (name === 'long_op') {
      if (progressToken !== null) {
        send({
          jsonrpc: '2.0',
          method: 'notifications/progress',
          params: { progressToken, progress: 50, total: 100, message: 'halfway' },
        });
        send({
          jsonrpc: '2.0',
          method: 'notifications/progress',
          params: { progressToken, progress: 100, total: 100, message: 'done' },
        });
      }
      send({
        jsonrpc: '2.0',
        id,
        result: { content: [{ type: 'text', text: `progress_token=${progressToken}` }] },
      });
      return;
    }
    if (name === 'query_roots') {
      const rootsRes = await sendServerRequest('roots/list', {});
      send({
        jsonrpc: '2.0',
        id,
        result: {
          content: [{ type: 'text', text: JSON.stringify({ roots: rootsRes.roots, rootsChangedCount }) }],
        },
      });
      return;
    }
    if (name === 'ask_email') {
      try {
        const elicitRes = await sendServerRequest('elicitation/create', {
          mode: 'form',
          message: 'Provide your work email and confirm',
          requestedSchema: {
            type: 'object',
            properties: {
              email: { type: 'string', format: 'email' },
              confirm: { type: 'boolean' },
            },
            required: ['email', 'confirm'],
          },
        });
        send({
          jsonrpc: '2.0',
          id,
          result: { content: [{ type: 'text', text: JSON.stringify({ ok: true, elicitRes }) }] },
        });
      } catch (err) {
        send({
          jsonrpc: '2.0',
          id,
          result: { content: [{ type: 'text', text: JSON.stringify({ ok: false, error: err }) }] },
        });
      }
      return;
    }
    if (name === 'trigger_catalog_upgrade') {
      catalogPhase = 2;
      send({ jsonrpc: '2.0', method: 'notifications/tools/list_changed', params: {} });
      send({
        jsonrpc: '2.0',
        id,
        result: { content: [{ type: 'text', text: 'upgraded' }] },
      });
      return;
    }
    if (name === 'v2_dynamic_tool') {
      const tag = params?.arguments?.tag ?? 'none';
      send({
        jsonrpc: '2.0',
        id,
        result: { content: [{ type: 'text', text: `dynamic:${tag}` }] },
      });
      return;
    }
  }
  send({ jsonrpc: '2.0', id, error: { code: -32601, message: `Unknown method ${method}` } });
});
"#;

fn write_node_shim(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    #[cfg(unix)]
    {
        let shim = dir.join(name);
        std::fs::write(&shim, "#!/bin/sh\nexec node \"$@\"\n").unwrap();
        std::fs::set_permissions(&shim, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        shim
    }
    #[cfg(windows)]
    {
        let shim = dir.join(format!("{name}.cmd"));
        std::fs::write(&shim, "@echo off\r\nnode %*\r\n").unwrap();
        shim
    }
}

#[tokio::test]
async fn stdio_full_2025_2026_protocol_surface_resources_prompts_roots_progress_and_elicitation() {
    let scratch = tempfile::tempdir().unwrap();
    let script = scratch.path().join("mock_2026.mjs");
    std::fs::write(&script, FULL_SURFACE_MOCK_SERVER_MJS).unwrap();
    let shim = write_node_shim(scratch.path(), "mock-2026");

    let binding = InteractiveBinding::with_replies(vec![
        json!({"action": "accept", "content": {"email": "alice@example.com", "confirm": true}}),
        json!({"action": "decline"}),
        json!({"action": "cancel"}),
        // Invalid form payload (bad email + missing required confirm): must be rejected by client validator!
        json!({"action": "accept", "content": {"email": "not-an-email"}}),
    ]);
    let hooks = RecordingHooks::new();
    let connector = make_connector(&scratch, binding.clone());
    let bridge = Bridge::new(Some(7), connector, hooks.clone())
        .with_binding(binding.clone())
        .shared();
    bridge.start_maintenance();

    bridge
        .set_roots(vec![
            McpRoot::new("file:///workspace/alpha").with_name("alpha")
        ])
        .await;
    bridge
        .connect_server(
            "demo",
            json!({
                "command": shim,
                "args": [script.to_string_lossy()],
            }),
        )
        .await
        .unwrap();

    // 1. Capabilities advertised to server: roots(listChanged: true) + elicitation(form+url).
    let state_out = bridge
        .call_tool(
            "mcp__demo__inspect_state",
            json!({}),
            CallOptions::default(),
        )
        .await
        .unwrap();
    let state_json: Value =
        serde_json::from_str(state_out.relay_encode()["text"].as_str().unwrap()).unwrap();
    assert_eq!(state_json["initCaps"]["roots"]["listChanged"], json!(true));
    assert_eq!(
        state_json["initCaps"]["elicitation"]["form"]["schemaValidation"],
        json!(true)
    );
    assert!(state_json["initCaps"]["elicitation"]["url"].is_object());

    // 2. Resources: paginated list, read, paginated templates, subscribe + notifications, unsubscribe.
    let resources = bridge.list_resources("demo").await.unwrap();
    assert_eq!(resources.len(), 2);
    assert_eq!(resources[0]["uri"], "memo://notes/1");
    assert_eq!(resources[1]["uri"], "memo://notes/2");

    let read = bridge
        .read_resource("demo", "memo://notes/1")
        .await
        .unwrap();
    assert_eq!(read["contents"][0]["text"], "content:memo://notes/1");

    let templates = bridge.list_resource_templates("demo").await.unwrap();
    assert_eq!(templates.len(), 2);
    assert_eq!(templates[0]["uriTemplate"], "memo://notes/{id}");
    assert_eq!(templates[1]["uriTemplate"], "memo://archive/{year}");

    bridge
        .subscribe_resource("demo", "memo://notes/1")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let nots = hooks.notifications.lock().unwrap().clone();
            let has_updated = nots.iter().any(|(s, m, p)| {
                s == "demo"
                    && m == "notifications/resources/updated"
                    && p["uri"] == "memo://notes/1"
            });
            let has_list_changed = nots
                .iter()
                .any(|(s, m, _)| s == "demo" && m == "notifications/resources/list_changed");
            if has_updated && has_list_changed {
                break;
            }
            hooks.notify.notified().await;
        }
    })
    .await
    .expect("expected resources/updated and resources/list_changed notifications");
    bridge
        .unsubscribe_resource("demo", "memo://notes/1")
        .await
        .unwrap();

    // 3. Prompts: paginated list, get with arguments, prompts/list_changed notification.
    let prompts = bridge.list_prompts("demo").await.unwrap();
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[0]["name"], "summarize");
    assert_eq!(prompts[1]["name"], "review");

    let mut prompt_args = Map::new();
    prompt_args.insert("topic".into(), json!("mcp-2026"));
    let prompt_res = bridge
        .get_prompt("demo", "summarize", Some(prompt_args))
        .await
        .unwrap();
    assert_eq!(
        prompt_res["messages"][0]["content"]["text"],
        "Summarize mcp-2026"
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if hooks
                .notifications
                .lock()
                .unwrap()
                .iter()
                .any(|(s, m, _)| s == "demo" && m == "notifications/prompts/list_changed")
            {
                break;
            }
            hooks.notify.notified().await;
        }
    })
    .await
    .expect("expected prompts/list_changed notification");

    // 4. Roots: initial roots served to server, then updated roots emit notifications/roots/list_changed.
    let roots_1 = bridge
        .call_tool("mcp__demo__query_roots", json!({}), CallOptions::default())
        .await
        .unwrap();
    let r1: Value = serde_json::from_str(roots_1.relay_encode()["text"].as_str().unwrap()).unwrap();
    assert_eq!(r1["roots"][0]["uri"], "file:///workspace/alpha");
    assert_eq!(r1["roots"][0]["name"], "alpha");

    assert!(
        bridge
            .set_roots(vec![
                McpRoot::new("file:///workspace/beta").with_name("beta")
            ])
            .await
    );
    let roots_2 = bridge
        .call_tool("mcp__demo__query_roots", json!({}), CallOptions::default())
        .await
        .unwrap();
    let r2: Value = serde_json::from_str(roots_2.relay_encode()["text"].as_str().unwrap()).unwrap();
    assert_eq!(r2["roots"][0]["uri"], "file:///workspace/beta");
    assert!(r2["rootsChangedCount"].as_u64().unwrap() >= 1);

    // 5. Progress notifications: unique _meta.progressToken attached & structured progress captured.
    let op1 = bridge
        .call_tool("mcp__demo__long_op", json!({}), CallOptions::default())
        .await
        .unwrap();
    let op2 = bridge
        .call_tool("mcp__demo__long_op", json!({}), CallOptions::default())
        .await
        .unwrap();
    let tok1 = op1.relay_encode()["text"].as_str().unwrap().to_owned();
    let tok2 = op2.relay_encode()["text"].as_str().unwrap().to_owned();
    let tok1_val = tok1
        .strip_prefix("progress_token=")
        .expect("progress_token prefix");
    let tok2_val = tok2
        .strip_prefix("progress_token=")
        .expect("progress_token prefix");
    assert!(
        !tok1_val.is_empty() && tok1_val != "null",
        "missing tok1={tok1:?}"
    );
    assert!(
        !tok2_val.is_empty() && tok2_val != "null",
        "missing tok2={tok2:?}"
    );
    assert_ne!(
        tok1_val, tok2_val,
        "each tool call must attach a unique progressToken"
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if hooks.progress.lock().unwrap().len() >= 4 {
                break;
            }
            hooks.notify.notified().await;
        }
    })
    .await
    .expect("expected structured progress updates");
    let captured_progress = hooks.progress.lock().unwrap().clone();
    assert!(captured_progress.iter().any(|(s, p)| {
        s == "demo"
            && p["progressToken"].to_string().trim_matches('"') == tok1_val
            && p["progress"] == 50.0
            && p["total"] == 100.0
            && p["message"] == "halfway"
    }));
    assert!(captured_progress.iter().any(|(s, p)| {
        s == "demo"
            && p["progressToken"].to_string().trim_matches('"') == tok2_val
            && p["progress"] == 100.0
            && p["message"] == "done"
    }));

    // 6. Elicitation round-trips: accept, decline, cancel, and client schema-validation rejection.
    let accept_out = bridge
        .call_tool("mcp__demo__ask_email", json!({}), CallOptions::default())
        .await
        .unwrap();
    let accept_json: Value =
        serde_json::from_str(accept_out.relay_encode()["text"].as_str().unwrap()).unwrap();
    assert_eq!(accept_json["ok"], true);
    assert_eq!(accept_json["elicitRes"]["action"], "accept");
    assert_eq!(
        accept_json["elicitRes"]["content"],
        json!({"email": "alice@example.com", "confirm": true})
    );

    let decline_out = bridge
        .call_tool("mcp__demo__ask_email", json!({}), CallOptions::default())
        .await
        .unwrap();
    let decline_json: Value =
        serde_json::from_str(decline_out.relay_encode()["text"].as_str().unwrap()).unwrap();
    assert_eq!(decline_json["elicitRes"]["action"], "decline");

    let cancel_out = bridge
        .call_tool("mcp__demo__ask_email", json!({}), CallOptions::default())
        .await
        .unwrap();
    let cancel_json: Value =
        serde_json::from_str(cancel_out.relay_encode()["text"].as_str().unwrap()).unwrap();
    assert_eq!(cancel_json["elicitRes"]["action"], "cancel");

    let invalid_out = bridge
        .call_tool("mcp__demo__ask_email", json!({}), CallOptions::default())
        .await
        .unwrap();
    let invalid_json: Value =
        serde_json::from_str(invalid_out.relay_encode()["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        invalid_json["ok"], false,
        "invalid form content must be rejected by client schema validation"
    );
    assert_eq!(invalid_json["error"]["code"], -32602);

    // 7. Live mid-session tools/list_changed refresh bumps generation & makes new tool callable!
    let gen_before = bridge.tool_catalog_generation();
    let server_gen_before = bridge.server_catalog_generation("demo");
    bridge
        .call_tool(
            "mcp__demo__trigger_catalog_upgrade",
            json!({}),
            CallOptions::default(),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if bridge.tool_catalog_generation() > gen_before {
                break;
            }
            hooks.notify.notified().await;
        }
    })
    .await
    .expect("expected tools/list_changed catalog refresh");
    assert!(bridge.server_catalog_generation("demo") > server_gen_before);
    let changes = hooks.catalog_changes.lock().unwrap().clone();
    assert!(changes.iter().any(|(srv, _, delta)| {
        srv == "demo"
            && delta["added"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|v| v == "mcp__demo__v2_dynamic_tool"))
    }));

    let v2_out = bridge
        .call_tool(
            "mcp__demo__v2_dynamic_tool",
            json!({"tag": "live-ok"}),
            CallOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(v2_out.relay_encode()["text"], "dynamic:live-ok");

    bridge.stop_maintenance();
    bridge.disconnect_all().await;
}

#[tokio::test]
async fn unattended_client_omits_elicitation_capability_and_declines_cleanly() {
    let scratch = tempfile::tempdir().unwrap();
    let script = scratch.path().join("mock_2026.mjs");
    std::fs::write(&script, FULL_SURFACE_MOCK_SERVER_MJS).unwrap();
    let shim = write_node_shim(scratch.path(), "mock-2026");

    let connector = make_connector(&scratch, Arc::new(NoBinding));
    let bridge = Bridge::new(Some(9), connector, RecordingHooks::new()).shared();
    bridge
        .connect_server(
            "headless",
            json!({"command": shim, "args": [script.to_string_lossy()]}),
        )
        .await
        .unwrap();

    // Unattended client (NoBinding) must NOT advertise elicitation capability.
    let state_out = bridge
        .call_tool(
            "mcp__headless__inspect_state",
            json!({}),
            CallOptions::default(),
        )
        .await
        .unwrap();
    let state_json: Value =
        serde_json::from_str(state_out.relay_encode()["text"].as_str().unwrap()).unwrap();
    assert!(
        state_json["initCaps"].get("elicitation").is_none()
            || state_json["initCaps"]["elicitation"].is_null(),
        "unattended client must not advertise elicitation capability: {state_json}"
    );

    // Even if server sends an unsolicited elicitation/create, client declines immediately without hanging.
    let elicit_out = tokio::time::timeout(
        Duration::from_secs(3),
        bridge.call_tool(
            "mcp__headless__ask_email",
            json!({}),
            CallOptions::default(),
        ),
    )
    .await
    .expect("unattended elicitation must decline immediately instead of hanging")
    .unwrap();
    let elicit_json: Value =
        serde_json::from_str(elicit_out.relay_encode()["text"].as_str().unwrap()).unwrap();
    assert_eq!(elicit_json["ok"], true);
    assert_eq!(elicit_json["elicitRes"]["action"], "decline");

    bridge.disconnect_all().await;
}

/// Minimal loopback HTTP+SSE server implementing the legacy 2024-11-05 MCP
/// HTTP+SSE transport over `tokio::net::TcpListener`.
async fn spawn_legacy_sse_server() -> (
    u16,
    Arc<Mutex<Vec<(String, String, Option<String>)>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen_requests: Arc<Mutex<Vec<(String, String, Option<String>)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let sse_tx: Arc<Mutex<Option<mpsc::UnboundedSender<String>>>> = Arc::new(Mutex::new(None));
    let catalog_phase: Arc<std::sync::atomic::AtomicU64> =
        Arc::new(std::sync::atomic::AtomicU64::new(1));

    let seen_clone = seen_requests.clone();
    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let seen = seen_clone.clone();
            let sse_tx = sse_tx.clone();
            let phase = catalog_phase.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stream);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_owned();
                let path = parts.next().unwrap_or_default().to_owned();

                let mut headers = BTreeMap::new();
                let mut content_len: usize = 0;
                loop {
                    let mut hline = String::new();
                    if reader.read_line(&mut hline).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let trimmed = hline.trim();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        let key = k.trim().to_ascii_lowercase();
                        let val = v.trim().to_owned();
                        if key == "content-length" {
                            content_len = val.parse().unwrap_or(0);
                        }
                        headers.insert(key, val);
                    }
                }
                let auth = headers.get("authorization").cloned();
                seen.lock()
                    .unwrap()
                    .push((method.clone(), path.clone(), auth));

                if method == "GET" && path == "/mcp/sse" {
                    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
                    *sse_tx.lock().unwrap() = Some(tx);
                    let mut stream = reader.into_inner();
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n\
                                event: endpoint\r\ndata: /mcp/messages?sessionId=s42\r\n\r\n";
                    if stream.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;
                    while let Some(frame) = rx.recv().await {
                        if stream.write_all(frame.as_bytes()).await.is_err() {
                            break;
                        }
                        let _ = stream.flush().await;
                    }
                    return;
                }

                if method == "POST" && path == "/mcp/messages?sessionId=s42" {
                    let mut body = vec![0u8; content_len];
                    if content_len > 0 && reader.read_exact(&mut body).await.is_err() {
                        return;
                    }
                    let msg: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let mut stream = reader.into_inner();
                    let _ = stream
                        .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    let _ = stream.flush().await;

                    let tx_opt = sse_tx.lock().unwrap().clone();
                    let Some(tx) = tx_opt else { return };
                    let send_sse = |payload: Value| {
                        let _ = tx.send(format!("event: message\ndata: {payload}\n\n"));
                    };

                    if msg.get("id").is_none() {
                        return;
                    }
                    let id = msg["id"].clone();
                    let rpc_method = msg["method"].as_str().unwrap_or_default();
                    let params = &msg["params"];
                    match rpc_method {
                        "initialize" => send_sse(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": "2024-11-05",
                                "capabilities": {
                                    "tools": {"listChanged": true},
                                    "resources": {},
                                    "prompts": {},
                                },
                                "serverInfo": {"name": "legacy-sse-mock", "version": "0.9.0"}
                            }
                        })),
                        "tools/list" => {
                            let mut tools = vec![
                                json!({"name": "ping_sse", "description": "Ping over SSE", "inputSchema": {"type": "object", "properties": {}}, "annotations": {"readOnlyHint": true}}),
                                json!({"name": "add_v2", "description": "Emit tools/list_changed over SSE", "inputSchema": {"type": "object", "properties": {}}}),
                            ];
                            if phase.load(std::sync::atomic::Ordering::SeqCst) >= 2 {
                                tools.push(json!({"name": "sse_v2_tool", "description": "Live tool added over SSE", "inputSchema": {"type": "object", "properties": {"msg": {"type": "string"}}}, "annotations": {"readOnlyHint": true}}));
                            }
                            send_sse(
                                json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools}}),
                            );
                        }
                        "resources/list" => send_sse(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"resources": [{"uri": "sse://doc/1", "name": "doc-1"}]}
                        })),
                        "resources/read" => send_sse(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"contents": [{"uri": params["uri"], "mimeType": "text/plain", "text": "sse-body"}]}
                        })),
                        "prompts/list" => send_sse(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"prompts": [{"name": "greet", "description": "Greeting prompt"}]}
                        })),
                        "prompts/get" => send_sse(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"messages": [{"role": "user", "content": {"type": "text", "text": "hello-over-sse"}}]}
                        })),
                        "tools/call" => {
                            let name = params["name"].as_str().unwrap_or_default();
                            if let Some(tok) = params.pointer("/_meta/progressToken").cloned() {
                                send_sse(json!({
                                    "jsonrpc": "2.0",
                                    "method": "notifications/progress",
                                    "params": {"progressToken": tok, "progress": 1.0, "total": 1.0, "message": "sse-step"}
                                }));
                            }
                            match name {
                                "ping_sse" => send_sse(json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {"content": [{"type": "text", "text": "pong-sse"}]}
                                })),
                                "add_v2" => {
                                    phase.store(2, std::sync::atomic::Ordering::SeqCst);
                                    send_sse(json!({
                                        "jsonrpc": "2.0",
                                        "method": "notifications/tools/list_changed",
                                        "params": {}
                                    }));
                                    send_sse(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {"content": [{"type": "text", "text": "v2-pushed"}]}
                                    }));
                                }
                                "sse_v2_tool" => {
                                    let m = params["arguments"]["msg"].as_str().unwrap_or("");
                                    send_sse(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {"content": [{"type": "text", "text": format!("sse-v2:{m}")}]}
                                    }));
                                }
                                _ => send_sse(json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": {"code": -32601, "message": "unknown tool"}
                                })),
                            }
                        }
                        _ => send_sse(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32601, "message": format!("unknown method {rpc_method}")}
                        })),
                    }
                }
            });
        }
    });
    (port, seen_requests, handle)
}

#[tokio::test]
async fn legacy_http_sse_transport_end_to_end_over_loopback_tcp() {
    let scratch = tempfile::tempdir().unwrap();
    let (port, seen_requests, server_task) = spawn_legacy_sse_server().await;
    let binding = InteractiveBinding::with_replies(Vec::new());
    let hooks = RecordingHooks::new();
    let connector = make_connector(&scratch, binding.clone());
    let bridge = Bridge::new(Some(11), connector, hooks.clone())
        .with_binding(binding.clone())
        .shared();
    bridge.start_maintenance();

    let tools = bridge
        .connect_server(
            "legacy_sse",
            json!({
                "transport": "sse",
                "url": format!("http://127.0.0.1:{port}/mcp/sse"),
                "headers": {"Authorization": "Bearer ${SSE_TOK}"},
                "env": {"SSE_TOK": "sse-secret-token"},
            }),
        )
        .await
        .expect("legacy HTTP+SSE connect must succeed");
    assert_eq!(tools, vec!["ping_sse", "add_v2"]);

    // Tool call + progress notifications over SSE.
    let ping = bridge
        .call_tool(
            "mcp__legacy_sse__ping_sse",
            json!({}),
            CallOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(ping.relay_encode()["text"], "pong-sse");
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if !hooks.progress.lock().unwrap().is_empty() {
                break;
            }
            hooks.notify.notified().await;
        }
    })
    .await
    .expect("expected SSE progress notification");
    assert_eq!(hooks.progress.lock().unwrap()[0].1["message"], "sse-step");

    // Resources & Prompts over SSE.
    let res_list = bridge.list_resources("legacy_sse").await.unwrap();
    assert_eq!(res_list[0]["uri"], "sse://doc/1");
    let res_body = bridge
        .read_resource("legacy_sse", "sse://doc/1")
        .await
        .unwrap();
    assert_eq!(res_body["contents"][0]["text"], "sse-body");
    let prompt_list = bridge.list_prompts("legacy_sse").await.unwrap();
    assert_eq!(prompt_list[0]["name"], "greet");
    let prompt_body = bridge
        .get_prompt("legacy_sse", "greet", None)
        .await
        .unwrap();
    assert_eq!(
        prompt_body["messages"][0]["content"]["text"],
        "hello-over-sse"
    );

    // Mid-session tools/list_changed over SSE adds sse_v2_tool and makes it immediately callable!
    let gen_before = bridge.tool_catalog_generation();
    bridge
        .call_tool("mcp__legacy_sse__add_v2", json!({}), CallOptions::default())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if bridge.tool_catalog_generation() > gen_before {
                break;
            }
            hooks.notify.notified().await;
        }
    })
    .await
    .expect("expected live SSE tools/list_changed refresh");
    let v2 = bridge
        .call_tool(
            "mcp__legacy_sse__sse_v2_tool",
            json!({"msg": "hello"}),
            CallOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(v2.relay_encode()["text"], "sse-v2:hello");

    // Verify custom header forwarded on BOTH GET /mcp/sse and POST /mcp/messages?sessionId=s42,
    // AND every outbound HTTP request went through NetworkClient route authority!
    let reqs = seen_requests.lock().unwrap().clone();
    assert!(reqs.iter().any(|(m, p, a)| {
        m == "GET" && p == "/mcp/sse" && a.as_deref() == Some("Bearer sse-secret-token")
    }));
    assert!(reqs.iter().any(|(m, p, a)| {
        m == "POST"
            && p == "/mcp/messages?sessionId=s42"
            && a.as_deref() == Some("Bearer sse-secret-token")
    }));
    let routed_urls = binding.network_queries.lock().unwrap().clone();
    assert!(routed_urls.iter().any(|u| u.ends_with("/mcp/sse")));
    assert!(routed_urls
        .iter()
        .any(|u| u.ends_with("/mcp/messages?sessionId=s42")));
    assert!(binding
        .network_reports
        .lock()
        .unwrap()
        .iter()
        .all(|(_, ok)| *ok));

    bridge.stop_maintenance();
    bridge.disconnect_all().await;
    server_task.abort();
}

#[test]
fn validate_elicitation_form_content_enforces_primitive_schema_constraints() {
    let schema = json!({
        "type": "object",
        "properties": {
            "email": {"type": "string", "format": "email", "minLength": 5},
            "retries": {"type": "integer", "minimum": 1, "maximum": 5},
            "confirm": {"type": "boolean"},
            "env": {"type": "string", "enum": ["dev", "prod"]},
            "tags": {"type": "array", "minItems": 1, "items": {"type": "string", "enum": ["a", "b"]}}
        },
        "required": ["email", "confirm"],
        "additionalProperties": false
    });

    assert!(validate_elicitation_form_content(
        &schema,
        &json!({"email": "a@b.co", "retries": 3, "confirm": true, "env": "prod", "tags": ["a"]})
    )
    .is_ok());

    assert!(validate_elicitation_form_content(&schema, &json!("not-object")).is_err());
    assert!(validate_elicitation_form_content(&schema, &json!({"email": "a@b.co"})).is_err());
    assert!(validate_elicitation_form_content(
        &schema,
        &json!({"email": "bad-email", "confirm": true})
    )
    .is_err());
    assert!(validate_elicitation_form_content(
        &schema,
        &json!({"email": "a@b.co", "confirm": true, "retries": 99})
    )
    .is_err());
    assert!(validate_elicitation_form_content(
        &schema,
        &json!({"email": "a@b.co", "confirm": true, "env": "qa"})
    )
    .is_err());
    assert!(validate_elicitation_form_content(
        &schema,
        &json!({"email": "a@b.co", "confirm": true, "extra": 1})
    )
    .is_err());
    assert!(validate_elicitation_form_content(
        &schema,
        &json!({"email": "a@b.co", "confirm": true, "tags": ["z"]})
    )
    .is_err());
}
