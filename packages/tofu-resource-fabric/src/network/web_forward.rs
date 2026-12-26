//! Loopback HTTP reader shared by the CLI and command execution. Callers
//! supply an authenticated reader for a public origin or one named endpoint.

use super::http_service;
use super::public_page::{
    copy_page_body, PublicPage, PublicPageHead, MAX_HEADER_LINE, PAGE_REQUEST_TIMEOUT,
};
use crate::{command_services::CommandServices, ServiceId};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

pub type PageBody = Box<dyn Read>;
pub type PageRead = Result<(PublicPageHead, PageBody), u16>;
pub type PageReader = Arc<dyn Fn(&WebTarget) -> PageRead + Send + Sync>;

#[derive(Debug, Clone)]
pub enum WebTarget {
    Public(PublicPage),
    Named(ServiceId),
}

impl WebTarget {
    fn scope_key(&self) -> String {
        match self {
            Self::Public(page) => page.origin(),
            Self::Named(id) => http_service::address(id),
        }
    }

    pub fn address(&self) -> Cow<'_, str> {
        match self {
            Self::Public(page) => Cow::Borrowed(page.target()),
            Self::Named(id) => Cow::Owned(http_service::address(id)),
        }
    }

    fn public_page(&self) -> Option<&PublicPage> {
        match self {
            Self::Public(page) => Some(page),
            Self::Named(_) => None,
        }
    }
}

struct PinnedWeb {
    target: WebTarget,
    named_path: String,
}

impl PinnedWeb {
    fn request(&self, path: &str) -> Result<WebTarget, u16> {
        match &self.target {
            WebTarget::Public(page) => page.on_same_origin(path).map(WebTarget::Public).ok_or(400),
            WebTarget::Named(id) if path == self.named_path => Ok(WebTarget::Named(id.clone())),
            WebTarget::Named(_) => Err(404),
        }
    }
}

fn named_path() -> io::Result<String> {
    use std::fmt::Write as _;
    // A 128-bit URL capability keeps private named endpoints from being
    // available to local clients that only discover the loopback port.
    let mut token = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut token)?;
    let mut path = String::from("/");
    for byte in token {
        write!(path, "{byte:02x}").expect("write to a String");
    }
    Ok(path)
}

type Connections = Arc<Mutex<Option<HashMap<usize, Arc<TcpStream>>>>>;
type Workers = Arc<Mutex<Vec<JoinHandle<()>>>>;

fn lock_connections(
    connections: &Connections,
) -> std::sync::MutexGuard<'_, Option<HashMap<usize, Arc<TcpStream>>>> {
    connections
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_workers(workers: &Workers) -> std::sync::MutexGuard<'_, Vec<JoinHandle<()>>> {
    workers
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A listener and its client sockets, scoped to the running command.
pub struct WebForward {
    authority: String,
    scope: Arc<PinnedWeb>,
    listener: TcpListener,
    accept: Option<JoinHandle<io::Result<()>>>,
    connections: Connections,
    workers: Workers,
}

impl WebForward {
    pub fn bind(target: WebTarget, port: u16, reader: PageReader) -> io::Result<Self> {
        let named_path = if matches!(target, WebTarget::Named(_)) {
            named_path()?
        } else {
            String::new()
        };
        let scope = Arc::new(PinnedWeb { target, named_path });
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
        let authority = listener.local_addr()?.to_string();
        let connections = Arc::new(Mutex::new(Some(HashMap::new())));
        let workers = Arc::new(Mutex::new(Vec::new()));
        let accept = {
            let listener = listener.try_clone()?;
            let authority = authority.clone();
            let connections = connections.clone();
            let workers = workers.clone();
            let scope = scope.clone();
            thread::Builder::new()
                .name("tofu-web-accept".into())
                .spawn(move || {
                    accept_connections(listener, scope, &authority, reader, connections, workers)
                })?
        };
        Ok(Self {
            authority,
            scope,
            listener,
            accept: Some(accept),
            connections,
            workers,
        })
    }

    pub fn url(&self, target: &WebTarget) -> String {
        let path = match target {
            WebTarget::Named(_) => self.scope.named_path.as_str(),
            WebTarget::Public(page) => page.path(),
        };
        format!("http://{}{path}", self.authority)
    }

    pub fn wait(mut self) -> io::Result<()> {
        self.join_accept()
    }

    fn join_accept(&mut self) -> io::Result<()> {
        self.accept.take().map_or(Ok(()), |accept| {
            accept
                .join()
                .map_err(|_| io::Error::other("The web listener stopped."))?
        })
    }
}

