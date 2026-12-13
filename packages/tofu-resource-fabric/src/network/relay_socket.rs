//! Framing for the private Home resource connection.

use super::public_page::{
    PublicPage, PublicPageHead, PublicPageReply, PublicWebRead, MAX_REPLY_BYTES,
};
use crate::changes::PublicWebReview;
use crate::observations::ObservationRequest;
use crate::placement_advice::AdviceRequest;
use crate::workspace::WorkspaceRequirements;
use crate::workspace_execution::{
    CommandServiceReview, CommandServiceReviews, NamedServiceReview, WorkspaceExecReply,
    WorkspaceExecRequest,
};
use crate::workspace_file::{FilePrefix, WorkspaceFileRequest, WorkspaceReadRequest};
use crate::workspace_mutation::{WorkspaceMutationRequest, WorkspaceUploadRequest};
use sha2::{Digest, Sha256};
use std::io::{self, BufWriter, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::Path;
use std::time::Duration;

/// The runner receives the opened directory and the same shared flock as the
/// Home. Their lifetimes can span a background command or a Home restart.
pub struct HomeWorkspaceCommand {
    directory: OwnedFd,
    lease: OwnedFd,
    metadata: HomeWorkspaceMetadata,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HomeWorkspaceMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_address: Option<String>,
    inherited: WorkspaceRequirements,
}

impl HomeWorkspaceCommand {
    pub fn new(directory: OwnedFd, lease: OwnedFd) -> Self {
        Self {
            directory,
            lease,
            metadata: HomeWorkspaceMetadata::default(),
        }
    }

    pub fn with_workspace_address(mut self, address: String) -> Self {
        self.metadata.workspace_address = Some(address);
        self
    }

    pub fn workspace_address(&self) -> Option<&str> {
        self.metadata.workspace_address.as_deref()
    }

    pub fn with_inherited_requirements(mut self, requirements: WorkspaceRequirements) -> Self {
        self.metadata.inherited = requirements;
        self
    }

    pub fn inherited_requirements(&self) -> &WorkspaceRequirements {
        &self.metadata.inherited
    }

    pub fn reply_payload(&self) -> io::Result<Vec<u8>> {
        let payload = if self.metadata.inherited.is_empty() {
            self.workspace_address()
                .unwrap_or_default()
                .as_bytes()
                .to_vec()
        } else {
            serde_json::to_vec(&self.metadata).map_err(io::Error::other)?
        };
        if payload.len() > MAX_REPLY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The workspace command reply exceeds the resource frame size.",
            ));
        }
        Ok(payload)
    }

    pub fn directory_path(&self) -> std::path::PathBuf {
        format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            self.directory.as_raw_fd()
        )
        .into()
    }

    /// Exposed only to the selected runner so its child can retain the flock.
    pub fn lease_raw_fd(&self) -> std::os::fd::RawFd {
        self.lease.as_raw_fd()
    }

    pub fn send(&self, stream: impl AsFd) -> io::Result<()> {
        use rustix::net::{sendmsg, SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
        use std::{io::IoSlice, mem::MaybeUninit};
        let fds = [self.directory.as_fd(), self.lease.as_fd()];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        assert!(control.push(SendAncillaryMessage::ScmRights(&fds)));
        let tag = if !self.metadata.inherited.is_empty() {
            b"R"
        } else if self.workspace_address().is_some() {
            b"W"
        } else {
            b"L"
        };
        match sendmsg(
            stream,
            &[IoSlice::new(tag)],
            &mut control,
            SendFlags::NOSIGNAL,
        )? {
            1 => Ok(()),
            _ => Err(io::ErrorKind::WriteZero.into()),
        }
    }
}

pub enum WorkspaceDispatch {
    Local(HomeWorkspaceCommand),
    Remote(WorkspaceExecReply),
}

