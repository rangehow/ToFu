//! SSH/SFTP-style transport for machines with no Tofu client.
//!
//! The adapter uses the system OpenSSH client with a registered host, a
//! pinned known-hosts file, batch mode and strict host-key checking. Paths,
//! patterns and commands are base64 operands inside fixed shell scripts, so no
//! model-controlled byte is ever interpolated into shell syntax.
//!
//! Writes are version-checked before a same-directory temp file is renamed
//! over the target. A transport failure after the write is sent is `Unknown`,
//! never a silent replay.

use super::{TransportError, WorkspaceTransport, WriteResult};
use crate::access::{AccessKind, SshAccess};
use crate::error::{codes, FabricError, Result};
use crate::ids::{NodeId, ResourceId};
use crate::path::RootPath;
use crate::versioning::{FileVersion, VersionAuthority};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use std::io::Write;
use std::process::{Command, Stdio};

const EXIT_BAD_ARGUMENT: i32 = 90;
const EXIT_REMOTE_ERROR: i32 = 91;
const EXIT_WRITE_FAILED: i32 = 92;
const EXIT_VERSION_CONFLICT: i32 = 42;
const EXIT_NOT_FOUND: i32 = 44;

const READ_SCRIPT: &str = r#"p=$(printf %s "$1" | base64 -d) || exit 90; exec cat -- "$p""#;

const STAT_SCRIPT: &str = r#"p=$(printf %s "$1" | base64 -d) || exit 90
if [ ! -e "$p" ]; then exit 44; fi
h=$(sha256sum -- "$p" 2>/dev/null | cut -d" " -f1)
[ -n "$h" ] || h=$(shasum -a 256 -- "$p" 2>/dev/null | cut -d" " -f1)
[ -n "$h" ] || exit 91
size=$(wc -c < "$p") || exit 91
m=$(stat -c %Y -- "$p" 2>/dev/null || stat -f %m -- "$p" 2>/dev/null) || exit 91
printf "%s %s %s\n" "$h" "$size" "$m""#;

const WRITE_SCRIPT: &str = r#"p=$(printf %s "$1" | base64 -d) || exit 90
want=$(printf %s "$2" | base64 -d) || exit 90
if [ -L "$p" ]; then printf "symlink_target_refused" >&2; exit 90; fi
if [ -e "$p" ]; then
  got=$(sha256sum -- "$p" 2>/dev/null | cut -d" " -f1)
  [ -n "$got" ] || got=$(shasum -a 256 -- "$p" 2>/dev/null | cut -d" " -f1)
else
  got=absent
fi
if [ -z "$want" ]; then
  [ "$got" = absent ] || { printf "version_conflict %s" "$got" >&2; exit 42; }
else
  [ "$want" = "$got" ] || { printf "version_conflict %s" "$got" >&2; exit 42; }
fi
d=$(dirname -- "$p") || exit 91
t="$d/.tofu-write.$$"
cat > "$t" || { rm -f -- "$t"; exit 91; }
[ -e "$p" ] && chmod --reference="$p" "$t" 2>/dev/null || true
mv -f -- "$t" "$p" || { rm -f -- "$t"; exit 92; }
h=$(sha256sum -- "$p" 2>/dev/null | cut -d" " -f1)
[ -n "$h" ] || h=$(shasum -a 256 -- "$p" 2>/dev/null | cut -d" " -f1)
size=$(wc -c < "$p") || exit 91
m=$(stat -c %Y -- "$p" 2>/dev/null || stat -f %m -- "$p" 2>/dev/null) || exit 91
printf "%s %s %s\n" "$h" "$size" "$m""#;

const GREP_SCRIPT: &str = r#"r=$(printf %s "$1" | base64 -d) || exit 90
pat=$(printf %s "$2" | base64 -d) || exit 90
exec grep -R -n --binary-files=without-match -e "$pat" -- "$r""#;

const RUN_SCRIPT: &str = r#"r=$(printf %s "$1" | base64 -d) || exit 90
c=$(printf %s "$2" | base64 -d) || exit 90
cd -- "$r" || exit 91
exec sh -c "$c""#;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", tag = "op")]
pub enum RemoteOp {
    ReadFile {
        path: String,
    },
    StatFile {
        path: String,
    },
    WriteFile {
        path: String,
        /// Expected content digest; `None` means the file must not exist.
        expected_sha256: Option<String>,
    },
    Grep {
        root: String,
        pattern: String,
    },
    Run {
        root: String,
        command: String,
    },
}

