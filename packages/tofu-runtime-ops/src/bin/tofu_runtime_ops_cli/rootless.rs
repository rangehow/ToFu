//! Native command-line binding for the rootless runtime verification owner.

use std::env;
use std::path::{Path, PathBuf};
use tofu_runtime_ops::rootless_vm::native_preflight;

pub(super) fn run(args: &[String]) -> Result<(), String> {
    let name = |index: usize| args[index].as_str();
    let os_error = |error: tofu_runtime_ops::error::OpsError| error.to_json_string();
    let report = match name(0) {
        "check-bootstrap-path" if args.len() == 3 => {
            native_preflight::validate_bootstrap_path(Path::new(name(1)), name(2))
                .map_err(os_error)?
        }
        "prepare-bootstrap-storage" if args.len() == 3 => {
            native_preflight::prepare_bootstrap_storage(Path::new(name(1)), name(2))
                .map_err(os_error)?
        }
        "--confinement-probe" if args.len() == 3 => {
            return native_preflight::confinement_probe(Path::new(name(1)), name(2))
                .map_err(os_error);
        }
        "--diskless-probe" if args.len() == 3 => {
            let supervisor = name(2)
                .parse()
                .map_err(|_| "Invalid diskless probe supervisor")?;
            return native_preflight::exec_diskless_probe(Path::new(name(1)), supervisor)
                .map_err(os_error);
        }
        "doctor" => {
            let mut checkout = None;
            let mut qemu = None;
            let mut qemu_img = None;
            let mut require_user_network = false;
            let mut options = args[1..].iter().map(String::as_str);
            while let Some(option) = options.next() {
                let target = match option {
                    "--checkout" => &mut checkout,
                    "--qemu" => &mut qemu,
                    "--qemu-img" => &mut qemu_img,
                    "--json" => continue,
                    "--require-user-network" => {
                        require_user_network = true;
                        continue;
                    }
                    other => return Err(format!("Unknown rootless QEMU doctor option {other}")),
                };
                let value = options
                    .next()
                    .filter(|value| !value.starts_with("--"))
                    .ok_or_else(|| format!("Missing value for {option}"))?;
                if target.replace(value).is_some() {
                    return Err(format!("Duplicate option {option}"));
                }
            }
            let checkout = checkout
                .map_or_else(env::current_dir, |path| Ok(PathBuf::from(path)))
                .map_err(|error| format!("Cannot resolve the checkout directory: {error}"))?;
            let report = native_preflight::doctor(&checkout, qemu, qemu_img).map_err(os_error)?;
            if require_user_network && report["user_network"] != true {
                return Err(
                    "The rootless QEMU runtime lacks the required restricted user networking"
                        .into(),
                );
            }
            report
        }
        _ => return Err("Expected a rootless VM command and its required arguments".into()),
    };
    println!("{report}");
    Ok(())
}
