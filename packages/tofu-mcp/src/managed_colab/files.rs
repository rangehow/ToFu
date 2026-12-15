//! Copy files between the active Home workspace and an approved Colab runtime.
//! The proxy token and file bytes stay inside this owner-bound process.

use super::unavailable;
use crate::{errors::CallError, network::NetworkClient};
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::{header::HeaderValue, Method, StatusCode, Url};
#[cfg(not(unix))]
use rustix as _;
#[cfg(unix)]
use rustix::{
    fs::{fstat, linkat, mkdirat, openat, unlinkat, AtFlags, FileType, Mode, OFlags},
    io::Errno,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(not(unix))]
use std::path::PathBuf;
use std::{collections::BTreeSet, fs::File, path::Path};
use tofu_resource_fabric::{
    colab::get_runtime,
    colab_execution::{file_path, shared_directory, FileReceipt, InputFile},
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

const PROXY_TOKEN: &str = "X-Colab-Runtime-Proxy-Token";
// Google accepts strictly less than 50 MB of raw file data per request.
const GOOGLE_CHUNK_BYTES: usize = 50_000_000 - 1;
#[cfg(unix)]
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub(super) struct Connection<'a> {
    client: &'a NetworkClient,
    url: Url,
    token: HeaderValue,
}

impl<'a> Connection<'a> {
    pub(super) async fn open(
        client: &'a NetworkClient,
        runtime: &str,
        bearer: &str,
    ) -> Result<Self, CallError> {
        let endpoint = get_runtime(runtime).ok_or_else(unavailable)?.url;
        let response = client
            .send(endpoint.as_str(), |http| {
                http.get(endpoint.clone()).bearer_auth(bearer)
            })
            .await
            .map_err(|_| unavailable())?
            .error_for_status()
            .map_err(|_| unavailable())?;
        let info: Value = response.json().await.map_err(|_| unavailable())?;
        Self::from_runtime(client, runtime, &info)
    }

