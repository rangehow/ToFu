//! Installed skill metadata must remain readable through standalone Rust HTTP.
use super::knowledge_batch_upload::json_response;
use super::*;

const PATH: &str = "/api/v4/skills";
const SKILL: &str = "fixture-package-metadata";

#[test]
fn lists_nested_package_metadata() {
    let skill = visible_skill(
        "nested-skill-metadata",
        "---\nname: Nested fixture\nmetadata:\n  openclaw:\n    requires:\n      tools:\n        - fixture_tool\n---\n\nInstructions.\n",
        None,
    );
    assert_eq!(skill["name"], "Nested fixture");
    assert_eq!(skill["requires_tools"], json!(["fixture_tool"]));
}

#[test]
fn lists_sidecar_policy_without_an_explicit_frontmatter_override() {
    let skill = visible_skill(
        "skill-sidecar-policy",
        "---\nname: Sidecar fixture\n---\n\nInstructions.\n",
        Some("policy:\n  allow_implicit_invocation: false\n"),
    );
    assert_eq!(skill["name"], "Sidecar fixture");
    assert_eq!(skill["allow_implicit_invocation"], false);
}

#[test]
fn explicit_frontmatter_policy_takes_precedence_over_sidecar() {
    let skill = visible_skill(
        "skill-frontmatter-policy",
        "---\nname: Explicit fixture\nallow_implicit_invocation: true\n---\n\nInstructions.\n",
        Some("policy:\n  allow_implicit_invocation: false\n"),
    );
    assert_eq!(skill["allow_implicit_invocation"], true);
}

fn visible_skill(label: &str, markdown: &str, sidecar: Option<&str>) -> Value {
    let authority = fake_authority();
    let server = start_server_with(label, authority.port, |root, _| {
        let package = root.join("data/skills/users/1").join(SKILL);
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("SKILL.md"), markdown).unwrap();
        if let Some(policy) = sidecar {
            let agents = package.join("agents");
            std::fs::create_dir(&agents).unwrap();
            std::fs::write(agents.join("openai.yaml"), policy).unwrap();
        }
    });
    let body = json_response(&get(server.address, PATH), 200);
    body["data"]["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == SKILL)
        .unwrap()
        .clone()
}
