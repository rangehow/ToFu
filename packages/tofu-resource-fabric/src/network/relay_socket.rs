//! Framing for the private Home resource connection.

use super::public_page::{PublicPage, PublicPageReply, MAX_REPLY_BYTES};
use crate::workspace_file::{FilePrefix, WorkspaceFileRequest, WorkspaceReadRequest};
use crate::workspace_execution::{WorkspaceExecReply, WorkspaceExecRequest};
use crate::workspace_mutation::WorkspaceMutationRequest;
use sha2::{Digest, Sha256};
use std::io::{self, BufWriter, Read, Write};
use std::net::Shutdown;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::Path;
use std::time::Duration;

pub const WORKSPACE_EXEC_FRAME: u8 = 0;
pub const WORKSPACE_EXEC_STOP: u8 = 1;

pub fn socket_address(data_dir: &Path) -> io::Result<SocketAddr> {
    let directory = data_dir.canonicalize()?;
    let digest = Sha256::digest(directory.as_os_str().as_bytes());
    SocketAddr::from_abstract_name(format!("tofu.public-page.v1.{digest:x}"))
}

/// Authenticate the process at each end before exchanging data.
pub fn connect(data_dir: &Path, timeout: Duration) -> io::Result<UnixStream> {
    let stream = UnixStream::connect_addr(&socket_address(data_dir)?)?;
    let peer = rustix::net::sockopt::socket_peercred(&stream)?;
    if peer.uid != rustix::process::geteuid() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(stream)
}

pub fn request(
    mut stream: UnixStream,
    owner: u64,
    page: &PublicPage,
) -> io::Result<Option<PublicPageReply>> {
    send(&mut stream, owner, page.target().as_bytes())?;
    let mut reply = Vec::new();
    stream
        .take(MAX_REPLY_BYTES as u64 + 1)
        .read_to_end(&mut reply)?;
    if reply.len() > MAX_REPLY_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    serde_json::from_slice(&reply).map_err(io::Error::other)
}

pub fn request_workspace_file(
    stream: UnixStream,
    owner: u64,
    request: &WorkspaceFileRequest,
) -> io::Result<FilePrefix> {
    request_workspace_read(stream, owner, &WorkspaceReadRequest::File(request.clone()))
}

pub fn request_workspace_read(
    mut stream: UnixStream,
    owner: u64,
    request: &WorkspaceReadRequest,
) -> io::Result<FilePrefix> {
    request.validate()?;
    let payload = serde_json::to_vec(request).map_err(io::Error::other)?;
    send(&mut stream, owner, &payload)?;
    let mut status = [0];
    stream.read_exact(&mut status)?;
    match status[0] {
        0 => FilePrefix::read(stream, request.response_limit()),
        1 => {
            let mut message = String::new();
            stream.take(u16::MAX.into()).read_to_string(&mut message)?;
            Err(io::Error::other(message))
        }
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

pub fn request_workspace_exec(
    mut stream: UnixStream,
    owner: u64,
    request: &WorkspaceExecRequest,
) -> io::Result<WorkspaceExecReply> {
    send_workspace_exec(&mut stream, owner, request)?;
    receive_workspace_exec(stream)
}

pub fn send_workspace_exec(
    stream: &mut UnixStream,
    owner: u64,
    request: &WorkspaceExecRequest,
) -> io::Result<()> {
    let mut payload = vec![WORKSPACE_EXEC_FRAME];
    serde_json::to_writer(&mut payload, request).map_err(io::Error::other)?;
    send(stream, owner, &payload)
}

pub fn receive_workspace_exec(stream: UnixStream) -> io::Result<WorkspaceExecReply> {
    // The provider's own process deadline governs command completion.
    stream.set_read_timeout(None)?;
    let mut reply = Vec::new();
    stream.take(MAX_REPLY_BYTES as u64 + 1).read_to_end(&mut reply)?;
    if reply.len() > MAX_REPLY_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    serde_json::from_slice(&reply).map_err(io::Error::other)
}

/// A zero payload length selects the mutation frame. Its JSON body ends at
/// the client's write shutdown, so tool content can exceed the URL frame.
/// An I/O failure after sending the frame leaves the write outcome unknown.
pub fn request_workspace_mutation(
    mut stream: UnixStream,
    owner: u64,
    request: &WorkspaceMutationRequest,
) -> io::Result<Result<String, String>> {
    send(&mut stream, owner, &[])?;
    let mut body = BufWriter::new(&mut stream);
    serde_json::to_writer(&mut body, request).map_err(io::Error::other)?;
    body.flush()?;
    drop(body);
    stream.shutdown(Shutdown::Write)?;
    let mut status = [0];
    stream.read_exact(&mut status)?;
    let mut message = String::new();
    stream.take(u16::MAX.into()).read_to_string(&mut message)?;
    match status[0] {
        0 => Ok(Ok(message)),
        1 => Ok(Err(message)),
        2 => Err(io::Error::new(io::ErrorKind::ConnectionAborted, message)),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

/// The owner and a two-byte payload length precede the target URL or typed JSON.
fn send(stream: &mut UnixStream, owner: u64, payload: &[u8]) -> io::Result<()> {
    let length = u16::try_from(payload.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    stream.write_all(&owner.to_be_bytes())?;
    stream.write_all(&length.to_be_bytes())?;
    stream.write_all(payload)
}
