//! Linux entry point for a locally admitted, sealed batch specification.

#[cfg(target_os = "linux")]
fn run() -> Result<std::process::ExitCode, String> {
    use std::path::PathBuf;
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "process-worker") {
        return tofu_runtime::process_supervisor::worker_main()
            .map(|()| std::process::ExitCode::SUCCESS)
            .map_err(|error| error.to_string());
    }
    let (spec, workdir) = match args.as_slice() {
        [spec] => (spec, PathBuf::from(".")),
        [spec, option, workdir] if option == "--workdir" => (spec, PathBuf::from(workdir)),
        _ => return Err("usage: tofu-job-runner SPEC.json [--workdir DIRECTORY]".into()),
    };
    let contents = std::fs::read(spec)
        .map_err(|error| format!("Cannot read the job specification: {error}"))?;
    let spec = serde_json::from_slice(&contents)
        .map_err(|error| format!("Invalid job specification: {error}"))?;
    let worker = std::env::current_exe().map_err(|error| error.to_string())?;
    let environment = std::env::vars_os()
        .map(|(name, value)| {
            let name = name
                .into_string()
                .map_err(|_| "Job launch environment requires UTF-8".to_owned())?;
            let value = value
                .into_string()
                .map_err(|_| "Job launch environment requires UTF-8".to_owned())?;
            Ok((name, value))
        })
        .collect::<Result<_, String>>()?;
    let result = tofu_environments::job_runner::run_job(&worker, &workdir, &spec, environment)?;
    let document = serde_json::to_string(&result).map_err(|error| error.to_string())?;
    println!("TOFU_JOB_RESULT={document}");
    Ok(if result.state == "succeeded" {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::FAILURE
    })
}

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    let result = run();
    #[cfg(not(target_os = "linux"))]
    let result: Result<std::process::ExitCode, String> =
        Err("The native batch process supervisor requires Linux".into());
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("tofu-job-runner: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
