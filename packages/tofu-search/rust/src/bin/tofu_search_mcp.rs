//! Standalone pure-Rust stdio MCP server binary for `tofu-search` (zero CPython).

#![forbid(unsafe_code)]

use tofu_search_native::http_fetch::RuntimeConfig;
use tofu_search_native::mcp_server::run_stdio_mcp;

fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");
    if let Err(err) = rt.block_on(run_stdio_mcp(RuntimeConfig::from_env())) {
        eprintln!("tofu-search-mcp error: {err}");
        std::process::exit(1);
    }
}