    fn from_runtime(
        client: &'a NetworkClient,
        runtime: &str,
        info: &Value,
    ) -> Result<Self, CallError> {
        if info["name"] != runtime {
            return Err(unavailable());
        }
        let connection = &info["connectionInfo"];
        let url = connection["url"]
            .as_str()
            .and_then(|raw| Url::parse(raw).ok())
            .filter(|url| {
                url.scheme() == "https"
                    && url.domain().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
            .ok_or_else(unavailable)?;
        let mut token = connection["token"]
            .as_str()
            .filter(|value| !value.is_empty())
            .and_then(|value| HeaderValue::from_str(value).ok())
            .ok_or_else(unavailable)?;
        token.set_sensitive(true);
        Ok(Self { client, url, token })
    }

    async fn request(
        &self,
        method: Method,
        route: &[&str],
        path: &str,
        body: Option<&Value>,
    ) -> Result<reqwest::Response, CallError> {
        let mut url = self.url.clone();
        url.path_segments_mut()
            .map_err(|_| unavailable())?
            .pop_if_empty()
            .extend(route)
            .extend(path.split('/'));
        if method == Method::GET && route == ["api", "contents"] {
            url.query_pairs_mut().append_pair("content", "0");
        }
        self.client
            .send(url.as_str(), |http| {
                let request = http
                    .request(method.clone(), url.clone())
                    .header(PROXY_TOKEN, self.token.clone());
                match body {
                    Some(body) => request.json(body),
                    None => request,
                }
            })
            .await
            .map_err(|_| unavailable())
    }

    async fn directory(&self, path: &str) -> Result<(), CallError> {
        let route = &["api", "contents"];
        let metadata = self.request(Method::GET, route, path, None).await?;
        if metadata.status() == StatusCode::OK {
            let model: Value = metadata.json().await.map_err(|_| unavailable())?;
            return (model["type"] == "directory")
                .then_some(())
                .ok_or_else(unavailable);
        }
        if metadata.status() != StatusCode::NOT_FOUND {
            return Err(unavailable());
        }
        let created = self
            .request(Method::PUT, route, path, Some(&json!({"type":"directory"})))
            .await?;
        if created.status().is_success() {
            return Ok(());
        }
        // Another approved run may have created a shared parent.
        let metadata = self.request(Method::GET, route, path, None).await?;
        if metadata.status() == StatusCode::OK {
            let model: Value = metadata.json().await.map_err(|_| unavailable())?;
            if model["type"] == "directory" {
                return Ok(());
            }
        }
        Err(unavailable())
    }

    async fn upload_file(
        &self,
        path: &str,
        name: String,
        source: File,
    ) -> Result<FileReceipt, CallError> {
        let metadata = source.metadata().map_err(|_| home_input())?;
        let bytes = metadata.len();
        let mut source = tokio::fs::File::from_std(source);
        let mut digest = Sha256::new();
        let mut remaining = bytes;
        let mut piece = vec![0; usize::try_from(bytes.min(GOOGLE_CHUNK_BYTES as u64)).unwrap()];
        for index in 1u64.. {
            let length = remaining.min(GOOGLE_CHUNK_BYTES as u64) as usize;
            source
                .read_exact(&mut piece[..length])
                .await
                .map_err(|_| home_input())?;
            remaining -= length as u64;
            if remaining == 0 {
                let unchanged = source.metadata().await.is_ok_and(|after| {
                    after.len() == bytes && after.modified().ok() == metadata.modified().ok()
                });
                if !unchanged {
                    return Err(home_input());
                }
            }
            digest.update(&piece[..length]);
            let mut body = json!({
                "type":"file", "format":"base64", "content":STANDARD.encode(&piece[..length]),
            });
            if bytes > GOOGLE_CHUNK_BYTES as u64 {
                body["chunk"] = if remaining == 0 {
                    json!(-1)
                } else {
                    json!(index)
                };
            }
            let response = self
                .request(Method::PUT, &["api", "contents"], path, Some(&body))
                .await?;
            if !response.status().is_success() {
                return Err(unavailable());
            }
            if remaining == 0 {
                break;
            }
        }
        Ok(FileReceipt {
            path: name,
            bytes,
            sha256: format!("{:x}", digest.finalize()),
        })
    }

    pub(super) async fn upload(
        &self,
        workspace: &str,
        run: &str,
        inputs: Vec<InputFile>,
    ) -> Result<Vec<FileReceipt>, CallError> {
        let root = shared_directory(run).ok_or_else(unavailable)?;
        let root = root.trim_start_matches('/');
        let workspace = workspace_dir(workspace)?;
        let mut files = Vec::with_capacity(inputs.len());
        for input in inputs {
            let (dir, name) = parent(&workspace, &input.path, false).map_err(|_| home_input())?;
            let source = read_file(&dir, name).map_err(|_| home_input())?;
            files.push((input.name.ok_or_else(unavailable)?, source));
        }
        let mut directories = BTreeSet::new();
        let mut receipts = Vec::with_capacity(files.len());
        for (name, source) in files {
            let path = format!("{root}/{name}");
            for (index, _) in path.match_indices('/') {
                let parent = &path[..index];
                if directories.insert(parent.to_owned()) {
                    self.directory(parent).await?;
                }
            }
            receipts.push(self.upload_file(&path, name, source).await?);
        }
        Ok(receipts)
    }

    pub(super) async fn remove_snapshot(&self, snapshot: &str) {
        let path = format!("content/tofu-transfer/{snapshot}");
        let _ = self
            .request(Method::DELETE, &["api", "contents"], &path, None)
            .await;
    }

    pub(super) async fn download(
        &self,
        workspace: &str,
        destination: String,
        file: RemoteFile,
    ) -> Result<FileReceipt, CallError> {
        let workspace = workspace_dir(workspace)?;
        let (dir, name) = parent(&workspace, &destination, true).map_err(|_| home_output())?;
        let expected = &file.receipt;
        let already_present = destination_matches(&dir, name, expected).await?;
        if !already_present {
            let (temporary, output) = PendingFile::new(&dir).map_err(|_| home_output())?;
            let mut output = tokio::fs::File::from_std(output);
            let mut reply = self
                .request(Method::GET, &["files"], &expected.path, None)
                .await?;
            if reply.status() != StatusCode::OK {
                return Err(unavailable());
            }
            let mut bytes = 0u64;
            let mut digest = Sha256::new();
            while let Some(chunk) = reply.chunk().await.map_err(|_| unavailable())? {
                bytes = bytes
                    .checked_add(chunk.len() as u64)
                    .filter(|size| *size <= expected.bytes)
                    .ok_or_else(checksum_error)?;
                digest.update(&chunk);
                output.write_all(&chunk).await.map_err(|_| home_output())?;
            }
            if bytes != expected.bytes || format!("{:x}", digest.finalize()) != expected.sha256 {
                return Err(checksum_error());
            }
            output.sync_all().await.map_err(|_| home_output())?;
            drop(output);
            publish_pending(&dir, &temporary, name, expected).await?;
        }
        Ok(FileReceipt {
            path: destination,
            bytes: expected.bytes,
            sha256: expected.sha256.clone(),
        })
    }
}

#[derive(Deserialize)]
pub(super) struct RemoteFile {
    receipt: FileReceipt,
    pub(super) temporary: bool,
}

impl RemoteFile {
    pub(super) fn parse(
        stdout: &str,
        run: &str,
        output: &str,
        snapshot: &str,
    ) -> Result<Self, CallError> {
        let file: Self = serde_json::from_str(stdout).map_err(|_| unavailable())?;
        let path = &file.receipt.path;
        let valid_path = if file.temporary {
            path == &format!("content/tofu-transfer/{snapshot}")
        } else {
            shared_directory(run)
                .is_some_and(|root| path == &format!("{}/{output}", root.trim_start_matches('/')))
        };
        if !valid_path
            || file_path(path).as_ref().ok() != Some(path)
            || file.receipt.sha256.len() != 64
            || !file
                .receipt
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(unavailable());
        }
        Ok(file)
    }
}

fn home_input() -> CallError {
    CallError::Invalid(
        "A Home input must be a readable, unchanged regular file within the current project."
            .into(),
    )
}

fn home_output() -> CallError {
    CallError::Invalid("The Home destination must be writable within the current project. Use a new path if a different file already exists.".into())
}

fn checksum_error() -> CallError {
    CallError::Error(
        "Colab sent bytes that did not match the output receipt. Home did not publish the file."
            .into(),
    )
}

#[cfg(unix)]
fn workspace_dir(workspace: &str) -> Result<OwnedFd, CallError> {
    // Traverse from a pinned root so a parent replacement cannot redirect the transfer.
    let mut dir = rustix::fs::open("/", DIRECTORY, Mode::empty()).map_err(|_| home_output())?;
    let path = Path::new(workspace)
        .strip_prefix("/")
        .map_err(|_| home_output())?;
    if path.as_os_str().is_empty() {
        return Err(home_output());
    }
    for component in path.components() {
        let std::path::Component::Normal(component) = component else {
            return Err(home_output());
        };
        dir = openat(&dir, component, DIRECTORY, Mode::empty()).map_err(|_| home_output())?;
    }
    Ok(dir)
}

#[cfg(unix)]
fn parent<'a>(
    workspace: &OwnedFd,
    path: &'a str,
    create: bool,
) -> Result<(OwnedFd, &'a str), Errno> {
    if file_path(path).as_deref().ok() != Some(path) {
        return Err(Errno::INVAL);
    }
    let mut dir = openat(workspace, ".", DIRECTORY, Mode::empty())?;
    let (parents, name) = path.rsplit_once('/').unwrap_or(("", path));
    for part in parents.split('/').filter(|part| !part.is_empty()) {
        dir = match openat(&dir, part, DIRECTORY, Mode::empty()) {
            Err(Errno::NOENT) if create => {
                match mkdirat(&dir, part, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(error),
                }
                openat(&dir, part, DIRECTORY, Mode::empty())?
            }
            result => result?,
        };
    }
    Ok((dir, name))
}

