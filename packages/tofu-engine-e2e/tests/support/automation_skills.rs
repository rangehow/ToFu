//! Exercise complete skill bytes and scoped activation through both real authorities.
use super::*;
use std::os::unix::fs::PermissionsExt;

#[test]
#[ignore = "requires Node for the installed metadata fixture"]
fn skill_inventory_activates_and_supplies_exact_agent_material_on_both_stores() {
    for sqlite in [true, false] {
        exercise(sqlite);
    }
}

fn exercise(sqlite: bool) {
    const TOKEN: &str = "tofu_live_native_skill_inventory_fixture";
    const OBJECTIVE: &str = "Use the approved skill reference";
    const DEFINITION: &str = "/api/v4/automations/definitions/native-skill-inventory";
    const RUNS: &str = "/api/v4/automations/definitions/native-skill-inventory/runs";
    let root = unique_test_dir("native-automation-skills");
    let storage = root.join("storage.json");
    let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    let client = if let Some(db) = &db {
        db.write_storage_config(&storage);
        db.client()
    } else {
        sidecar.as_ref().unwrap().client(&storage)
    };
    let credential = json!({
        "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"inventory-owner","name":"Inventory fixture",
        "prefix":"tofu_live_","scopes":["automations:read","automations:manage","automations:execute","skills:read","skills:install","conversation.execute"],
        "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now_unix_ms() as f64/1000.0,
        "secret_hash":format!("{:x}",sha2::Sha256::digest(TOKEN)),
    });
    if let Some(sidecar) = &sidecar {
        sqlite_fixture_command(
            &sidecar.backend,
            "credential.create",
            "inventory-owner",
            credential,
        );
    } else {
        client
            .command(
                "credential.create",
                credential.as_object(),
                Some("inventory-owner"),
                None,
            )
            .unwrap();
    }

    let data = root.join("data");
    let cfg = data.join("config");
    let bin = root.join("bin");
    for directory in [&cfg, &bin] {
        fs::create_dir_all(directory).unwrap();
    }
    fs::write(
        cfg.join("server_config.json"),
        br#"{"model_defaults":{"default_model":"gpt-4.1"}}"#,
    )
    .unwrap();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let requests = Arc::clone(&observed);
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        let messages = request["messages"].as_array().unwrap();
        let first = messages.last().unwrap()["content"] == OBJECTIVE;
        let forbidden = messages.iter().any(|message| {
            message["content"]
                .as_str()
                .is_some_and(|text| text.contains("Request an undeclared tool"))
        });
        requests.lock().unwrap().push(request);
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        let delta = if first {
            let tool = if forbidden {
                "mcp__foreign__write"
            } else {
                "mcp__owned__read"
            };
            sse_tool_call("scoped-mcp-read", tool, r#"{"record":"reference"}"#)
        } else {
            sse_text("Confirmed the approved reference")
        };
        sse_chunk(&mut socket, &delta).unwrap();
        sse_chunk(&mut socket, "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":140,\"completion_tokens\":5,\"total_tokens\":145}}\n\n").unwrap();
        sse_chunk(
            &mut socket,
            &(sse_finish(if first { "tool_calls" } else { "stop" }) + "data: [DONE]\n\n"),
        )
        .unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    let provider_url = provider.base_url();
    if let Some(sidecar) = &sidecar {
        seed_sql_fixture_model_route(&sidecar.backend, &cfg, &provider_url);
    }
    let repack = |reference: &str| {
        use tofu_research::zip_util::{build_deterministic_zip, ZipEntryOut};
        const GUIDE: &str = "---\nname: fixture-skill\ndescription: Owned package from the metadata fixture\nversion: '1'\n---\nRead the complete reference.\n";
        let entries =
            [("SKILL.md", GUIDE), ("reference.txt", reference)].map(|(name, text)| ZipEntryOut {
                name: name.into(),
                data: text.as_bytes().to_vec(),
                compress_deflate: false,
                create_system: 3,
                external_attr: 0o100600 << 16,
            });
        let candidate = cfg.join("provider-next.zip");
        fs::write(&candidate, build_deterministic_zip(&entries).unwrap()).unwrap();
        fs::rename(candidate, cfg.join("provider.zip")).unwrap();
    };
    repack("First complete reference.");
    let cli = bin.join("mtskills");
    fs::write(&cli, r#"
const args = process.argv.slice(2);
if (args[0] !== 'search' || args[1] !== 'fixture-skill' || args[args.indexOf('--env') + 1] !== 'test'
    || args[args.indexOf('--token') + 1] !== 'synthetic-skill-source-token') process.exit(21);
console.log(JSON.stringify({items:[{name:'fixture-skill',id:'owned-skill-package'}]}));
"#).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    let mcp = bin.join("tofu-mcp-host.mjs");
    fs::write(&mcp, r#"#!/usr/bin/env node
import { appendFileSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { createHash } from 'node:crypto';
import { createInterface } from 'node:readline';
const argv = process.argv;
const config = argv[argv.indexOf('--native-network-config') + 1];
if (argv[argv.indexOf('--native-network-owner') + 1] !== '7') process.exit(22);
for await (const line of createInterface({input:process.stdin})) {
  const { id, method, params } = JSON.parse(line);
  if (params.owner_user_id !== 7) process.exit(22);
  if (method === 'native_automation_mcp_catalog') {
    if (JSON.stringify(params.servers) !== '["owned"]') process.exit(26);
    const definition = {type:'function',function:{name:'mcp__owned__read',description:'Read one owned reference',parameters:{type:'object'}}};
    console.log(JSON.stringify({id,result:[{server:'owned',definition,proof:'a'.repeat(64)}]}));
    continue;
  }
  if (method === 'native_automation_mcp_read') {
    appendFileSync(join(config, 'calls.log'), params.name + '\n');
    if (params.name !== 'mcp__owned__read' || params.proof !== 'a'.repeat(64) || params.arguments.record !== 'reference') process.exit(27);
    console.log(JSON.stringify({id,result:{text:'Scoped MCP reference received',is_error:false}}));
    continue;
  }
  if (params.owner_user_id !== 7 || params.environment !== 'test') process.exit(23);
  if (method === 'native_skill_metadata_admit') {
    if ('credential' in params) process.exit(24);
    console.log(JSON.stringify({id,result:{direct:true}}));
    continue;
  }
  if (method !== 'native_skill_archive' || params.source_id !== 'owned-skill-package'
      || params.credential !== 'synthetic-skill-source-token'
      || !/^engine-[0-9]+-[0-9]+\/[a-f0-9]{12}(?:-[0-9]+)?\/skill-source-[A-Za-z0-9]{6}$/.test(params.stage)) process.exit(25);
  const archive = readFileSync(join(config,'provider.zip'));
  const destination = join(dirname(config),'automation-skill-transfers',params.stage,'archive.zip');
  writeFileSync(destination, archive, {flag:'wx',mode:0o600});
  console.log(JSON.stringify({id,result:{bytes:archive.length,sha256:createHash('sha256').update(archive).digest('hex')}}));
}
"#).unwrap();
    fs::set_permissions(&mcp, fs::Permissions::from_mode(0o755)).unwrap();

    let http = ComposedHttp::start(&root, &storage);
    let source = http.request("PUT", "/api/v4/automations/skill-source", TOKEN, Some(json!({
        "requestId":"publish-fixture-source","expectedRevision":0,"environment":"test","active":true,
        "credential":"synthetic-skill-source-token",
    })), 200);
    assert_eq!(source["data"]["credentialConfigured"], true);
    let definition = http.request("PUT", DEFINITION, TOKEN, Some(json!({
        "requestId":"publish-fixture-inventory","expectedRevision":0,"definition":{
            "schemaVersion":1,"id":"native-skill-inventory","name":"Verify owned skill inventory","enabled":true,
            "trigger":{"kind":"manual"},"steps":[
                {"id":"check","action":"skills.check","after":[],"arguments":{
                    "provider":"mtskills","names":["fixture-skill"],"initialize":"process"}},
                {"id":"activate","action":"skills.activate","after":["check"],
                    "when":{"source":{"from":"steps/check","pointer":"/changed"},"operator":"eq","value":true},
                    "arguments":{"snapshotId":{"$source":{"from":"steps/check","pointer":"/snapshotId"}}}},
                {"id":"agent","action":"agent.run","after":["activate"],
                    "when":{"source":{"from":"steps/check","pointer":"/changed"},"operator":"eq","value":true},
                    "arguments":{"objective":OBJECTIVE,"conversationPolicy":"new","targetMcpIds":["owned"],
                        "skillSnapshotId":{"$source":{"from":"steps/activate","pointer":"/snapshotId"}}}},
                {"id":"verify","action":"result.verify","after":["agent"],
                    "when":{"source":{"from":"steps/check","pointer":"/changed"},"operator":"eq","value":true},
                    "arguments":{"resultRef":{"$source":{"from":"steps/agent","pointer":"/resultRef"}},
                        "checks":[{"kind":"mcp_contract","id":"mcp__owned__read"}]}},
            ],"policy":{"maxRuntimeSeconds":120,"maxModelTokens":2048,"overlap":"serialize","permissionMode":"auto","maxStepAttempts":1},
        }
    })), 200);
    let stderr_path = root.join("resident.stderr");
    let parent_path = std::env::var_os("PATH").unwrap();
    let path =
        std::env::join_paths([bin].into_iter().chain(std::env::split_paths(&parent_path))).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_tofu-engine-e2e-host"));
    if !sqlite {
        command.args([
            "serve",
            "--provider-base-url",
            &provider_url,
            "--storage-config",
        ]);
    } else {
        command.args(["serve", "--storage-config"]);
    }
    let mut child = command
        .arg(&storage)
        .arg("--data-root")
        .arg(&data)
        .arg("--control-file")
        .arg(root.join("control.json"))
        .arg("--mcp-host-bin")
        .arg(mcp)
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(File::create(&stderr_path).unwrap()))
        .spawn()
        .unwrap();
    let readiness = wait_for_ready_line(&mut child, &stderr_path);
    let resident = ResidentChild {
        child,
        readiness,
        stderr_path: stderr_path.clone(),
    };

    let run = |request_id, expected| {
        let accepted = http.request(
            "POST",
            RUNS,
            TOKEN,
            Some(json!({
                "requestId":request_id,"expectedRevision":definition["data"]["revision"],
            })),
            200,
        );
        wait_until("paired skill inventory settles", || {
            let path = format!(
                "/api/v4/automations/runs/{}",
                accepted["data"]["id"].as_str().unwrap()
            );
            let value = http.request("GET", &path, TOKEN, None, 200);
            let run = &value["data"];
            if run["status"] == "failed" && expected != "failed" {
                panic!(
                    "sqlite={sqlite} {value}\n{}",
                    fs::read_to_string(&stderr_path).unwrap_or_default()
                );
            }
            if run["status"] == "succeeded" || run["status"] == "failed" {
                assert_eq!(run["status"], expected, "{run}");
                Some(run.clone())
            } else {
                None
            }
        })
    };
    let initial = run("initial-inventory", "succeeded");
    let first = &initial["steps"]["check"]["output"];
    assert_eq!(first["changed"], true);
    assert_eq!(first["baselineEstablished"], true);
    assert_eq!(initial["steps"]["activate"]["output"]["activated"], true);
    assert_eq!(initial["steps"]["agent"]["status"], "succeeded");
    assert_eq!(initial["steps"]["verify"]["output"]["passed"], true);
    let duplicate = run("unchanged-inventory", "succeeded");
    assert_eq!(
        duplicate["steps"]["check"]["output"]["snapshotId"],
        first["snapshotId"]
    );
    assert_eq!(duplicate["steps"]["check"]["output"]["changed"], false);
    assert_eq!(duplicate["steps"]["activate"]["status"], "skipped");
    assert_eq!(duplicate["steps"]["agent"]["status"], "skipped");
    assert_eq!(duplicate["steps"]["verify"]["status"], "skipped");
    repack("Updated complete reference.");
    let revised = run("changed-inventory", "succeeded");
    let changed = &revised["steps"]["check"]["output"];
    assert_eq!(changed["changed"], true);
    assert_ne!(changed["snapshotId"], first["snapshotId"]);
    assert_ne!(
        changed["revisions"][0]["digest"],
        first["revisions"][0]["digest"]
    );
    assert_eq!(
        revised["steps"]["activate"]["output"]["snapshotId"],
        changed["snapshotId"]
    );
    assert_eq!(revised["steps"]["activate"]["output"]["activated"], true);
    assert_eq!(revised["steps"]["agent"]["status"], "succeeded");
    let first_witness = initial["steps"]["verify"]["output"]["checks"][0]["evidenceRef"]
        .as_str()
        .unwrap();
    let revised_witness = revised["steps"]["verify"]["output"]["checks"][0]["evidenceRef"]
        .as_str()
        .unwrap();
    assert!(first_witness.starts_with("mcp-read:") && revised_witness.starts_with("mcp-read:"));
    assert_ne!(first_witness, revised_witness);
    repack("Request an undeclared tool");
    let refused = run("unselected-mcp-request", "failed");
    assert_eq!(refused["steps"]["agent"]["status"], "failed");
    assert_eq!(
        fs::read_to_string(cfg.join("calls.log")).unwrap(),
        "mcp__owned__read\nmcp__owned__read\n"
    );
    let observed = observed.lock().unwrap();
    assert_eq!(observed.len(), 5);
    for (requests, reference) in observed
        .iter()
        .take(4)
        .collect::<Vec<_>>()
        .as_chunks::<2>()
        .0
        .iter()
        .zip(["First complete reference.", "Updated complete reference."])
    {
        let request = requests[0];
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages.last().unwrap()["content"], OBJECTIVE);
        let context = messages.iter().find(|message| {
            message["role"] == "system"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains(reference))
        });
        assert!(
            context.is_some(),
            "The exact sealed skill reference reaches the provider"
        );
        let specs = request["tools"].as_array().unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0]["function"]["name"], "mcp__owned__read");
        assert!(requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| {
                message["role"] == "tool" && message["content"] == "Scoped MCP reference received"
            }));
        let completion_cap = |request: &Value| {
            request["max_completion_tokens"]
                .as_u64()
                .or_else(|| request["max_tokens"].as_u64())
                .unwrap()
        };
        assert!(completion_cap(requests[1]) < completion_cap(requests[0]));
    }
    let store = tofu_knowledge_studio::skills::automation_artifacts::SkillArtifactStore::open(
        data.canonicalize()
            .unwrap()
            .join("automation-skill-artifacts"),
        25 * 1024 * 1024,
        0,
    )
    .unwrap();
    let package = store
        .verified(
            OWNER_ID as i64,
            None,
            changed["revisions"][0]["digest"].as_str().unwrap(),
        )
        .unwrap();
    assert_eq!(
        fs::read_to_string(package.content_root.join("reference.txt")).unwrap(),
        "Updated complete reference."
    );
    let engines: Vec<_> = fs::read_dir(data.join("automation-skill-transfers"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(engines.len(), 1);
    let remaining: Vec<_> = fs::read_dir(&engines[0])
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(
        remaining,
        [".tofu-scratch.json"],
        "the transfer lease is released after every provider check"
    );
    resident.terminate_and_expect_clean_exit();
    drop(http);
    client.close();
    drop(sidecar);
    if let Some(db) = db {
        db.shutdown();
    }
    fs::remove_dir_all(root).unwrap();
}
