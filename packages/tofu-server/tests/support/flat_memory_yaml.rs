//! Existing Markdown memories keep their nested package metadata through edits.
use super::knowledge_batch_upload::json_response;
use super::*;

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
