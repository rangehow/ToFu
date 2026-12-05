//! Live smoke test: the packaged binary must start the pinned upstream child
//! and advertise both upstream project tools and the three lease tools.
//!
//! Ignored by default because it resolves `overleaf-mcp-plus` through `uvx`
//! (network on a cold cache). Run with:
//! `cargo test --test live_upstream -- --ignored --nocapture`.

use rmcp::ServiceExt;

#[tokio::test]
#[ignore = "resolves overleaf-mcp-plus through uvx; run explicitly"]
async fn live_binary_lists_upstream_and_lease_tools() {
    let command = tokio::process::Command::new(env!("CARGO_BIN_EXE_tofu-overleaf-mcp"));
    let transport = rmcp::transport::TokioChildProcess::new(command).unwrap();
    let client = ().serve(transport).await.unwrap();
    let tools = client.list_all_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
    for expected in [
        "compile_project",
        "download_pdf",
        "download_log",
        "paper_build_bundle",
        "paper_read_artifact",
        "paper_release_build",
    ] {
        assert!(
            names.contains(&expected),
            "missing {expected}; got {names:?}"
        );
    }
    client.cancel().await.unwrap();
}