#[cfg(unix)]
fn read_file(dir: &OwnedFd, name: &str) -> Result<File, Errno> {
    let file = File::from(openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    if FileType::from_raw_mode(fstat(&file)?.st_mode) != FileType::RegularFile {
        return Err(Errno::INVAL);
    }
    Ok(file)
}

#[cfg(unix)]
async fn publish_pending(
    dir: &OwnedFd,
    temporary: &PendingFile<'_>,
    name: &str,
    expected: &FileReceipt,
) -> Result<(), CallError> {
    match linkat(dir, &temporary.name, dir, name, AtFlags::empty()) {
        Ok(()) => {}
        Err(Errno::EXIST) if destination_matches(dir, name, expected).await? => {}
        Err(_) => return Err(home_output()),
    }
    File::from(dir.try_clone().map_err(|_| home_output())?)
        .sync_all()
        .map_err(|_| home_output())
}

#[cfg(unix)]
async fn destination_matches(
    dir: &OwnedFd,
    name: &str,
    expected: &FileReceipt,
) -> Result<bool, CallError> {
    let source = match read_file(dir, name) {
        Ok(source) => source,
        Err(Errno::NOENT) => return Ok(false),
        Err(_) => return Err(home_output()),
    };
    file_matches_receipt(source, expected).await
}

#[cfg(unix)]
struct PendingFile<'a> {
    dir: &'a OwnedFd,
    name: String,
}

