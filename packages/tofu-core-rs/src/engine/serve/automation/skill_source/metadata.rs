//! Private, bounded transport for the installed mtskills metadata commands.
use super::*;
use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tofu_knowledge_studio::skills::automation_cli;

const BOOTSTRAP: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../lib/skills/automation/mtskills_metadata.mjs"
));

pub(super) fn search(
    node: &Path,
    cli: &Path,
    scratch: &Path,
    source: &Source,
    name: &str,
    cancel: &CancelToken,
) -> Result<Value, String> {
    let policy = provider_policy();
    let args = checked(automation_cli::op_validate_search_name(
        &json!({"name":name,"policy":policy}),
    ))?;
    let metadata = invoke(node, cli, scratch, source, &args["args"], cancel)?;
    let matched = checked(automation_cli::op_extract_search_result(&json!({
        "name":name,"value":metadata,"policy":policy,
    })))?;
    Ok(matched["result"].clone())
}

fn checked(value: tofu_knowledge_studio::error::StudioResult<Value>) -> Result<Value, String> {
    let value = value.map_err(|_| "The skill metadata response could not be validated")?;
    if value["ok"] == true {
        Ok(value)
    } else {
        Err(value["message"]
            .as_str()
            .unwrap_or("The skill metadata response was rejected")
            .into())
    }
}

fn invoke(
    node: &Path,
    cli: &Path,
    scratch: &Path,
    source: &Source,
    args: &Value,
    cancel: &CancelToken,
) -> Result<Value, String> {
    let limits = &provider_policy()["metadata"];
    let deadline = Instant::now()
        + Duration::from_secs(
            limits["timeoutSeconds"]
                .as_u64()
                .expect("metadata deadline"),
        );
    let output_limit = limits["maximumOutputBytes"]
        .as_u64()
        .expect("metadata output bound") as usize;
    let cadence = Duration::from_secs_f64(
        limits["pollSeconds"]
            .as_f64()
            .expect("metadata observation cadence"),
    );
    if cancel.is_cancelled() {
        return Err("The skill metadata request was cancelled".into());
    }
    let node = regular_path(node)?;
    let cli = regular_path(cli)?;
    let mut args = args
        .as_array()
        .cloned()
        .ok_or("Invalid skill metadata arguments")?;
    args.extend([json!("--env"), json!(source.environment)]);
    let input = json!({"cliPath":cli,"args":args,"token":source.token});
    let fd = unsafe { libc::memfd_create(c"tofu-skill-metadata".as_ptr(), libc::MFD_CLOEXEC) };
    if fd == -1 {
        return Err("The skill metadata credential descriptor is unavailable".into());
    }
    let mut input_file = unsafe { File::from_raw_fd(fd) };
    serde_json::to_writer(&mut input_file, &input)
        .map_err(|_| "Cannot prepare private skill metadata input")?;
    input_file
        .rewind()
        .map_err(|_| "Cannot rewind private skill metadata input")?;
    let home = private_home(scratch).map_err(|_| "Cannot prepare a private skill metadata home")?;
    let cache = home.join("tokens");
    let temporary = home.join("tmp");
    let mut stopped = true;
    let result = (|| {
        for path in [&cache, &temporary] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(path)
                .map_err(|_| "Cannot prepare skill metadata scratch")?;
        }
        let path = std::env::join_paths(
            node.parent()
                .into_iter()
                .chain([Path::new("/usr/bin"), Path::new("/bin")]),
        )
        .map_err(|_| "Invalid Node binary directory")?;
        let mut command = Command::new(&node);
        command
            .args(["--input-type=module", "--eval", BOOTSTRAP])
            .env_clear()
            .env("PATH", path)
            .env("HOME", &home)
            .env("TMPDIR", &temporary)
            .env("MTSKILLS_SSO_TOKEN_DIR", &cache)
            .env("MTSKILLS_DEBUG", "0")
            .current_dir(&home)
            .stdin(Stdio::from(input_file))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SAFETY: setsid is async-signal-safe and binds the entire spawned group to this child.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let mut child = command
            .spawn()
            .map_err(|_| "The installed skill metadata CLI could not start")?;
        let reply = collect(&mut child, deadline, cadence, output_limit, cancel);
        stopped = terminate(&mut child, cadence).is_ok();
        if !stopped {
            return Err("The skill metadata process group could not be verified as stopped".into());
        }
        reply
    })();
    // If the kernel cannot confirm that descendants stopped, their private home
    // stays isolated for process-lifetime cleanup.
    if stopped {
        let _ = fs::remove_dir_all(&home);
    }
    let stdout: Vec<u8> = result?;
    let raw = std::str::from_utf8(&stdout).map_err(|_| "Skill metadata returned invalid UTF-8")?;
    if raw.contains(&source.token) {
        return Err("Skill metadata returned private credential data".into());
    }
    let response = checked(automation_cli::op_parse_closed_json(
        &json!({"raw_text":raw}),
    ))?;
    let value = response["value"].clone();
    let mut children = vec![&value];
    while let Some(child) = children.pop() {
        match child {
            Value::String(text) if text.contains(&source.token) => {
                return Err("Skill metadata returned private credential data".into());
            }
            Value::Array(items) => children.extend(items),
            Value::Object(fields) => {
                if fields.keys().any(|key| key.contains(&source.token)) {
                    return Err("Skill metadata returned private credential data".into());
                }
                children.extend(fields.values());
            }
            _ => {}
        }
    }
    Ok(value)
}