impl Drop for WebForward {
    fn drop(&mut self) {
        if let Some(connections) = lock_connections(&self.connections).take() {
            for socket in connections.values() {
                let _ = socket.shutdown(Shutdown::Both);
            }
        }
        if self.accept.is_some()
            && rustix::net::shutdown(&self.listener, rustix::net::Shutdown::Both).is_err()
        {
            // Some Unix kernels need an incoming connection to wake a
            // listening socket instead of accepting shutdown on that socket.
            if let Ok(address) = self.listener.local_addr() {
                let _ = TcpStream::connect_timeout(&address, PAGE_REQUEST_TIMEOUT);
            }
        }
        let _ = self.join_accept();
        let handles: Vec<JoinHandle<()>> = std::mem::take(&mut *lock_workers(&self.workers));
        for handle in handles {
            let _ = handle.join();
        }
    }
}

pub fn bind_command_web(
    services: &CommandServices,
    environment: &mut BTreeMap<String, String>,
    reader: PageReader,
) -> io::Result<Vec<WebForward>> {
    let mut listeners = BTreeMap::new();
    let targets = services
        .web()
        .map(|(name, page)| (name, WebTarget::Public(page.clone())))
        .chain(
            services
                .named_http()
                .map(|(name, id)| (name, WebTarget::Named(id.clone()))),
        );
    for (name, target) in targets {
        use std::collections::btree_map::Entry;
        let listener = match listeners.entry(target.scope_key()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                entry.insert(WebForward::bind(target.clone(), 0, reader.clone())?)
            }
        };
        environment.insert(name.into(), listener.url(&target));
    }
    Ok(listeners.into_values().collect())
}

fn accept_connections(
    listener: TcpListener,
    pinned: Arc<PinnedWeb>,
    authority: &str,
    reader: PageReader,
    connections: Connections,
    workers: Workers,
) -> io::Result<()> {
    let authority: Arc<str> = Arc::from(authority);
    for socket in listener.incoming() {
        let socket = match socket {
            Ok(sock) => Arc::new(sock),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                ) =>
            {
                if lock_connections(&connections).is_none() {
                    break;
                }
                continue;
            }
            Err(err) => {
                if lock_connections(&connections).is_none() {
                    break;
                }
                return Err(err);
            }
        };
        // Keep the allocation live until deregistration, regardless of reuse
        // of the application's local port.
        let key = Arc::as_ptr(&socket) as usize;
        {
            let mut connections = lock_connections(&connections);
            let Some(connections) = connections.as_mut() else {
                break;
            };
            connections.insert(key, socket.clone());
        }
        let registration = Connection {
            key,
            connections: connections.clone(),
        };
        let (pinned, authority, reader) = (pinned.clone(), authority.clone(), reader.clone());
        let handle = thread::Builder::new()
            .name("tofu-web-consumer".into())
            .spawn(move || {
                let _ = serve(&socket, &pinned, &authority, &reader, &registration);
            })?;
        let mut guard = lock_workers(&workers);
        guard.retain(|h| !h.is_finished());
        guard.push(handle);
    }
    Ok(())
}

struct Connection {
    key: usize,
    connections: Connections,
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(connections) = lock_connections(&self.connections).as_mut() {
            connections.remove(&self.key);
        }
    }
}

fn serve(
    mut socket: &TcpStream,
    pinned: &PinnedWeb,
    authority: &str,
    reader: &PageReader,
    registration: &Connection,
) -> io::Result<()> {
    socket.set_write_timeout(Some(PAGE_REQUEST_TIMEOUT))?;
    let request = RequestHead {
        socket,
        deadline: Instant::now() + PAGE_REQUEST_TIMEOUT,
    };
    let page = match request_page(request, pinned, authority) {
        Ok(page) => page,
        Err(status) => return refuse(&mut socket, status),
    };
    if lock_connections(&registration.connections).is_none() {
        return Ok(());
    }
    match reader(&page) {
        // On a read failure after the response head, close without the terminal
        // chunk. The client sees a failed download.
        Ok((head, body)) => reply(&mut socket, page.public_page(), head, body),
        Err(status) => refuse(&mut socket, status),
    }
}

/// The existing public-read deadline bounds the entire request head, including
/// a client that sends an incomplete header a byte at a time.
struct RequestHead<'a> {
    socket: &'a TcpStream,
    deadline: Instant,
}

