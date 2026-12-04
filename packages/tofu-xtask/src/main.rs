//! Authoring entry point for the OpenAPI operation table and endpoint index.

mod api_v1;
mod json;
mod names;
mod output;

use std::path::Path;
use std::process::ExitCode;

use output::Output;

fn run() -> Result<(), String> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let check = match args.as_slice() {
        [command] if command == "contracts" => false,
        [command, flag] if command == "contracts" && flag == "--check" => true,
        _ => return Err("usage: tofu-xtask contracts [--check]".into()),
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = std::fs::read_to_string(root.join(api_v1::CONTRACT))
        .map_err(|error| format!("{}: {error}", api_v1::CONTRACT))?;
    let contract = api_v1::load(&source)?;
    let rust = output::rustfmt(&root, api_v1::RUST_OUTPUT, api_v1::render_rust(&contract)?)?;
    let outputs = [
        Output::borrowed(api_v1::RUST_OUTPUT, rust),
        Output::borrowed(api_v1::INDEX_OUTPUT, api_v1::render_index(&contract)?),
    ];
    let changed = output::publish(&root, &outputs, check)?;
    if check && !changed.is_empty() {
        return Err(format!(
            "stale HTTP contract artifacts:\n{}",
            changed.join("\n")
        ));
    }
    for path in changed {
        println!("generated {path}");
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