fn regular_path(path: &Path) -> Result<PathBuf, String> {
    let path = path
        .canonicalize()
        .map_err(|_| "The installed skill metadata executable is unavailable")?;
    if !path.is_file() || path.to_str().is_none() {
        return Err("The installed skill metadata executable is unavailable".into());
    }
    Ok(path)
}

fn private_home(scratch: &Path) -> io::Result<PathBuf> {
    private_directory(scratch, "skill-metadata-XXXXXX")
}

pub(super) fn private_stage(scratch: &Path) -> io::Result<PathBuf> {
    private_directory(scratch, "skill-source-XXXXXX")
}

fn private_directory(scratch: &Path, template: &str) -> io::Result<PathBuf> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let path = scratch.canonicalize()?.join(template);
    let mut name = std::ffi::CString::new(path.as_os_str().as_bytes())?.into_bytes_with_nul();
    // SAFETY: the buffer is owned, NUL-terminated, and ends in the mkdtemp template.
    if unsafe { libc::mkdtemp(name.as_mut_ptr().cast()) }.is_null() {
        return Err(io::Error::last_os_error());
    }
    name.pop();
    Ok(PathBuf::from(std::ffi::OsString::from_vec(name)))
}

fn collect(
    child: &mut Child,
    deadline: Instant,
    cadence: Duration,
    limit: usize,
    cancel: &CancelToken,
) -> Result<Vec<u8>, String> {
    let mut stdout = child
        .stdout
        .take()
        .ok_or("Missing private skill metadata stdout")?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or("Missing private skill metadata stderr")?;
    let mut poll = [
        libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: stderr.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let streams: [&mut dyn Read; 2] = [&mut stdout, &mut stderr];
    let mut output = Vec::new();
    let mut length = 0usize;
    let mut chunk = [0; 8192];
    let pid = child.id();
    loop {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err("The skill metadata request was cancelled or reached its deadline".into());
        }
        if poll.iter().all(|pipe| pipe.fd == -1) {
            if let Some(success) = exited(pid)? {
                return success
                    .then_some(output)
                    .ok_or_else(|| "The skill metadata command failed".into());
            }
        }
        // SAFETY: poll points to the two valid descriptors in this stack array.
        let ready = unsafe {
            libc::poll(
                poll.as_mut_ptr(),
                poll.len() as libc::nfds_t,
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(cadence)
                    .as_millis() as libc::c_int,
            )
        };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err("The skill metadata pipes could not be read".into());
        }
        for (index, pipe) in poll
            .iter_mut()
            .enumerate()
            .filter(|(_, pipe)| pipe.revents != 0)
        {
            let count = streams[index]
                .read(&mut chunk)
                .map_err(|_| "The skill metadata pipes could not be read")?;
            if count == 0 {
                pipe.fd = -1;
                continue;
            }
            length += count;
            if length > limit {
                return Err("The skill metadata output exceeded its declared bound".into());
            }
            if index == 0 {
                output.extend_from_slice(&chunk[..count]);
            }
        }
    }
}