impl Read for RequestHead<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.socket.set_read_timeout(Some(remaining))?;
        self.socket.read(bytes)
    }
}

fn request_page(input: impl Read, pinned: &PinnedWeb, authority: &str) -> Result<WebTarget, u16> {
    const BAD_REQUEST: u16 = 400;
    let mut input = BufReader::new(input.take(MAX_HEADER_LINE as u64));
    let mut scratch = String::new();
    let line = read_line(&mut input, &mut scratch).ok_or(BAD_REQUEST)?;
    let mut parts = line.split(' ');
    let method = parts.next().ok_or(BAD_REQUEST)?;
    let target = parts.next().ok_or(BAD_REQUEST)?;
    if parts.next() != Some("HTTP/1.1") || parts.next().is_some() {
        return Err(BAD_REQUEST);
    }
    if method != "GET" {
        return Err(405);
    }
    let page = pinned.request(target)?;
    let local = |value: &str| value == authority || authority.strip_suffix(":80") == Some(value);
    let mut host_seen = false;
    loop {
        let line = read_line(&mut input, &mut scratch).ok_or(BAD_REQUEST)?;
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').ok_or(BAD_REQUEST)?;
        let value = value.trim_ascii();
        match name.to_ascii_lowercase().as_str() {
            "host" if !host_seen && local(value) => host_seen = true,
            "host" | "transfer-encoding" | "upgrade" => return Err(BAD_REQUEST),
            "content-length" if value != "0" => return Err(BAD_REQUEST),
            "sec-fetch-site" if value == "cross-site" => return Err(403),
            "origin" if !value.strip_prefix("http://").is_some_and(local) => return Err(403),
            // No client headers, including Cookie and Authorization, are
            // forwarded. The separate bridge request uses the saved pairing.
            _ => {}
        }
    }
    host_seen.then_some(page).ok_or(BAD_REQUEST)
}

fn read_line<'a>(input: &mut impl BufRead, scratch: &'a mut String) -> Option<&'a str> {
    scratch.clear();
    input.read_line(scratch).ok()?;
    let line = scratch.strip_suffix("\r\n")?;
    line.bytes()
        .all(|byte| byte == b'\t' || !byte.is_ascii_control())
        .then_some(line)
}

fn refuse(out: &mut impl Write, status: u16) -> io::Result<()> {
    write!(
        out,
        "HTTP/1.1 {status} \r\nConnection: close\r\nCache-Control: no-store\r\n"
    )?;
    if status == 405 {
        write!(out, "Allow: GET\r\n")?;
    }
    write!(out, "Content-Length: 0\r\n\r\n")
}

fn reply(
    out: &mut impl Write,
    page: Option<&PublicPage>,
    head: PublicPageHead,
    mut body: impl Read,
) -> io::Result<()> {
    let has_body = !matches!(head.status, 204 | 304);
    if !has_body && copy_page_body(&head, &mut body, &mut io::sink()).is_err() {
        return refuse(out, 502);
    }
    write!(
        out,
        "HTTP/1.1 {} \r\nCache-Control: no-store\r\n",
        head.status
    )?;
    write!(out, "X-Content-Type-Options: nosniff\r\nContent-Security-Policy: sandbox; default-src 'none'\r\n")?;
    if !head.content_type.is_empty()
        && head
            .content_type
            .bytes()
            .all(|byte| byte == b' ' || byte.is_ascii_graphic())
    {
        write!(out, "Content-Type: {}\r\n", head.content_type)?;
    }
    if (300..400).contains(&head.status) {
        if let Some(path) = head
            .location
            .as_deref()
            .and_then(|location| page?.same_origin_redirect_path(location))
        {
            write!(out, "Location: {path}\r\n")?;
        }
    }
    if has_body {
        // Some clients treat a Connection: close response as complete at EOF
        // even when its chunked framing lacks the terminal chunk.
        write!(out, "Transfer-Encoding: chunked\r\n\r\n")?;
        copy_page_body(&head, &mut body, &mut Chunks(out))?;
        out.write_all(b"0\r\n\r\n")
    } else {
        out.write_all(b"Connection: close\r\n\r\n")
    }
}

struct Chunks<'a, W>(&'a mut W);

