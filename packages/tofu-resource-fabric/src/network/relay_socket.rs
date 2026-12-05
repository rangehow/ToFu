//! Request framing for the local Home connection used by managed webpage reads.

use super::public_page::{PublicPage, PublicPageReply, MAX_REPLY_BYTES};
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::Path;
use std::time::Duration;

pub fn socket_address(data_dir: &Path) -> io::Result<SocketAddr> {
    let directory = data_dir.canonicalize()?;
    let digest = Sha256::digest(directory.as_os_str().as_bytes());
    SocketAddr::from_abstract_name(format!("tofu.public-page.v1.{digest:x}"))
}

/// A request has an eight-byte owner and a two-byte length followed by the
/// target URL. Authenticate the process at each end before exchanging data.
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
    let target = page.target().as_bytes();
    let length = u16::try_from(target.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    stream.write_all(&owner.to_be_bytes())?;
    stream.write_all(&length.to_be_bytes())?;
    stream.write_all(target)?;
    let mut reply = Vec::new();
    stream
        .take(MAX_REPLY_BYTES as u64 + 1)
        .read_to_end(&mut reply)?;
    if reply.len() > MAX_REPLY_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    serde_json::from_slice(&reply).map_err(io::Error::other)
}
