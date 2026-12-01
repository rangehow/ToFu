//! `tofu node` — the node CLI (argument-compatible with `python -m lib.desktop_agent`).

fn main() -> std::process::ExitCode {
    tofu_node::cli::run(false)
}
