//! Pure-Rust CLI for `tofu-runtime-ops` rootless QEMU VM preflight & bootstrap.

#![forbid(unsafe_code)]

use std::env;
use std::process;

#[cfg(target_os = "linux")]
#[path = "tofu_runtime_ops_cli/rootless.rs"]
mod rootless;

const USAGE: &str = "\
tofu-runtime-ops-cli — pure-Rust rootless QEMU VM preflight and bootstrap CLI

USAGE:
  tofu-runtime-ops-cli rootless-vm doctor [--checkout PATH] [--qemu PATH] [--qemu-img PATH] [--json]
  tofu-runtime-ops-cli rootless-vm check-bootstrap-path <CHECKOUT> <PREFIX>
  tofu-runtime-ops-cli rootless-vm prepare-bootstrap-storage <CHECKOUT> <PREFIX>
";

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print!("{USAGE}");
        return;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("tofu-runtime-ops-cli {}", tofu_runtime_ops::VERSION);
        return;
    }
    let res: Result<(), String> = if args[0] == "rootless-vm"
        && args.get(1).is_some_and(|subcommand| {
            matches!(
                subcommand.as_str(),
                "doctor"
                    | "check-bootstrap-path"
                    | "prepare-bootstrap-storage"
                    | "--confinement-probe"
                    | "--diskless-probe"
            )
        }) {
        #[cfg(target_os = "linux")]
        {
            rootless::run(&args[1..])
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err("Rootless QEMU runtime checks require Linux".into())
        }
    } else {
        Err(format!("unknown subcommand: {}", args.join(" ")))
    };
    if let Err(err) = res {
        eprintln!("{err}");
        process::exit(1);
    }
}