impl<W: Write> Write for Chunks<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if !bytes.is_empty() {
            write!(self.0, "{:x}\r\n", bytes.len())?;
            self.0.write_all(bytes)?;
            self.0.write_all(b"\r\n")?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_listener_only_accepts_an_origin_form_get_on_its_loopback_address() {
        let authority = "127.0.0.1:4444";
        let page = PinnedWeb {
            target: WebTarget::Public(
                PublicPage::parse("https://docs.example:8443/chapter/intro").unwrap(),
            ),
            named_path: String::new(),
        };
        let parse = |line: &str, headers: &str| {
            let request = format!("{line} HTTP/1.1\r\n{headers}\r\n\r\n");
            request_page(request.as_bytes(), &page, authority)
        };
        let local_host = "Host: 127.0.0.1:4444";
        assert_eq!(
            parse("GET /images/a%20b", local_host).unwrap().address(),
            "https://docs.example:8443/images/a%20b"
        );
        for target in [
            "https://other.example/",
            "//other.example/",
            "/?private=1",
            "/#fragment",
            "/\\other.example",
        ] {
            assert_eq!(
                parse(&format!("GET {target}"), local_host).unwrap_err(),
                400
            );
        }
        assert_eq!(parse("POST /", local_host).unwrap_err(), 405);
        assert_eq!(
            parse("CONNECT docs.example:443", local_host).unwrap_err(),
            405
        );
        assert_eq!(parse("GET /", "Host: rebound.example").unwrap_err(), 400);
        assert_eq!(
            parse(
                "GET /",
                "Host: 127.0.0.1:4444\r\nOrigin: https://other.example"
            )
            .unwrap_err(),
            403
        );
        assert_eq!(
            parse(
                "GET /",
                "Host: 127.0.0.1:4444\r\nTransfer-Encoding: chunked"
            )
            .unwrap_err(),
            400
        );
        assert!(request_page(
            &b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"[..],
            &page,
            "127.0.0.1:80",
        )
        .is_ok());
    }

    #[test]
    fn a_named_binding_only_reads_the_exact_registered_endpoint() {
        let service = PinnedWeb {
            target: WebTarget::Named(ServiceId::parse("builds").unwrap()),
            named_path: "/authorized".into(),
        };
        let parse = |path| {
            let request = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:4000\r\n\r\n");
            request_page(request.as_bytes(), &service, "127.0.0.1:4000")
        };
        assert_eq!(
            parse("/authorized").unwrap().address(),
            "tofu://service/builds"
        );
        for path in [
            "/",
            "/authorized/other",
            "/authorized?x=1",
            "https://elsewhere.example/",
        ] {
            assert_eq!(parse(path).unwrap_err(), 404);
        }
    }

    #[test]
    fn replies_rewrite_only_same_origin_redirects_and_confirm_complete_bodies() {
        let page = PublicPage::parse("https://docs.example/old/page").unwrap();
        let head = PublicPageHead {
            status: 302,
            content_type: "text/plain".into(),
            location: Some("../next".into()),
            content_length: Some(4),
        };
        let mut complete = Vec::new();
        reply(&mut complete, Some(&page), head.clone(), &b"body"[..]).unwrap();
        let complete = String::from_utf8(complete).unwrap();
        assert!(complete.contains("\r\nLocation: /next\r\n"));
        assert!(!complete.contains("\r\nConnection: close\r\n"));
        assert!(complete.ends_with("\r\n4\r\nbody\r\n0\r\n\r\n"));

        for location in [
            "//other.example/next",
            "https://docs.example:8443/next",
            "/next?credential=private",
            "/next\r\nSet-Cookie: injected",
        ] {
            let head = PublicPageHead {
                location: Some(location.into()),
                ..head.clone()
            };
            let mut truncated = Vec::new();
            assert!(reply(&mut truncated, Some(&page), head, &b"par"[..]).is_err());
            let truncated = String::from_utf8(truncated).unwrap();
            assert!(!truncated.contains("\r\nLocation:"));
            assert!(truncated.ends_with("\r\n3\r\npar\r\n"));
        }
    }

    #[test]
    fn connections_mutex_recovers_from_poison_without_panicking_in_drop() {
        let connections: Connections = Arc::new(Mutex::new(Some(HashMap::new())));
        let poisoned = Arc::clone(&connections);
        let _ = thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("simulated connection lock poison");
        })
        .join();
        assert!(connections.is_poisoned());

        // Connection::drop and lock_connections must recover cleanly without aborting.
        {
            let _reg = Connection {
                key: 42,
                connections: Arc::clone(&connections),
            };
        }
        assert!(lock_connections(&connections).take().is_some());
        assert!(lock_connections(&connections).is_none());
    }
}