#[cfg(unix)]
impl<'a> PendingFile<'a> {
    fn new(dir: &'a OwnedFd) -> Result<(Self, File), Errno> {
        let nonce = getrandom::u64().map_err(|_| Errno::IO)?;
        let name = format!(".tofu-colab-{nonce:016x}");
        let output = File::from(openat(
            dir,
            &name,
            OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        Ok((Self { dir, name }, output))
    }
}

#[cfg(unix)]
impl Drop for PendingFile<'_> {
    fn drop(&mut self) {
        let _ = unlinkat(self.dir, &self.name, AtFlags::empty());
    }
}

#[cfg(not(unix))]
fn workspace_dir(workspace: &str) -> Result<PathBuf, CallError> {
    let path = Path::new(workspace);
    if !path.is_absolute() {
        return Err(home_output());
    }
    let mut current = PathBuf::new();
    let mut saw_normal = false;
    for component in path.components() {
        match component {
            std::path::Component::Prefix(prefix) => current.push(prefix.as_os_str()),
            std::path::Component::RootDir => current.push(component.as_os_str()),
            std::path::Component::Normal(part) => {
                saw_normal = true;
                current.push(part);
                let metadata = std::fs::symlink_metadata(&current).map_err(|_| home_output())?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(home_output());
                }
            }
            std::path::Component::CurDir | std::path::Component::ParentDir => {
                return Err(home_output());
            }
        }
    }
    if !saw_normal {
        return Err(home_output());
    }
    Ok(current)
}

#[cfg(not(unix))]
fn parent<'a>(
    workspace: &Path,
    path: &'a str,
    create: bool,
) -> Result<(PathBuf, &'a str), std::io::Error> {
    if file_path(path).as_deref().ok() != Some(path) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid relative path",
        ));
    }
    let mut dir = workspace.to_path_buf();
    let (parents, name) = path.rsplit_once('/').unwrap_or(("", path));
    for part in parents.split('/').filter(|part| !part.is_empty()) {
        dir.push(part);
        match std::fs::symlink_metadata(&dir) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && create => {
                match std::fs::create_dir(&dir) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                let metadata = std::fs::symlink_metadata(&dir)?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "non-directory or symlink component",
                    ));
                }
            }
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "non-directory or symlink component",
                    ));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok((dir, name))
}

#[cfg(not(unix))]
fn read_file(dir: &Path, name: &str) -> Result<File, std::io::Error> {
    let target = dir.join(name);
    let metadata = std::fs::symlink_metadata(&target)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let file = std::fs::OpenOptions::new().read(true).open(&target)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

#[cfg(not(unix))]
async fn publish_pending(
    dir: &Path,
    temporary: &PendingFile,
    name: &str,
    expected: &FileReceipt,
) -> Result<(), CallError> {
    let destination = dir.join(name);
    match std::fs::hard_link(&temporary.path, &destination) {
        Ok(()) => Ok(()),
        Err(error)
            if error.kind() == std::io::ErrorKind::AlreadyExists
                && destination_matches(dir, name, expected).await? =>
        {
            Ok(())
        }
        Err(_) => Err(home_output()),
    }
}

#[cfg(not(unix))]
async fn destination_matches(
    dir: &Path,
    name: &str,
    expected: &FileReceipt,
) -> Result<bool, CallError> {
    let source = match read_file(dir, name) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(home_output()),
    };
    file_matches_receipt(source, expected).await
}

#[cfg(not(unix))]
struct PendingFile {
    path: PathBuf,
}

