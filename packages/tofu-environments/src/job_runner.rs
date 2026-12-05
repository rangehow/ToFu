//! Execute an admitted local job with the shared native supervisor, then seal outputs.

use rustix::fs::{open, openat, Mode, OFlags};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};
use std::time::{Duration, Instant};
use tofu_ops_tools::environments::jobs::validate_job_spec_value;
use tofu_runtime::process_supervisor::{execute_with_output_limit, Request};

#[derive(Serialize)]
pub struct JobResult {
    pub state: &'static str,
    pub exit_code: Option<i64>,
    pub error: Option<&'static str>,
    pub elapsed_seconds: f64,
    pub outputs: Vec<OutputReceipt>,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Serialize)]
pub struct OutputReceipt {
    pub name: String,
    pub bytes: u64,
    pub sha256: String,
}

pub(crate) const DIRECTORY_FLAGS: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
// The batch runner observes the exact wall deadline at the retained 100 ms watchdog interval.
const DEADLINE_OBSERVATION_INTERVAL: Duration = Duration::from_millis(100);

pub fn run_job(
    worker: &Path,
    workdir: &Path,
    spec: &Value,
    environment: BTreeMap<String, String>,
) -> Result<JobResult, String> {
    let spec = validate_job_spec_value(spec).map_err(|error| error.to_string())?;
    let args = spec["command"]
        .as_array()
        .ok_or("Job requires explicit argv")?;
    let argv: Vec<_> = args
        .iter()
        .map(|arg| arg.as_str().map(str::to_owned))
        .collect::<Option<_>>()
        .ok_or("Job requires explicit argv")?;
    let (executable, arguments) = argv.split_first().ok_or("Job requires explicit argv")?;
    let timeout = Duration::from_secs(
        spec["limits"]["runtime_seconds"]
            .as_u64()
            .ok_or("Invalid job deadline")?,
    );
    let maximum = spec["limits"]["result_bytes"]
        .as_u64()
        .and_then(|bytes| usize::try_from(bytes).ok())
        .ok_or("Invalid job output allowance")?;
    let names = spec["outputs"]
        .as_array()
        .ok_or("Invalid job output paths")?;
    let names = validate_outputs(names)?;
    let root = workdir
        .canonicalize()
        .map_err(|_| "Job working directory is unavailable")?;
    let directory = open(&root, DIRECTORY_FLAGS, Mode::empty())
        .map_err(|_| "Job working directory is unavailable")?;
    let started = Instant::now();
    let deadline = started.checked_add(timeout).ok_or("Invalid job deadline")?;
    let launched = execute_with_output_limit(
        worker,
        &Request {
            executable: executable.clone(),
            arguments: arguments.to_vec(),
            directory: root,
            environment,
            stdout_bytes: maximum,
            stderr_bytes: maximum,
            timeout,
            termination_grace: Duration::ZERO,
            poll_interval: DEADLINE_OBSERVATION_INTERVAL,
            config_bytes: usize::MAX - 1,
            limits: None,
        },
        maximum,
        || Instant::now() >= deadline,
    )
    .map_err(|error| format!("Job execution could not be verified: {error:?}"))?;
    let metadata = &launched.metadata;
    let exit_code = metadata["exit_code"]
        .as_i64()
        .or_else(|| metadata["signal"].as_i64().map(|signal| -signal));
    let mut error = if metadata["timed_out"] == true || metadata["cancelled"] == true {
        Some("runtime_limit")
    } else if metadata["output_limit"] == true {
        Some("result_limit")
    } else {
        None
    };
    let mut outputs = Vec::new();
    let mut remaining = maximum - launched.stdout.len() - launched.stderr.len();
    if error.is_none() && exit_code == Some(0) {
        for (name, segments) in names {
            match seal_output(&directory, &segments, name, &mut remaining, deadline) {
                Ok(receipt) => outputs.push(receipt),
                Err(problem) => {
                    error = Some(problem);
                    break;
                }
            }
        }
    }
    Ok(JobResult {
        state: if error.is_none() && exit_code == Some(0) {
            "succeeded"
        } else {
            "failed"
        },
        exit_code,
        error,
        elapsed_seconds: started.elapsed().as_secs_f64(),
        outputs,
        stdout: String::from_utf8_lossy(&launched.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&launched.stderr).into_owned(),
    })
}

pub(crate) fn validate_outputs(
    names: &[Value],
) -> Result<Vec<(&str, Vec<&std::ffi::OsStr>)>, String> {
    let mut seen = HashSet::new();
    names
        .iter()
        .map(|name| {
            let name = name
                .as_str()
                .filter(|name| !name.contains(['\\', '\0']))
                .ok_or("Invalid job output path")?;
            let segments = Path::new(name)
                .components()
                .map(|component| match component {
                    Component::Normal(segment) => Ok(segment),
                    _ => Err("Invalid job output path".to_owned()),
                })
                .collect::<Result<Vec<_>, _>>()?;
            if segments.is_empty() || !seen.insert(segments.clone()) {
                return Err("Job output paths must be distinct relative paths".into());
            }
            Ok((name, segments))
        })
        .collect()
}

fn seal_output(
    root: &rustix::fd::OwnedFd,
    segments: &[&std::ffi::OsStr],
    name: &str,
    remaining: &mut usize,
    deadline: Instant,
) -> Result<OutputReceipt, &'static str> {
    let classify = |error| {
        if error == rustix::io::Errno::NOENT {
            "missing_output"
        } else {
            "invalid_output"
        }
    };
    let (last, parents) = segments.split_last().ok_or("invalid_output")?;
    let mut directory = root.try_clone().map_err(|_| "invalid_output")?;
    for parent in parents {
        directory =
            openat(&directory, *parent, DIRECTORY_FLAGS, Mode::empty()).map_err(classify)?;
    }
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut file = File::from(openat(&directory, *last, flags, Mode::empty()).map_err(classify)?);
    let metadata = file.metadata().map_err(|_| "invalid_output")?;
    if !metadata.is_file() {
        return Err("invalid_output");
    }
    let mut bytes = 0;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        if Instant::now() >= deadline {
            return Err("runtime_limit");
        }
        let count = buffer.len().min(remaining.saturating_add(1));
        let read = file
            .read(&mut buffer[..count])
            .map_err(|_| "invalid_output")?;
        if read == 0 {
            break;
        }
        *remaining = remaining.checked_sub(read).ok_or("result_limit")?;
        bytes += read as u64;
        digest.update(&buffer[..read]);
    }
    if Instant::now() >= deadline {
        return Err("runtime_limit");
    }
    let final_metadata = file.metadata().map_err(|_| "invalid_output")?;
    if bytes != metadata.len()
        || bytes != final_metadata.len()
        || (
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        ) != (
            final_metadata.mtime(),
            final_metadata.mtime_nsec(),
            final_metadata.ctime(),
            final_metadata.ctime_nsec(),
        )
    {
        return Err("invalid_output");
    }
    Ok(OutputReceipt {
        name: name.into(),
        bytes,
        sha256: format!("{:x}", digest.finalize()),
    })
}
