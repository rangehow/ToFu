//! Entrypoint for the unified `tofu` CLI binary.

fn main() {
    let args: Vec<String> = std::env::args().collect();
    std::process::exit(tofu_cli::run(&args));
}