#[cfg(not(unix))]
impl PendingFile {
    fn new(dir: &Path) -> Result<(Self, File), std::io::Error> {
        let nonce = getrandom::u64().map_err(|_| std::io::Error::other("random failed"))?;
        let path = dir.join(format!(".tofu-colab-{nonce:016x}"));
        let output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        Ok((Self { path }, output))
    }
}

#[cfg(not(unix))]
impl Drop for PendingFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn file_matches_receipt(source: File, expected: &FileReceipt) -> Result<bool, CallError> {
    if source.metadata().map_err(|_| home_output())?.len() != expected.bytes {
        return Err(home_output());
    }
    let mut source = tokio::io::BufReader::new(tokio::fs::File::from_std(source));
    let mut digest = Sha256::new();
    let mut bytes = 0u64;
    loop {
        let chunk = source.fill_buf().await.map_err(|_| home_output())?;
        if chunk.is_empty() {
            break;
        }
        digest.update(chunk);
        let length = chunk.len();
        bytes += length as u64;
        if bytes > expected.bytes {
            return Err(home_output());
        }
        source.consume(length);
    }
    if bytes == expected.bytes && format!("{:x}", digest.finalize()) == expected.sha256 {
        Ok(true)
    } else {
        Err(home_output())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::native::NativeNetworkBinding;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        time::Duration,
    };

    const RUN: &str = "crun-0123456789abcdef0123456789abcdef";
    const TRANSFER: &str = "transfer-0123456789abcdef0123456789abcdef";

    fn server(listener: TcpListener, reply: impl Fn(&str, &[u8]) -> (u16, Vec<u8>)) {
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut socket = BufReader::new(socket);
        let mut headers = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(socket.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            headers.push_str(&line);
        }
        let lower = headers.to_ascii_lowercase();
        assert!(lower.contains("\r\nx-colab-runtime-proxy-token: fixture-proxy\r\n"));
        assert!(!lower.contains("\r\nauthorization:"));
        let size = lower
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .map(|size| size.parse().unwrap())
            .unwrap_or(0);
        let mut body = vec![0; size];
        socket.read_exact(&mut body).unwrap();
        let (status, output) = reply(&headers, &body);
        write!(
            socket.get_mut(),
            "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            output.len()
        )
        .unwrap();
        socket.get_mut().write_all(&output).unwrap();
    }

    fn output(bytes: &[u8]) -> RemoteFile {
        let receipt = json!({
            "receipt":{
                "path":format!("content/tofu-runs/{RUN}/out.bin"),
                "bytes":bytes.len(), "sha256":format!("{:x}", Sha256::digest(bytes)),
            },
            "temporary":false,
        });
        RemoteFile::parse(&receipt.to_string(), RUN, "out.bin", TRANSFER).unwrap()
    }