impl RemoteOp {
    fn script_and_args(&self) -> (String, Vec<String>, Option<Vec<u8>>) {
        match self {
            Self::ReadFile { path } => (
                READ_SCRIPT.to_string(),
                vec![BASE64.encode(path.as_bytes())],
                None,
            ),
            Self::StatFile { path } => (
                STAT_SCRIPT.to_string(),
                vec![BASE64.encode(path.as_bytes())],
                None,
            ),
            Self::WriteFile {
                path,
                expected_sha256,
            } => (
                WRITE_SCRIPT.to_string(),
                vec![
                    BASE64.encode(path.as_bytes()),
                    BASE64.encode(expected_sha256.as_deref().unwrap_or("").as_bytes()),
                ],
                None,
            ),
            Self::Grep { root, pattern } => (
                GREP_SCRIPT.to_string(),
                vec![
                    BASE64.encode(root.as_bytes()),
                    BASE64.encode(pattern.as_bytes()),
                ],
                None,
            ),
            Self::Run { root, command } => (
                RUN_SCRIPT.to_string(),
                vec![
                    BASE64.encode(root.as_bytes()),
                    BASE64.encode(command.as_bytes()),
                ],
                None,
            ),
        }
    }
}

/// A fully built local invocation. `stdin` is the file body for a write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshCommand {
    pub argv: Vec<String>,
    pub stdin: Option<Vec<u8>>,
}

/// Build the local `ssh` invocation for one remote operation.
///
/// The remote command string is `sh -c '<fixed script>' tofu-fabric <b64>…`.
/// Operands are base64 (no spaces, quotes, expansion or glob characters), and
/// the scripts use no single quotes, so the fixed single-quoted wrapper cannot
/// be escaped by data.
pub fn build_command(access: &SshAccess, op: &RemoteOp) -> Result<SshCommand> {
    access.validate()?;
    let (script, args, _) = op.script_and_args();
    if script.contains('\'') {
        return Err(FabricError::new(
            codes::INVALID,
            "remote script must not contain a single quote",
        ));
    }
    for arg in &args {
        if !arg
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
        {
            return Err(FabricError::new(
                codes::INVALID,
                "remote operand is not base64",
            ));
        }
    }
    let mut argv: Vec<String> = vec![
        "-T".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "StrictHostKeyChecking=yes".into(),
        "-o".into(),
        "GlobalKnownHostsFile=/dev/null".into(),
        "-o".into(),
        format!("UserKnownHostsFile={}", access.known_hosts),
        "-o".into(),
        format!("ConnectTimeout={}", access.connect_timeout_s),
    ];
    if let Some(identity) = &access.identity {
        argv.push("-i".into());
        argv.push(identity.clone());
        argv.push("-o".into());
        argv.push("IdentitiesOnly=yes".into());
    }
    argv.push("-p".into());
    argv.push(access.port.to_string());
    argv.push(format!("{}@{}", access.user, access.host));
    let mut remote = format!("sh -c '{script}' tofu-fabric");
    if !args.is_empty() {
        remote.push(' ');
        remote.push_str(&args.join(" "));
    }
    argv.push(remote);
    Ok(SshCommand { argv, stdin: None })
}

fn write_command(access: &SshAccess, op: &RemoteOp, body: &[u8]) -> Result<SshCommand> {
    let mut command = build_command(access, op)?;
    command.stdin = Some(body.to_vec());
    Ok(command)
}

