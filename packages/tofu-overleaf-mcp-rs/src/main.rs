#[tokio::main]
async fn main() {
    if let Err(error) = tofu_overleaf_mcp::run_stdio().await {
        eprintln!("tofu-overleaf-mcp: {error}");
        std::process::exit(1);
    }
}