    #[tokio::test]
    async fn transfers_binary_bytes_and_only_publishes_verified_home_files() {
        let config = tempfile::tempdir().unwrap();
        std::fs::write(config.path().join("server_config.json"), "{}").unwrap();
        let binding = NativeNetworkBinding::for_process(
            7,
            config.path().to_owned(),
            tokio::runtime::Handle::current(),
            None,
        )
        .unwrap();
        let network = binding.exact_client(None);
        let home = tempfile::tempdir().unwrap();
        let workspace = home.path().to_str().unwrap();
        let binary = [0u8, 0xff, 0x1b, 0x80, 10];
        std::fs::write(home.path().join("input.bin"), binary).unwrap();

        let upload = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/runtime/", upload.local_addr().unwrap())).unwrap();
        let uploader = std::thread::spawn(move || {
            for directory in [
                "content",
                "content/tofu-runs",
                &format!("content/tofu-runs/{RUN}"),
            ] {
                server(upload.try_clone().unwrap(), |headers, body| {
                    assert!(headers
                        .starts_with(&format!("GET /runtime/api/contents/{directory}?content=0 ")));
                    assert!(body.is_empty());
                    (200, br#"{"type":"directory"}"#.to_vec())
                });
            }
            server(upload, |headers, body| {
                assert!(headers.starts_with(&format!(
                    "PUT /runtime/api/contents/content/tofu-runs/{RUN}/in%20put%23.bin "
                )));
                let document: Value = serde_json::from_slice(body).unwrap();
                assert_eq!(
                    document,
                    json!({"type":"file","format":"base64","content":STANDARD.encode(binary)})
                );
                (201, Vec::new())
            });
        });
        let mut connection = Connection {
            client: &network,
            url,
            token: HeaderValue::from_static("fixture-proxy"),
        };
        let inputs = vec![InputFile {
            path: "input.bin".into(),
            name: Some("in put#.bin".into()),
        }];
        let receipts = connection.upload(workspace, RUN, inputs).await.unwrap();
        uploader.join().unwrap();
        assert_eq!(
            receipts,
            vec![FileReceipt {
                path: "in put#.bin".into(),
                bytes: 5,
                sha256: format!("{:x}", Sha256::digest(binary)),
            }]
        );

        for (payload, file, succeeds) in [
            (binary, "output/data.bin", true),
            ([0; 5], "wrong.bin", false),
        ] {
            let download = TcpListener::bind("127.0.0.1:0").unwrap();
            connection.url = Url::parse(&format!(
                "http://{}/runtime/",
                download.local_addr().unwrap()
            ))
            .unwrap();
            let downloader = std::thread::spawn(move || {
                server(download, |headers, body| {
                    assert!(headers.starts_with(&format!(
                        "GET /runtime/files/content/tofu-runs/{RUN}/out.bin "
                    )));
                    assert!(body.is_empty());
                    (200, payload.to_vec())
                })
            });
            let result = connection
                .download(workspace, file.into(), output(&binary))
                .await;
            downloader.join().unwrap();
            if succeeds {
                assert_eq!(result.unwrap().path, file);
                assert_eq!(std::fs::read(home.path().join(file)).unwrap(), binary);
                // A repeat after a lost response can verify an existing exact copy.
                assert!(connection
                    .download(workspace, file.into(), output(&binary))
                    .await
                    .is_ok());
                assert!(connection
                    .download(workspace, file.into(), output(&[1; 5]))
                    .await
                    .is_err());
                assert_eq!(std::fs::read(home.path().join(file)).unwrap(), binary);
            } else {
                assert!(matches!(result, Err(CallError::Error(_))));
                assert!(!home.path().join(file).exists());
            }
        }

        #[cfg(unix)]
        {
            symlink(config.path(), home.path().join("outside")).unwrap();
            symlink(
                config.path().join("server_config.json"),
                home.path().join("external-input"),
            )
            .unwrap();
            assert!(connection
                .download(workspace, "outside/escape.bin".into(), output(&binary))
                .await
                .is_err());
            assert!(!config.path().join("escape.bin").exists());
            assert!(connection
                .upload(
                    workspace,
                    RUN,
                    vec![InputFile {
                        path: "external-input".into(),
                        name: Some("input".into())
                    },]
                )
                .await
                .is_err());
        }
        assert!(std::fs::read_dir(home.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".tofu-colab-")
        }));
    }

    #[test]
    fn accepts_proxy_identity_and_scope_only_from_the_selected_runtime() {
        let network = NetworkClient::exact(std::sync::Arc::new(crate::callback::NoBinding), None);
        let runtime = "runtimes/fixture";
        let info = |name, url| json!({"name":name,"connectionInfo":{"url":url,"token":"proxy"}});
        assert!(Connection::from_runtime(
            &network,
            runtime,
            &info(runtime, "https://example.test/r/")
        )
        .is_ok());
        for url in [
            "http://example.test",
            "https://127.0.0.1/",
            "https://x@y.test/",
            "https://y.test/?token=x",
        ] {
            assert!(Connection::from_runtime(&network, runtime, &info(runtime, url)).is_err());
        }
        assert!(Connection::from_runtime(
            &network,
            runtime,
            &info("runtimes/other", "https://example.test")
        )
        .is_err());
        let remote = |path| {
            json!({"receipt":{"path":path,"bytes":0,"sha256":"0".repeat(64)},"temporary":true})
                .to_string()
        };
        assert!(RemoteFile::parse(
            &remote(format!("content/tofu-transfer/{TRANSFER}")),
            RUN,
            ".hidden",
            TRANSFER
        )
        .is_ok());
        assert!(RemoteFile::parse(
            &remote("content/tofu-transfer/transfer-other".into()),
            RUN,
            ".hidden",
            TRANSFER
        )
        .is_err());
    }
}
