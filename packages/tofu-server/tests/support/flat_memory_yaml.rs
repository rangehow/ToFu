//! Existing Markdown memories keep their nested package metadata through edits.
use super::knowledge_batch_upload::json_response;
use super::*;

#[test]
fn merges_flat_memories_without_discarding_authored_policy() {
    const SHARED: &str = concat!(
        "---\n",
        "name: Merge source\n",
        "allow_implicit_invocation: false\n",
        "sensitive: true\n",
        "metadata:\n",
        "  openclaw:\n",
        "    requires:\n",
        "      tools: [fixture_tool]\n",
        "---\n",
        "Source body.\n",
    );
    let conflicting = SHARED.replace("fixture_tool", "other_tool");
    let authority = fake_authority();
    let server = start_server_with("native-flat-memory-merge", authority.port, |root, _| {
        let global = root.join("data/memories/global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("merge-a.md"), SHARED).unwrap();
        std::fs::write(global.join("merge-b.md"), SHARED).unwrap();
        std::fs::write(global.join("merge-conflict.md"), &conflicting).unwrap();
        std::fs::write(
            global.join("plain-sensitive.md"),
            "---\nname: Sensitive fixture\nsensitive: true\n---\nSensitive body.\n",
        )
        .unwrap();
        std::fs::write(global.join("plain-second.md"), "Second fixture.\n").unwrap();
    });
    let merge = |first, second, name| {
        request_with_body(
            server.address,
            "POST",
            "/api/v4/memory/merge",
            None,
            &json!({
                "memory_ids": [first, second],
                "scope": "global",
                "name": name,
                "body": "Merged fixture body."
            })
            .to_string(),
        )
    };
    let global = server.data_dir.join("memories/global");
    let denied = json_response(&merge("merge-a", "merge-conflict", "Merged fixture"), 409);
    assert_eq!(denied["code"], "memory_merge_policy_conflict");
    assert_eq!(
        std::fs::read_to_string(global.join("merge-a.md")).unwrap(),
        SHARED
    );
    assert_eq!(
        std::fs::read_to_string(global.join("merge-conflict.md")).unwrap(),
        conflicting
    );
    assert_eq!(std::fs::read_dir(&global).unwrap().count(), 5);

    let merged = json_response(&merge("merge-a", "merge-b", "Merged fixture"), 201);
    assert_eq!(merged["data"]["deleted_ids"], json!(["merge-a", "merge-b"]));
    assert_eq!(merged["data"]["failed_ids"], json!([]));
    let memory = &merged["data"]["merged_memory"];
    let id = memory["id"].as_str().unwrap();
    let detail = json_response(&get(server.address, &format!("/api/v4/memory/{id}")), 200);
    for record in [memory, &detail["data"]] {
        assert_eq!(record["sensitive"], true);
        assert_eq!(record["allow_implicit_invocation"], false);
        assert_eq!(record["requires_tools"], json!(["fixture_tool"]));
    }
    assert!(global.join("merge-conflict.md").is_file());
    assert_eq!(std::fs::read_dir(&global).unwrap().count(), 4);

    let plain = json_response(
        &merge(
            "plain-sensitive",
            "plain-second",
            "Merged sensitive fixture",
        ),
        201,
    );
    assert_eq!(plain["data"]["merged_memory"]["sensitive"], true);
    let id = plain["data"]["merged_memory"]["id"].as_str().unwrap();
    let detail = json_response(&get(server.address, &format!("/api/v4/memory/{id}")), 200);
    assert_eq!(detail["data"]["sensitive"], true);
    assert_eq!(std::fs::read_dir(&global).unwrap().count(), 3);
}

#[test]
fn flat_memory_writes_preserve_explicit_invocation_policy() {
    const ITEM: &str = "/api/v4/memory/legacy-tool-policy";
    const MARKDOWN: &str = concat!(
        "---\n",
        "name: Legacy policy\n",
        "enabled: true\n",
        "allow_implicit_invocation: false\n",
        "requires_tools: [legacy_fixture_tool]\n",
        "homepage: https://example.invalid/docs\n",
        "---\n",
        "Native fixture body.\n",
    );
    let authority = fake_authority();
    let server = start_server_with("native-flat-memory-policy", authority.port, |root, _| {
        let global = root.join("data/memories/global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("legacy-tool-policy.md"), MARKDOWN).unwrap();
    });
    let check_policy = |expected_enabled| {
        let row = json_response(&get(server.address, ITEM), 200);
        let row = &row["data"];
        assert_eq!(row["enabled"], expected_enabled);
        assert_eq!(row["allow_implicit_invocation"], false);
        assert_eq!(row["requires_tools"], json!(["legacy_fixture_tool"]));
        assert_eq!(row["homepage"], "https://example.invalid/docs");
    };
    check_policy(true);

    let edit = request_with_body(
        server.address,
        "PUT",
        ITEM,
        None,
        r#"{"description":"Edited fixture"}"#,
    );
    json_response(&edit, 200);
    check_policy(true);

    let toggle = request_with_body(
        server.address,
        "POST",
        &format!("{ITEM}/toggle"),
        None,
        r#"{"enabled":false}"#,
    );
    json_response(&toggle, 200);
    check_policy(false);
}

#[test]
fn lists_reads_and_toggles_flat_memory_with_nested_yaml() {
    const ITEM: &str = "/api/v4/memory/nested-metadata";
    const MARKDOWN: &str = "\
---
name: Nested memory
enabled: true
metadata:
  openclaw:
    requires:
      tools:
        - fixture_tool
---

Saved body.
";
    let authority = fake_authority();
    let server = start_server_with("native-flat-memory-yaml", authority.port, |root, _| {
        let global = root.join("data/memories/global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("nested-metadata.md"), MARKDOWN).unwrap();
    });
    let listing = get(server.address, "/api/v4/memory?scope=global&summary=true");
    let detail = get(server.address, ITEM);
    assert!(
        listing.starts_with("HTTP/1.1 200 ") && detail.starts_with("HTTP/1.1 200 "),
        "list: {listing}\ndetail: {detail}"
    );
    let list = json_response(&listing, 200);
    let row = list["data"]["memories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "nested-metadata")
        .unwrap();
    assert_eq!(row["requires_tools"], json!(["fixture_tool"]));
    assert!(row.get("body").is_none());
    let response = json_response(&detail, 200);
    assert_eq!(response["data"]["body"], "Saved body.");
    assert_eq!(response["data"]["requires_tools"], row["requires_tools"]);

    let toggle = request_with_body(
        server.address,
        "POST",
        &format!("{ITEM}/toggle"),
        None,
        r#"{"enabled":false}"#,
    );
    json_response(&toggle, 200);
    let updated = json_response(&get(server.address, ITEM), 200);
    assert_eq!(updated["data"]["enabled"], false);
    assert_eq!(updated["data"]["body"], "Saved body.");
    assert_eq!(updated["data"]["requires_tools"], json!(["fixture_tool"]));

    let edit = request_with_body(
        server.address,
        "PUT",
        ITEM,
        None,
        r#"{"description":"Changed summary"}"#,
    );
    json_response(&edit, 200);
    let edited = json_response(&get(server.address, ITEM), 200);
    assert_eq!(edited["data"]["description"], "Changed summary");
    assert_eq!(edited["data"]["requires_tools"], json!(["fixture_tool"]));
}
