//! `tofu-node` — direct node binary (also accepts `tofu-node node <args>`).

fn main() -> std::process::ExitCode {
    tofu_node::cli::run(true)
}