pub fn receive_workspace_dispatch(mut stream: UnixStream) -> io::Result<WorkspaceDispatch> {
    use rustix::net::{recvmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags};
    use std::{io::IoSliceMut, mem::MaybeUninit};
    stream.set_read_timeout(None)?;
    let mut first = [0];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let frame = recvmsg(
        &stream,
        &mut [IoSliceMut::new(&mut first)],
        &mut control,
        RecvFlags::CMSG_CLOEXEC,
    )?;
    let fds: Vec<_> = control
        .drain()
        .flat_map(|message| {
            match message {
                RecvAncillaryMessage::ScmRights(fds) => Some(fds),
                _ => None,
            }
            .into_iter()
            .flatten()
        })
        .collect();
    if frame.bytes != 1 || frame.flags.contains(ReturnFlags::CTRUNC) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    match first[0] {
        b'L' | b'W' | b'R' => {
            let [directory, lease] =
                <[OwnedFd; 2]>::try_from(fds).map_err(|_| io::ErrorKind::InvalidData)?;
            if rustix::fs::FileType::from_raw_mode(rustix::fs::fstat(&directory)?.st_mode)
                != rustix::fs::FileType::Directory
                || rustix::fs::FileType::from_raw_mode(rustix::fs::fstat(&lease)?.st_mode)
                    != rustix::fs::FileType::RegularFile
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mut command = HomeWorkspaceCommand::new(directory, lease);
            if first[0] != b'L' {
                let mut payload = Vec::new();
                stream
                    .take(MAX_REPLY_BYTES as u64 + 1)
                    .read_to_end(&mut payload)?;
                if payload.len() > MAX_REPLY_BYTES {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                if first[0] == b'W' {
                    let address = String::from_utf8(payload).map_err(io::Error::other)?;
                    command = command.with_workspace_address(address);
                } else {
                    command.metadata =
                        serde_json::from_slice(&payload).map_err(io::Error::other)?;
                    command
                        .metadata
                        .inherited
                        .validate()
                        .map_err(io::Error::other)?;
                }
                if command
                    .workspace_address()
                    .is_some_and(|address| crate::workspace::parse_workspace_uri(address).is_err())
                {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            }
            Ok(WorkspaceDispatch::Local(command))
        }
        b'{' if fds.is_empty() => {
            let mut reply = Vec::from(first);
            (&mut stream)
                .take(MAX_REPLY_BYTES as u64)
                .read_to_end(&mut reply)?;
            if reply.len() > MAX_REPLY_BYTES {
                return Err(io::ErrorKind::InvalidData.into());
            }
            serde_json::from_slice(&reply)
                .map(WorkspaceDispatch::Remote)
                .map_err(io::Error::other)
        }
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

pub const WORKSPACE_EXEC_FRAME: u8 = 0;
pub const WORKSPACE_EXEC_STOP: u8 = 1;
pub const PUBLIC_STREAM_FRAME: u8 = 2;
pub const WORKSPACE_UPLOAD_FRAME: u8 = 3;
pub const HOME_COMMAND_TCP_FRAME: u8 = 4;
pub const PLACEMENT_FRAME: u8 = 5;
pub const COMMAND_WEB_CHECK_FRAME: u8 = 6;
pub const COMMAND_NETWORK_FRAME: u8 = 7;
pub const RESOURCE_OBSERVATION_FRAME: u8 = 8;
pub const COMMAND_NETWORK_REVIEW_STATUS: u8 = 2;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandNetworkRequest {
    pub ids: std::collections::BTreeSet<crate::ServiceId>,
    pub pages: std::collections::BTreeSet<String>,
}

impl CommandNetworkRequest {
    pub fn from_services(services: &crate::command_services::CommandServices) -> Self {
        Self {
            ids: services.service_ids(),
            pages: services
                .web()
                .map(|(_, page)| page.target().to_owned())
                .collect(),
        }
    }

    pub fn validate(&self) -> io::Result<()> {
        if self
            .ids
            .iter()
            .any(|id| crate::ids::validate_alias(id.as_str()).is_err())
            || self
                .pages
                .iter()
                .any(|url| PublicPage::parse(url).is_none())
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(())
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandNetworkPorts {
    pub http: std::collections::BTreeSet<crate::ServiceId>,
    pub tcp: std::collections::BTreeMap<crate::ServiceId, u16>,
}

impl CommandNetworkPorts {
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let body = serde_json::to_vec(self).map_err(io::Error::other)?;
        let length = u16::try_from(body.len()).map_err(|_| io::ErrorKind::InvalidData)?;
        let mut response = vec![0];
        response.extend_from_slice(&length.to_be_bytes());
        response.extend(body);
        Ok(response)
    }
}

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
    stream: UnixStream,
    owner: u64,
    page: &PublicPage,
) -> io::Result<Option<PublicPageReply>> {
    request_with_review(stream, owner, page).map(PublicWebRead::response)
}

pub const PUBLIC_STREAM_REVIEW_STATUS: u8 = 2;

pub fn request_with_review(
    mut stream: UnixStream,
    owner: u64,
    page: &PublicPage,
) -> io::Result<PublicWebRead<PublicPageReply>> {
    send(&mut stream, owner, page.target().as_bytes())?;
    let reply = read_web_reply(stream)?;
    if let PublicWebRead::ApprovalRequired { review } = &reply {
        validate_web_review(review, page)?;
    }
    Ok(reply)
}

/// Request complete page bytes. A frame of length zero is written only after
/// the Home has received the serving node's terminal receipt.
pub fn request_public_stream(
    stream: UnixStream,
    owner: u64,
    page: &PublicPage,
) -> io::Result<Option<(PublicPageHead, PublicStream)>> {
    request_public_stream_with_review(stream, owner, page).map(PublicWebRead::response)
}

pub fn request_public_stream_with_review(
    stream: UnixStream,
    owner: u64,
    page: &PublicPage,
) -> io::Result<PublicWebRead<(PublicPageHead, PublicStream)>> {
    request_web_stream(stream, owner, page.target(), |review| {
        validate_web_review(review, page)
    })
}

pub fn request_http_service(
    stream: UnixStream,
    owner: u64,
    id: &crate::ServiceId,
) -> io::Result<Option<(PublicPageHead, PublicStream)>> {
    request_http_service_with_review(stream, owner, id).map(PublicWebRead::response)
}

pub fn request_http_service_with_review(
    stream: UnixStream,
    owner: u64,
    id: &crate::ServiceId,
) -> io::Result<PublicWebRead<(PublicPageHead, PublicStream), NamedServiceReview>> {
    request_web_stream(
        stream,
        owner,
        &super::http_service::address(id),
        |review: &NamedServiceReview| {
            if !review.for_home() || review.service_id() != id {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(())
        },
    )
}

fn request_web_stream<R: serde::de::DeserializeOwned>(
    mut stream: UnixStream,
    owner: u64,
    target: &str,
    validate_review: impl FnOnce(&R) -> io::Result<()>,
) -> io::Result<PublicWebRead<(PublicPageHead, PublicStream), R>> {
    let mut request = vec![PUBLIC_STREAM_FRAME];
    request.extend_from_slice(target.as_bytes());
    send(&mut stream, owner, &request)?;
    let mut status = [0];
    stream.read_exact(&mut status)?;
    match status[0] {
        0 => Ok(PublicWebRead::Unavailable),
        1 => {
            let mut body = PublicStream {
                stream,
                remaining: 0,
                finished: false,
            };
            let head = PublicPageHead::read(&mut body)?;
            Ok(PublicWebRead::Response((head, body)))
        }
        PUBLIC_STREAM_REVIEW_STATUS => {
            let review = read_web_reply(stream)?;
            validate_review(&review)?;
            Ok(PublicWebRead::ApprovalRequired { review })
        }
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

fn read_web_reply<T: serde::de::DeserializeOwned>(stream: UnixStream) -> io::Result<T> {
    let mut reply = Vec::new();
    stream
        .take(MAX_REPLY_BYTES as u64 + 1)
        .read_to_end(&mut reply)?;
    if reply.len() > MAX_REPLY_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    serde_json::from_slice(&reply).map_err(io::Error::other)
}

fn validate_web_review(review: &PublicWebReview, page: &PublicPage) -> io::Result<()> {
    if !review.for_home() || review.target() != page.target() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

pub struct PublicStream {
    stream: UnixStream,
    remaining: u32,
    finished: bool,
}

impl Read for PublicStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.finished || buffer.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut length = [0; 4];
            self.stream.read_exact(&mut length)?;
            self.remaining = u32::from_be_bytes(length);
            if self.remaining == 0 {
                self.finished = true;
                return Ok(0);
            }
        }
        let limit = (self.remaining as usize).min(buffer.len());
        let count = self.stream.read(&mut buffer[..limit])?;
        if count == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.remaining -= count as u32;
        Ok(count)
    }
}

/// Bind ephemeral loopback addresses for the exact service IDs. Keep the
/// private control stream open until the command has physically exited.
pub fn request_command_tcp_ports(
    control: &mut UnixStream,
    owner: u64,
    service_ids: &[crate::ServiceId],
) -> io::Result<Vec<u16>> {
    validate_command_tcp_ids(service_ids)?;
    let mut payload = vec![HOME_COMMAND_TCP_FRAME];
    serde_json::to_writer(&mut payload, service_ids).map_err(io::Error::other)?;
    send(control, owner, &payload)?;
    let mut status = [0];
    control.read_exact(&mut status)?;
    match status[0] {
        0 => service_ids
            .iter()
            .map(|_| {
                let mut port = [0; 2];
                control.read_exact(&mut port)?;
                let port = u16::from_be_bytes(port);
                if port == 0 {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Ok(port)
            })
            .collect(),
        1 => {
            let mut message = String::new();
            control.take(u16::MAX.into()).read_to_string(&mut message)?;
            Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
        }
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

pub fn validate_command_tcp_ids(service_ids: &[crate::ServiceId]) -> io::Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    if service_ids.is_empty()
        || service_ids
            .iter()
            .any(|id| crate::ids::validate_alias(id.as_str()).is_err() || !seen.insert(id))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected distinct TCP service IDs.",
        ));
    }
    Ok(())
}

pub fn request_command_network(
    control: &mut UnixStream,
    owner: u64,
    services: &crate::command_services::CommandServices,
) -> io::Result<CommandNetworkPorts> {
    services.validate_request()?;
    let mut payload = vec![COMMAND_NETWORK_FRAME];
    let request = CommandNetworkRequest::from_services(services);
    serde_json::to_writer(&mut payload, &request).map_err(io::Error::other)?;
    send(control, owner, &payload)?;
    let mut status = [0];
    control.read_exact(&mut status)?;
    match status[0] {
        0 => {
            let mut length = [0; 2];
            control.read_exact(&mut length)?;
            let mut body = vec![0; usize::from(u16::from_be_bytes(length))];
            control.read_exact(&mut body)?;
            let reply: CommandNetworkPorts =
                serde_json::from_slice(&body).map_err(io::Error::other)?;
            if reply.tcp.values().any(|port| *port == 0)
                || reply.tcp.keys().any(|id| reply.http.contains(id))
                || request.ids != reply.http.iter().chain(reply.tcp.keys()).cloned().collect()
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(reply)
        }
        1 => {
            let mut message = String::new();
            control.take(u16::MAX.into()).read_to_string(&mut message)?;
            Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
        }
        COMMAND_NETWORK_REVIEW_STATUS => {
            let mut body = Vec::new();
            control
                .take(MAX_REPLY_BYTES as u64 + 1)
                .read_to_end(&mut body)?;
            if body.len() > MAX_REPLY_BYTES {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let reviews: CommandServiceReviews =
                serde_json::from_slice(&body).map_err(io::Error::other)?;
            let reviewed = reviews
                .0
                .iter()
                .filter_map(|review| match review {
                    CommandServiceReview::PublicWeb(review)
                        if review.for_home() && request.pages.contains(review.target()) =>
                    {
                        Some(review.target().to_owned())
                    }
                    CommandServiceReview::Named(review)
                        if review.for_home() && request.ids.contains(review.service_id()) =>
                    {
                        Some(crate::network::http_service::address(review.service_id()))
                    }
                    _ => None,
                })
                .collect::<std::collections::BTreeSet<_>>();
            if reviewed.is_empty() || reviewed.len() != reviews.0.len() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Err(io::Error::new(io::ErrorKind::PermissionDenied, reviews))
        }
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

pub fn check_command_web(
    mut control: UnixStream,
    owner: u64,
    pages: &std::collections::BTreeSet<&str>,
) -> io::Result<()> {
    let mut payload = vec![COMMAND_WEB_CHECK_FRAME];
    serde_json::to_writer(&mut payload, pages).map_err(io::Error::other)?;
    send(&mut control, owner, &payload)?;
    let mut status = [0];
    control.read_exact(&mut status)?;
    match status[0] {
        0 => Ok(()),
        1 => {
            let mut message = String::new();
            control.take(u16::MAX.into()).read_to_string(&mut message)?;
            Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
        }
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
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

/// Ask the same authenticated Home that admits workspace commands for placement advice.
pub fn request_placement(
    stream: UnixStream,
    owner: u64,
    request: &AdviceRequest,
) -> io::Result<crate::error::Result<serde_json::Value>> {
    request_resource_read(stream, owner, PLACEMENT_FRAME, request)
}

pub fn request_resource_observations(
    stream: UnixStream,
    owner: u64,
    request: &ObservationRequest,
) -> io::Result<crate::error::Result<serde_json::Value>> {
    request_resource_read(stream, owner, RESOURCE_OBSERVATION_FRAME, request)
}

fn request_resource_read(
    mut stream: UnixStream,
    owner: u64,
    frame: u8,
    request: &impl serde::Serialize,
) -> io::Result<crate::error::Result<serde_json::Value>> {
    let mut payload = vec![frame];
    serde_json::to_writer(&mut payload, request).map_err(io::Error::other)?;
    send(&mut stream, owner, &payload)?;
    let mut reply = Vec::new();
    stream
        .take(MAX_REPLY_BYTES as u64 + 1)
        .read_to_end(&mut reply)?;
    if reply.len() > MAX_REPLY_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    serde_json::from_slice(&reply).map_err(io::Error::other)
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
    stream
        .take(MAX_REPLY_BYTES as u64 + 1)
        .read_to_end(&mut reply)?;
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
    receive_mutation(&mut stream)
}

pub fn upload_workspace_file(
    mut stream: UnixStream,
    owner: u64,
    request: &WorkspaceUploadRequest,
    mut bytes: impl Read,
) -> io::Result<Result<String, String>> {
    let mut head = vec![WORKSPACE_UPLOAD_FRAME];
    serde_json::to_writer(&mut head, request).map_err(io::Error::other)?;
    send(&mut stream, owner, &head)?;
    // A refusal may arrive before Home consumes the body. Read its receipt
    // even if the socket closed while bytes were being written.
    let _ = io::copy(&mut bytes, &mut stream);
    let _ = stream.shutdown(Shutdown::Write);
    receive_mutation(&mut stream)
}

fn receive_mutation(stream: &mut UnixStream) -> io::Result<Result<String, String>> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command_services::CommandServices;
    use crate::workspace::WorkspaceRequirements;
    use crate::workspace_execution::{CommandOutput, WorkspaceRequirementInheritance};
    use crate::workspace_mutation::{FileMutation, FileUpload};
    use crate::{NodeId, ServiceId};
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs::File;
    use std::thread;

    fn read_header_and_payload(stream: &mut UnixStream) -> (u64, Vec<u8>) {
        let mut head = [0u8; 10];
        stream.read_exact(&mut head).expect("read request header");
        let owner = u64::from_be_bytes(head[..8].try_into().unwrap());
        let len = u16::from_be_bytes(head[8..10].try_into().unwrap()) as usize;
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).expect("read request payload");
        (owner, body)
    }

    #[test]
    fn socket_address_is_deterministic_per_canonical_directory() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let addr_a1 = socket_address(a.path()).unwrap();
        let addr_a2 = socket_address(&a.path().join(".")).unwrap();
        let addr_b = socket_address(b.path()).unwrap();
        assert_eq!(addr_a1.as_abstract_name(), addr_a2.as_abstract_name());
        assert_ne!(addr_a1.as_abstract_name(), addr_b.as_abstract_name());
    }

    #[test]
    fn workspace_dispatch_roundtrips_local_fd_tags_remote_json_and_rejects_bad_frames() {
        let dir = tempfile::tempdir().unwrap();
        let lease_file = tempfile::NamedTempFile::new().unwrap();

        // 1. Bare local 'L' frame passes directory + regular-file lease fds cleanly.
        let (tx, rx) = UnixStream::pair().unwrap();
        let cmd_l = HomeWorkspaceCommand::new(
            File::open(dir.path()).unwrap().into(),
            lease_file.reopen().unwrap().into(),
        );
        cmd_l.send(&tx).unwrap();
        drop(tx);
        match receive_workspace_dispatch(rx).unwrap() {
            WorkspaceDispatch::Local(received) => {
                assert_eq!(received.workspace_address(), None);
                assert!(received.inherited_requirements().is_empty());
                assert!(received
                    .directory_path()
                    .to_string_lossy()
                    .contains("/proc/"));
                assert!(received.lease_raw_fd() >= 0);
            }
            WorkspaceDispatch::Remote(_) => panic!("expected Local dispatch"),
        }

        // 2. 'W' frame carries validated workspace URI; 'R' frame carries inherited requirements.
        let (mut tx, rx) = UnixStream::pair().unwrap();
        let uri = "tofu://workspace/ws-1/backend/";
        let cmd_w = HomeWorkspaceCommand::new(
            File::open(dir.path()).unwrap().into(),
            lease_file.reopen().unwrap().into(),
        )
        .with_workspace_address(uri.into());
        cmd_w.send(&tx).unwrap();
        tx.write_all(&cmd_w.reply_payload().unwrap()).unwrap();
        drop(tx);
        match receive_workspace_dispatch(rx).unwrap() {
            WorkspaceDispatch::Local(received) => {
                assert_eq!(received.workspace_address(), Some(uri));
            }
            WorkspaceDispatch::Remote(_) => panic!("expected Local dispatch"),
        }

        let (mut tx, rx) = UnixStream::pair().unwrap();
        let mut reqs = WorkspaceRequirements::default();
        reqs.runtimes.insert("rust".into());
        let cmd_r = HomeWorkspaceCommand::new(
            File::open(dir.path()).unwrap().into(),
            lease_file.reopen().unwrap().into(),
        )
        .with_workspace_address(uri.into())
        .with_inherited_requirements(reqs.clone());
        cmd_r.send(&tx).unwrap();
        tx.write_all(&cmd_r.reply_payload().unwrap()).unwrap();
        drop(tx);
        match receive_workspace_dispatch(rx).unwrap() {
            WorkspaceDispatch::Local(received) => {
                assert_eq!(received.workspace_address(), Some(uri));
                assert_eq!(received.inherited_requirements(), &reqs);
            }
            WorkspaceDispatch::Remote(_) => panic!("expected Local dispatch"),
        }

        // 3. Invalid workspace address in 'W' frame is refused with InvalidData.
        let (mut tx, rx) = UnixStream::pair().unwrap();
        let cmd_bad = HomeWorkspaceCommand::new(
            File::open(dir.path()).unwrap().into(),
            lease_file.reopen().unwrap().into(),
        )
        .with_workspace_address("http://not-a-workspace".into());
        cmd_bad.send(&tx).unwrap();
        tx.write_all(&cmd_bad.reply_payload().unwrap()).unwrap();
        drop(tx);
        assert_eq!(
            receive_workspace_dispatch(rx).err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidData)
        );

        // 4. Remote JSON frame ('{' with zero fds) decodes WorkspaceExecReply.
        let (mut tx, rx) = UnixStream::pair().unwrap();
        let remote_reply = WorkspaceExecReply::Finished {
            node: NodeId::parse("backend-server").unwrap(),
            output: CommandOutput {
                exit_code: Some(0),
                stdout: "ok\n".into(),
                stderr: String::new(),
                timed_out: false,
                cancelled: false,
                truncated: false,
                error: None,
            },
            workspace: Some("ws-1".into()),
        };
        serde_json::to_writer(&mut tx, &remote_reply).unwrap();
        drop(tx);
        match receive_workspace_dispatch(rx).unwrap() {
            WorkspaceDispatch::Remote(WorkspaceExecReply::Finished { node, output, .. }) => {
                assert_eq!(node.as_str(), "backend-server");
                assert_eq!(output.stdout, "ok\n");
            }
            _ => panic!("expected Remote Finished reply"),
        }
    }

    #[test]
    fn public_stream_reads_chunked_frames_and_rejects_truncation_or_unknown_status() {
        let page = PublicPage::parse("https://example.com/docs").unwrap();
        let (client, mut server) = UnixStream::pair().unwrap();
        let handle = thread::spawn(move || {
            let (owner, body) = read_header_and_payload(&mut server);
            assert_eq!(owner, 42);
            assert_eq!(body[0], PUBLIC_STREAM_FRAME);
            assert_eq!(&body[1..], b"https://example.com/docs");
            // Status 1 (response), followed by length-prefixed head + two body chunks + 0 terminator.
            server.write_all(&[1]).unwrap();
            let head = PublicPageHead {
                status: 200,
                content_type: "text/plain".into(),
                location: None,
                content_length: Some(11),
            };
            let head_bytes = head.encode().unwrap();
            let mut framed = Vec::new();
            framed.extend_from_slice(&(head_bytes.len() as u32).to_be_bytes());
            framed.extend_from_slice(&head_bytes);
            framed.extend_from_slice(&6u32.to_be_bytes());
            framed.extend_from_slice(b"hello ");
            framed.extend_from_slice(&5u32.to_be_bytes());
            framed.extend_from_slice(b"world");
            framed.extend_from_slice(&0u32.to_be_bytes());
            server.write_all(&framed).unwrap();
        });

        let (head, mut stream) = request_public_stream(client, 42, &page)
            .unwrap()
            .expect("stream available");
        assert_eq!(head.status, 200);
        let mut text = String::new();
        stream.read_to_string(&mut text).unwrap();
        assert_eq!(text, "hello world");
        handle.join().unwrap();

        // Status 0 -> None (Unavailable).
        let (client, mut server) = UnixStream::pair().unwrap();
        let h2 = thread::spawn(move || {
            let (owner, body) = read_header_and_payload(&mut server);
            assert_eq!(owner, 42);
            assert_eq!(body[0], PUBLIC_STREAM_FRAME);
            server.write_all(&[0]).unwrap();
        });
        assert!(request_public_stream(client, 42, &page).unwrap().is_none());
        h2.join().unwrap();

        // Truncated stream (missing zero-length frame) fails with UnexpectedEof.
        let (client, mut server) = UnixStream::pair().unwrap();
        let h3 = thread::spawn(move || {
            let (owner, body) = read_header_and_payload(&mut server);
            assert_eq!(owner, 42);
            assert_eq!(body[0], PUBLIC_STREAM_FRAME);
            server.write_all(&[1]).unwrap();
            let head_bytes = PublicPageHead {
                status: 200,
                content_type: "text/plain".into(),
                location: None,
                content_length: None,
            }
            .encode()
            .unwrap();
            server
                .write_all(&(head_bytes.len() as u32).to_be_bytes())
                .unwrap();
            server.write_all(&head_bytes).unwrap();
            server.write_all(&10u32.to_be_bytes()).unwrap();
            server.write_all(b"short").unwrap();
        });
        let (_, mut truncated) = request_public_stream(client, 42, &page).unwrap().unwrap();
        let mut out = Vec::new();
        assert_eq!(
            truncated.read_to_end(&mut out).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        h3.join().unwrap();
    }

    #[test]
    fn command_ports_network_web_check_file_exec_and_mutation_frames_enforce_protocol_invariants() {
        let s1 = ServiceId::parse("db").unwrap();
        let s2 = ServiceId::parse("api").unwrap();

        // Duplicate/empty TCP service IDs rejected before writing to socket.
        assert_eq!(
            validate_command_tcp_ids(&[]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            validate_command_tcp_ids(&[s1.clone(), s1.clone()])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        // TCP ports success + zero-port rejection + PermissionDenied status 1.
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let h = thread::spawn(move || {
            let (owner, body) = read_header_and_payload(&mut server);
            assert_eq!(owner, 7);
            assert_eq!(body[0], HOME_COMMAND_TCP_FRAME);
            server.write_all(&[0]).unwrap();
            server.write_all(&15432u16.to_be_bytes()).unwrap();
            server.write_all(&18080u16.to_be_bytes()).unwrap();
        });
        let ports = request_command_tcp_ports(&mut client, 7, &[s1.clone(), s2.clone()]).unwrap();
        assert_eq!(ports, vec![15432, 18080]);
        h.join().unwrap();

        let (mut client, mut server) = UnixStream::pair().unwrap();
        let h = thread::spawn(move || {
            let (owner, body) = read_header_and_payload(&mut server);
            assert_eq!(owner, 7);
            assert_eq!(body[0], HOME_COMMAND_TCP_FRAME);
            server.write_all(&[0]).unwrap();
            server.write_all(&0u16.to_be_bytes()).unwrap();
        });
        assert_eq!(
            request_command_tcp_ports(&mut client, 7, std::slice::from_ref(&s1))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        h.join().unwrap();

        // CommandNetworkPorts encode + request_command_network roundtrip.
        let services = CommandServices::from_tool(Some(&serde_json::json!({
            "DB_URL": "tofu://service/db",
            "API_URL": "tofu://service/api",
        })))
        .unwrap();
        let expected_ports = CommandNetworkPorts {
            http: BTreeSet::from([s2.clone()]),
            tcp: BTreeMap::from([(s1.clone(), 5432)]),
        };
        let encoded = expected_ports.encode().unwrap();
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let h = thread::spawn(move || {
            let (_, body) = read_header_and_payload(&mut server);
            assert_eq!(body[0], COMMAND_NETWORK_FRAME);
            server.write_all(&encoded).unwrap();
        });
        let got_ports = request_command_network(&mut client, 7, &services).unwrap();
        assert_eq!(got_ports.tcp.get(&s1), Some(&5432));
        assert!(got_ports.http.contains(&s2));
        h.join().unwrap();

        // check_command_web status 0 (Ok) vs status 1 (PermissionDenied).
        let pages = BTreeSet::from(["https://example.com"]);
        let (client, mut server) = UnixStream::pair().unwrap();
        let h = thread::spawn(move || {
            let (_, body) = read_header_and_payload(&mut server);
            assert_eq!(body[0], COMMAND_WEB_CHECK_FRAME);
            server.write_all(&[1]).unwrap();
            server.write_all(b"web access denied").unwrap();
        });
        let web_err = check_command_web(client, 7, &pages).unwrap_err();
        assert_eq!(web_err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(web_err.to_string(), "web access denied");
        h.join().unwrap();

        // request_workspace_file decodes FilePrefix frame.
        let (client, mut server) = UnixStream::pair().unwrap();
        let h = thread::spawn(move || {
            let (owner, body) = read_header_and_payload(&mut server);
            assert_eq!(owner, 7);
            let parsed: WorkspaceReadRequest = serde_json::from_slice(&body).unwrap();
            assert_eq!(parsed.response_limit(), 64);
            server.write_all(&[0]).unwrap();
            let prefix = FilePrefix {
                total_bytes: 5,
                bytes: b"hello".to_vec(),
            };
            server.write_all(&prefix.header()).unwrap();
            server.write_all(&prefix.bytes).unwrap();
        });
        let file = request_workspace_file(
            client,
            7,
            &WorkspaceFileRequest {
                uri: "tofu://workspace/ws/a/file.txt".into(),
                max_bytes: 64,
            },
        )
        .unwrap();
        assert_eq!(file.total_bytes, 5);
        assert_eq!(file.bytes, b"hello");
        h.join().unwrap();

        // request_workspace_mutation handles status 0 (Ok(Ok)), status 1 (Ok(Err)), status 2 (ConnectionAborted).
        for (status_byte, msg, expect_kind) in [
            (0u8, "written", None),
            (1u8, "version conflict", None),
            (2u8, "interrupted", Some(io::ErrorKind::ConnectionAborted)),
        ] {
            let (client, mut server) = UnixStream::pair().unwrap();
            let h = thread::spawn(move || {
                let (_, head) = read_header_and_payload(&mut server);
                assert!(head.is_empty());
                let mut body = Vec::new();
                server.read_to_end(&mut body).unwrap();
                let parsed: WorkspaceMutationRequest = serde_json::from_slice(&body).unwrap();
                assert_eq!(parsed.uri, "tofu://workspace/ws/a/f.txt");
                server.write_all(&[status_byte]).unwrap();
                server.write_all(msg.as_bytes()).unwrap();
            });
            let res = request_workspace_mutation(
                client,
                7,
                &WorkspaceMutationRequest {
                    uri: "tofu://workspace/ws/a/f.txt".into(),
                    operation: FileMutation::Write {
                        content: "data".into(),
                        append: false,
                        overwrite: true,
                    },
                },
            );
            match (status_byte, expect_kind) {
                (0, None) => assert_eq!(res.unwrap(), Ok("written".into())),
                (1, None) => assert_eq!(res.unwrap(), Err("version conflict".into())),
                (_, Some(k)) => assert_eq!(res.unwrap_err().kind(), k),
                _ => unreachable!(),
            }
            h.join().unwrap();
        }

        // upload_workspace_file streams raw bytes and reads status receipt.
        let (client, mut server) = UnixStream::pair().unwrap();
        let h = thread::spawn(move || {
            let (_, head) = read_header_and_payload(&mut server);
            assert_eq!(head[0], WORKSPACE_UPLOAD_FRAME);
            let mut uploaded = Vec::new();
            server.read_to_end(&mut uploaded).unwrap();
            assert_eq!(uploaded, b"binary-blob");
            server.write_all(&[0]).unwrap();
            server.write_all(b"uploaded").unwrap();
        });
        let up = upload_workspace_file(
            client,
            7,
            &WorkspaceUploadRequest {
                uri: "tofu://workspace/ws/a/blob.bin".into(),
                file: FileUpload {
                    bytes: 11,
                    overwrite: true,
                },
            },
            &b"binary-blob"[..],
        )
        .unwrap();
        assert_eq!(up, Ok("uploaded".into()));
        h.join().unwrap();

        // request_workspace_exec roundtrip.
        let (client, mut server) = UnixStream::pair().unwrap();
        let h = thread::spawn(move || {
            let (_, body) = read_header_and_payload(&mut server);
            assert_eq!(body[0], WORKSPACE_EXEC_FRAME);
            let reply = WorkspaceExecReply::Stopped { entered: true };
            serde_json::to_writer(&mut server, &reply).unwrap();
        });
        let exec_reply = request_workspace_exec(
            client,
            7,
            &WorkspaceExecRequest {
                uri: "tofu://workspace/ws/a/".into(),
                selection: None,
                workspace_candidates: None,
                home_runtime_path: None,
                runtimes: BTreeSet::new(),
                inherit: WorkspaceRequirementInheritance::default(),
                command: "echo hi".into(),
                timeout_seconds: Some(10.0),
                home_only: false,
                services: CommandServices::default(),
            },
        )
        .unwrap();
        assert!(matches!(
            exec_reply,
            WorkspaceExecReply::Stopped { entered: true }
        ));
        h.join().unwrap();
    }
}
