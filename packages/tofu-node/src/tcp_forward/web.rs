//! Read-only HTTP access for standard clients of a paired node. The loopback
//! listener pins the origin, and Home authorizes and places each requested path.

use crate::commands::egress::wire::MAX_HEADER_LINE;
use crate::http::{self, BorrowedPage};
use crate::peer_page::{self, PairedHome};
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Instant;
use tofu_resource_fabric::network::public_page::{
    PeerPageRequest, PublicPage, PublicPageHead, PAGE_REQUEST_TIMEOUT,
};

pub(super) fn listen(page: PublicPage, port: u16, home: Option<&str>) -> Result<(), String> {
    let home = peer_page::paired_home(home)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .map_err(|error| format!("Could not bind the loopback listener: {error}"))?;
    let authority = listener
        .local_addr()
        .map_err(|error| error.to_string())?
        .to_string();
    println!("http://{authority}{}", page.path());
    io::stdout().flush().map_err(|error| error.to_string())?;
    let route = Arc::new(Route {
        home,
        page,
        authority,
    });
    for socket in listener.incoming() {
        let socket = socket.map_err(|error| error.to_string())?;
        let route = route.clone();
        std::thread::Builder::new()
            .name("tofu-web-consumer".into())
            .spawn(move || {
                // If a body committed to the client ends early, close without
                // the final chunk so HTTP clients detect the incomplete read.
                let _ = route.serve(socket);
            })
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

struct Route {
    home: PairedHome,
    page: PublicPage,
    authority: String,
}

impl Route {
    fn serve(&self, mut socket: TcpStream) -> io::Result<()> {
        let request = RequestHead {
            socket: &socket,
            deadline: Instant::now() + PAGE_REQUEST_TIMEOUT,
        };
        let page = match request_page(request, &self.page, &self.authority) {
            Ok(page) => page,
            Err(status) => return refuse(&mut socket, status),
        };
        socket.set_write_timeout(Some(PAGE_REQUEST_TIMEOUT))?;
        let request = PeerPageRequest {
            node_id: self.home.node_id.clone(),
            url: page.target().to_owned(),
        };
        match http::borrow_public_page(&self.home.base, &self.home.secret, &request, true) {
            Ok(BorrowedPage::Stream(response)) => {
                let mut body = response.into_reader();
                match PublicPageHead::read(&mut body) {
                    Ok(head) => reply(&mut socket, &page, head, body),
                    Err(_) => refuse(&mut socket, 502),
                }
            }
            Ok(BorrowedPage::Buffered(response)) => match response.into_complete_body() {
                Ok(Some((head, bytes))) if (200..600).contains(&head.status) => {
                    reply(&mut socket, &page, head, Cursor::new(bytes))
                }
                _ => refuse(&mut socket, 502),
            },
            Err(failure) => refuse(&mut socket, failure.status()),
        }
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

fn request_page(input: impl Read, pinned: &PublicPage, authority: &str) -> Result<PublicPage, u16> {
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
    let page = pinned.on_same_origin(target).ok_or(BAD_REQUEST)?;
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
    page: &PublicPage,
    head: PublicPageHead,
    mut body: impl Read,
) -> io::Result<()> {
    let has_body = !matches!(head.status, 204 | 304);
    if !has_body && peer_page::copy_body(&head, &mut body, &mut io::sink()).is_err() {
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
            .and_then(|location| page.same_origin_redirect_path(location))
        {
            write!(out, "Location: {path}\r\n")?;
        }
    }
    if has_body {
        // Some clients treat a Connection: close response as complete at EOF
        // even when its chunked framing lacks the terminal chunk.
        write!(out, "Transfer-Encoding: chunked\r\n\r\n")?;
        peer_page::copy_body(&head, &mut body, &mut Chunks(out)).map_err(io::Error::other)?;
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
        let page = PublicPage::parse("https://docs.example:8443/chapter/intro").unwrap();
        let parse = |line: &str, headers: &str| {
            let request = format!("{line} HTTP/1.1\r\n{headers}\r\n\r\n");
            request_page(request.as_bytes(), &page, authority)
        };
        let local_host = "Host: 127.0.0.1:4444";
        assert_eq!(
            parse("GET /images/a%20b", local_host).unwrap().target(),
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
    fn replies_rewrite_only_same_origin_redirects_and_confirm_complete_bodies() {
        let page = PublicPage::parse("https://docs.example/old/page").unwrap();
        let head = PublicPageHead {
            status: 302,
            content_type: "text/plain".into(),
            location: Some("../next".into()),
            content_length: Some(4),
        };
        let mut complete = Vec::new();
        reply(&mut complete, &page, head.clone(), &b"body"[..]).unwrap();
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
            assert!(reply(&mut truncated, &page, head, &b"par"[..]).is_err());
            let truncated = String::from_utf8(truncated).unwrap();
            assert!(!truncated.contains("\r\nLocation:"));
            assert!(truncated.ends_with("\r\n3\r\npar\r\n"));
        }
    }
}