fn exited(pid: u32) -> Result<Option<bool>, String> {
    let mut status = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
    // WNOWAIT retains the leader's identity until all members are killed.
    let done = unsafe {
        libc::waitid(
            libc::P_PID,
            pid,
            &mut status,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if done < 0 {
        if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            return Ok(None);
        }
        return Err("The private skill metadata status could not be read".into());
    }
    Ok((unsafe { status.si_pid() } != 0)
        .then(|| status.si_code == libc::CLD_EXITED && unsafe { status.si_status() } == 0))
}

fn terminate(child: &mut Child, cadence: Duration) -> io::Result<()> {
    let pid = child.id() as libc::pid_t;
    let signal = unsafe { libc::kill(-pid, libc::SIGKILL) };
    if signal < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other(
            "Cannot signal the skill metadata process group",
        ));
    }
    let process_group = pid.to_string();
    let observed = loop {
        let entries = match fs::read_dir("/proc") {
            Ok(entries) => entries,
            Err(error) => break Err(error),
        };
        let live = entries.filter_map(Result::ok).any(|entry| {
            entry
                .file_name()
                .as_encoded_bytes()
                .iter()
                .all(u8::is_ascii_digit)
                && fs::read_to_string(entry.path().join("stat")).is_ok_and(|stat| {
                    automation_cli::stat_line_is_live_group_member(&stat, &process_group)
                })
        });
        if !live {
            break Ok(());
        }
        std::thread::sleep(cadence);
    };
    observed.and(child.wait().map(|_| ()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires the installed Node metadata runtime"]
    fn installed_metadata_runtime_keeps_owned_tokens_off_argv_and_bounds_output() {
        let path = std::env::var_os("PATH").unwrap();
        let node = std::env::split_paths(&path)
            .map(|dir| dir.join("node"))
            .find(|candidate| candidate.is_file())
            .expect("installed Node runtime");
        let scratch = private_home(&std::env::temp_dir()).unwrap();
        let cli = scratch.join("metadata-fixture.mjs");
        fs::write(&cli, r#"
import { readFileSync } from 'node:fs';
const args = process.argv.slice(2);
const token = args[args.indexOf('--token') + 1];
const name = args[1];
if (args[0] !== 'search' || args[args.indexOf('--env') + 1] !== 'test') process.exit(31);
if (token !== 'test-private-source-credential' || readFileSync('/proc/self/cmdline').includes(token)) process.exit(32);
if (name === 'leak') {
  const escaped = [...token].map(c => '\\u' + c.charCodeAt(0).toString(16).padStart(4, '0')).join('');
  console.log('{"value":"' + escaped + '"}');
} else if (name === 'flood') {
  process.stderr.write('z'.repeat(1024 * 1024));
} else {
  console.log(JSON.stringify({items:[{id:'source-123',name}]}));
}
"#).unwrap();
        let source = Source {
            revision: 1,
            environment: "test".into(),
            token: "test-private-source-credential".into(),
        };
        let cancel = CancelToken::new();
        assert_eq!(
            search(&node, &cli, &scratch, &source, "owned", &cancel).unwrap(),
            json!({"name":"owned","sourceId":"source-123"})
        );
        let leak = search(&node, &cli, &scratch, &source, "leak", &cancel).unwrap_err();
        assert_eq!(leak, "Skill metadata returned private credential data");
        let flood = search(&node, &cli, &scratch, &source, "flood", &cancel).unwrap_err();
        assert!(flood.contains("output exceeded"), "{flood}");
        assert_eq!(fs::read_dir(&scratch).unwrap().count(), 1);
        fs::remove_dir_all(scratch).unwrap();
    }
}