fn checked_path(root: &RootPath, absolute_path: &str) -> Result<()> {
    let root_path = root.path.trim_end_matches('/');
    let inside = if root_path.is_empty() {
        absolute_path.starts_with('/')
    } else if absolute_path == root_path {
        true
    } else {
        absolute_path
            .strip_prefix(root_path)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    if !inside {
        return Err(FabricError::new(
            codes::PATH_ESCAPE,
            format!("{absolute_path:?} is outside the registered SSH root"),
        ));
    }
    if absolute_path
        .replace('\\', "/")
        .split('/')
        .any(|part| part == "..")
    {
        return Err(FabricError::new(
            codes::PATH_ESCAPE,
            format!("{absolute_path:?} contains '..'"),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct SshTransport {
    access: SshAccess,
    root: RootPath,
    node_id: NodeId,
    resource_id: ResourceId,
    filesystem_id: String,
}

impl SshTransport {
    pub fn new(
        access: SshAccess,
        root: RootPath,
        node_id: NodeId,
        resource_id: ResourceId,
        filesystem_id: impl Into<String>,
    ) -> Result<Self> {
        access.validate()?;
        if !matches!(root.platform, crate::path::RootPlatform::Posix) {
            return Err(FabricError::new(
                codes::INVALID,
                "the SSH adapter targets POSIX roots; register a native node for Windows",
            ));
        }
        Ok(Self {
            access,
            root,
            node_id,
            resource_id,
            filesystem_id: filesystem_id.into(),
        })
    }

    fn run(
        &self,
        op: &RemoteOp,
        stdin: Option<&[u8]>,
    ) -> std::result::Result<(i32, Vec<u8>, String), TransportError> {
        let command = match stdin {
            Some(body) => write_command(&self.access, op, body),
            None => build_command(&self.access, op),
        }
        .map_err(|error| TransportError::Refused {
            detail: error.message,
        })?;
        let mut child = Command::new("ssh")
            .args(&command.argv)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| TransportError::NotSent {
                detail: format!("could not start ssh: {error}"),
                retryable: true,
            })?;
        if let Some(body) = stdin {
            let mut pipe = child.stdin.take().ok_or_else(|| TransportError::NotSent {
                detail: "ssh stdin is unavailable".into(),
                retryable: true,
            })?;
            if let Err(error) = pipe.write_all(body) {
                return Err(TransportError::Unknown {
                    detail: format!("sending the write body failed: {error}"),
                });
            }
        }
        let output = child
            .wait_with_output()
            .map_err(|error| TransportError::Unknown {
                detail: format!("ssh exited without a readable result: {error}"),
            })?;
        let code = output
            .status
            .code()
            .ok_or_else(|| TransportError::Unknown {
                detail: "ssh was terminated by a signal".into(),
            })?;
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        Ok((code, output.stdout, stderr))
    }

    fn version(&self, stdout: &[u8]) -> std::result::Result<FileVersion, TransportError> {
        let text = String::from_utf8_lossy(stdout);
        let line = text.lines().next().unwrap_or("").trim();
        let mut parts = line.split_whitespace();
        let hash = parts.next().unwrap_or("");
        let size = parts.next().unwrap_or("");
        let seconds = parts.next().unwrap_or("");
        if hash.len() != 64
            || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            || size.parse::<u64>().is_err()
            || seconds.parse::<i64>().is_err()
        {
            return Err(TransportError::Unknown {
                detail: format!("unparseable remote version line: {line:?}"),
            });
        }
        Ok(FileVersion {
            node_id: self.node_id.clone(),
            resource_id: self.resource_id.clone(),
            filesystem_id: self.filesystem_id.clone(),
            relative: String::new(),
            size: size.parse().unwrap(),
            mtime_ms: seconds.parse::<i64>().unwrap() * 1000,
            content_sha256: Some(hash.to_string()),
            generation: None,
            authority: VersionAuthority::Ssh,
        })
    }
}

fn map_exit(
    code: i32,
    stderr: &str,
    allowed_no_match: bool,
) -> std::result::Result<(), TransportError> {
    match code {
        0 => Ok(()),
        EXIT_VERSION_CONFLICT => {
            let current_digest = stderr
                .trim()
                .strip_prefix("version_conflict ")
                .map(str::to_string);
            Err(TransportError::VersionConflict { current_digest })
        }
        EXIT_NOT_FOUND => Err(TransportError::NotSent {
            detail: "the remote path does not exist".into(),
            retryable: false,
        }),
        EXIT_BAD_ARGUMENT => Err(TransportError::Refused {
            detail: format!("the remote adapter refused the request: {}", stderr.trim()),
        }),
        EXIT_REMOTE_ERROR | EXIT_WRITE_FAILED => Err(TransportError::ExecutedThenFailed {
            detail: format!("the remote command failed (exit {code}): {}", stderr.trim()),
        }),
        1 if allowed_no_match => Ok(()),
        _ => Err(TransportError::ExecutedThenFailed {
            detail: format!("the remote command failed (exit {code}): {}", stderr.trim()),
        }),
    }
}

impl WorkspaceTransport for SshTransport {
    fn access_kind(&self) -> AccessKind {
        AccessKind::Ssh
    }

    fn read(&self, absolute_path: &str) -> std::result::Result<Vec<u8>, TransportError> {
        checked_path(&self.root, absolute_path).map_err(|error| TransportError::Refused {
            detail: error.message,
        })?;
        let (code, stdout, stderr) = self.run(
            &RemoteOp::ReadFile {
                path: absolute_path.into(),
            },
            None,
        )?;
        map_exit(code, &stderr, false)?;
        Ok(stdout)
    }

    fn stat(
        &self,
        absolute_path: &str,
    ) -> std::result::Result<Option<FileVersion>, TransportError> {
        checked_path(&self.root, absolute_path).map_err(|error| TransportError::Refused {
            detail: error.message,
        })?;
        let (code, stdout, stderr) = self.run(
            &RemoteOp::StatFile {
                path: absolute_path.into(),
            },
            None,
        )?;
        if code == EXIT_NOT_FOUND {
            return Ok(None);
        }
        map_exit(code, &stderr, false)?;
        let mut version = self.version(&stdout)?;
        version.relative = absolute_path
            .strip_prefix(&self.root.path)
            .unwrap_or(absolute_path)
            .trim_start_matches('/')
            .to_string();
        Ok(Some(version))
    }

    fn write(
        &self,
        absolute_path: &str,
        expected: Option<&FileVersion>,
        bytes: &[u8],
    ) -> std::result::Result<WriteResult, TransportError> {
        checked_path(&self.root, absolute_path).map_err(|error| TransportError::Refused {
            detail: error.message,
        })?;
        if let Some(expected) = expected {
            if !crate::workspace::same_absolute(
                &format!(
                    "{}/{}",
                    self.root.path.trim_end_matches('/'),
                    expected.relative
                ),
                absolute_path,
            ) {
                return Err(TransportError::Refused {
                    detail: "the version token names another file".into(),
                });
            }
        }
        let (code, stdout, stderr) = self.run(
            &RemoteOp::WriteFile {
                path: absolute_path.into(),
                expected_sha256: expected.and_then(|version| version.content_sha256.clone()),
            },
            Some(bytes),
        )?;
        map_exit(code, &stderr, false)?;
        let mut version = self.version(&stdout)?;
        version.relative = absolute_path
            .strip_prefix(&self.root.path)
            .unwrap_or(absolute_path)
            .trim_start_matches('/')
            .to_string();
        Ok(WriteResult {
            version,
            created: expected.is_none(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access() -> SshAccess {
        SshAccess {
            host: "gpu.example.com".into(),
            port: 2222,
            user: "dev".into(),
            known_hosts: "/home/owner/.ssh/known_hosts".into(),
            identity: Some("/home/owner/.ssh/id_ed25519".into()),
            host_key_sha256: "SHA256:abcdefghijklmnop".into(),
            connect_timeout_s: 15,
        }
    }

    #[test]
    fn argv_pins_host_key_and_batch_mode() {
        let command = build_command(
            &access(),
            &RemoteOp::ReadFile {
                path: "/projects/backend/src/main.py".into(),
            },
        )
        .unwrap();
        let joined = command.argv.join(" ");
        assert!(joined.contains("BatchMode=yes"));
        assert!(joined.contains("StrictHostKeyChecking=yes"));
        assert!(joined.contains("UserKnownHostsFile=/home/owner/.ssh/known_hosts"));
        assert!(joined.contains("GlobalKnownHostsFile=/dev/null"));
        assert!(joined.contains("-p 2222"));
        assert!(joined.contains("dev@gpu.example.com"));
        assert!(command.argv.last().unwrap().starts_with("sh -c '"));
    }

    #[test]
    fn operands_are_base64_and_cannot_escape_the_script() {
        let hostile = "/tmp/x'; rm -rf ~; echo '";
        let command = build_command(
            &access(),
            &RemoteOp::Grep {
                root: "/projects".into(),
                pattern: hostile.into(),
            },
        )
        .unwrap();
        let remote = command.argv.last().unwrap();
        assert!(!remote.contains("rm -rf"), "{remote}");
        assert!(remote.contains("sh -c '"));
        // Exactly one script wrapper: base64 operands contain no quotes.
        assert_eq!(remote.matches('\'').count(), 2);
    }

    #[test]
    fn a_write_body_travels_on_stdin() {
        let command = write_command(
            &access(),
            &RemoteOp::WriteFile {
                path: "/projects/backend/a.py".into(),
                expected_sha256: Some("a".repeat(64)),
            },
            b"print('hello')",
        )
        .unwrap();
        assert_eq!(command.stdin.as_deref(), Some(&b"print('hello')"[..]));
        assert!(command.argv.last().unwrap().contains("cat >"));
    }

    #[test]
    fn exit_codes_map_to_receipt_classes() {
        assert!(matches!(
            map_exit(EXIT_VERSION_CONFLICT, "version_conflict abc", false),
            Err(TransportError::VersionConflict {
                current_digest: Some(_)
            })
        ));
        assert!(matches!(
            map_exit(EXIT_NOT_FOUND, "", false),
            Err(TransportError::NotSent {
                retryable: false,
                ..
            })
        ));
        assert!(matches!(
            map_exit(EXIT_WRITE_FAILED, "", false),
            Err(TransportError::ExecutedThenFailed { .. })
        ));
        assert!(map_exit(1, "", true).is_ok());
    }

    #[test]
    fn a_path_outside_the_registered_root_is_refused() {
        let root = RootPath::parse("/projects/backend").unwrap();
        assert!(checked_path(&root, "/projects/backend/src/main.py").is_ok());
        assert!(checked_path(&root, "/projects/frontend/src/main.ts").is_err());
        assert!(checked_path(&root, "/projects/backend-evil/main.py").is_err());
        assert!(checked_path(&root, "/projects/backend/../etc/passwd").is_err());
    }

    #[cfg(unix)]
    fn run_script(script: &str, args: &[String], stdin: Option<&[u8]>) -> (i32, String, String) {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(script)
            .arg("tofu-fabric")
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(body) = stdin {
            child.stdin.as_mut().unwrap().write_all(body).unwrap();
        }
        let output = child.wait_with_output().unwrap();
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).to_string(),
            String::from_utf8_lossy(&output.stderr).to_string(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn the_write_script_refuses_a_symlink_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.txt");
        let link = dir.path().join("link.txt");
        std::fs::write(&target, b"one").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let (code, _stdout, stderr) = run_script(
            WRITE_SCRIPT,
            &[
                BASE64.encode(link.to_string_lossy().as_bytes()),
                BASE64.encode(b""),
            ],
            Some(b"two"),
        );
        assert_eq!(code, EXIT_BAD_ARGUMENT, "{stderr}");
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"one");
    }

    #[cfg(unix)]
    #[test]
    fn the_write_script_is_atomic_versioned_and_conflict_safe() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("main.py");
        std::fs::write(&target, b"one").unwrap();
        let digest = format!("{:x}", Sha256::digest(std::fs::read(&target).unwrap()));
        let path_arg = BASE64.encode(target.to_string_lossy().as_bytes());

        let (code, _stdout, stderr) = run_script(
            WRITE_SCRIPT,
            &[path_arg.clone(), BASE64.encode(digest.as_bytes())],
            Some(b"two"),
        );
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(std::fs::read(&target).unwrap(), b"two");

        // The old digest is now stale: refuse without touching the file.
        let (code, _stdout, stderr) = run_script(
            WRITE_SCRIPT,
            &[path_arg.clone(), BASE64.encode(digest.as_bytes())],
            Some(b"three"),
        );
        assert_eq!(code, EXIT_VERSION_CONFLICT, "{stderr}");
        assert_eq!(std::fs::read(&target).unwrap(), b"two");

        // create-new against an existing file conflicts.
        let (code, _stdout, _stderr) =
            run_script(WRITE_SCRIPT, &[path_arg, BASE64.encode(b"")], Some(b"four"));
        assert_eq!(code, EXIT_VERSION_CONFLICT);
        assert_eq!(std::fs::read(&target).unwrap(), b"two");
    }

    #[cfg(unix)]
    #[test]
    fn the_stat_read_and_grep_scripts_work_on_a_real_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("notes.txt");
        std::fs::write(&target, b"alpha\nbeta\n").unwrap();
        let path_arg = BASE64.encode(target.to_string_lossy().as_bytes());

        let (code, stdout, stderr) = run_script(STAT_SCRIPT, std::slice::from_ref(&path_arg), None);
        assert_eq!(code, 0, "{stderr}");
        let fields: Vec<&str> = stdout.split_whitespace().collect();
        assert_eq!(fields.len(), 3, "{stdout}");
        assert_eq!(fields[0].len(), 64);
        assert_eq!(fields[1], "11");

        let (code, stdout, stderr) = run_script(READ_SCRIPT, &[path_arg], None);
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(stdout, "alpha\nbeta\n");

        let (code, stdout, stderr) = run_script(
            GREP_SCRIPT,
            &[
                BASE64.encode(dir.path().to_string_lossy().as_bytes()),
                BASE64.encode(b"beta"),
            ],
            None,
        );
        assert_eq!(code, 0, "{stderr}");
        assert!(stdout.contains("beta"), "{stdout}");
    }

    #[test]
    fn a_windows_root_needs_a_native_node() {
        let error = SshTransport::new(
            access(),
            RootPath::parse(r"C:\projects").unwrap(),
            NodeId::parse("backend-server").unwrap(),
            ResourceId::parse("backend").unwrap(),
            "fs-backend",
        )
        .unwrap_err();
        assert_eq!(error.code, codes::INVALID);
    }
}
