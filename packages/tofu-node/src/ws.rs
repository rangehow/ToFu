//! Minimal, zero-async-runtime RFC 6455 WebSocket client for `tofu-node`
//! (`/api/desktop/ws`, subprotocol `tofu.desktop.v3`).
//!
//! Eliminates HTTP long-poll round-trip latency and repeated headers on direct
//! links while preserving automatic fallback to `POST /api/desktop/poll` whenever
//! a reverse proxy or CDN declines WebSocket upgrades.

use base64::Engine as _;
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

pub const DESKTOP_WS_PATH: &str = "/api/desktop/ws";
pub const DESKTOP_WS_SUBPROTOCOL: &str = "tofu.desktop.v3";
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_WS_FRAME_BYTES: usize = 16 * 1024 * 1024;

pub(crate) enum WsStream {
    Plain(TcpStream),
    #[cfg(target_os = "linux")]
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
    #[cfg(not(target_os = "linux"))]
    Tls(Box<native_tls::TlsStream<TcpStream>>),
}

impl Read for WsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for WsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

impl WsStream {
    pub(crate) fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.set_read_timeout(dur),
            #[cfg(target_os = "linux")]
            Self::Tls(s) => s.sock.set_read_timeout(dur),
            #[cfg(not(target_os = "linux"))]
            Self::Tls(s) => s.get_ref().set_read_timeout(dur),
        }
    }

    pub(crate) fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.set_write_timeout(dur),
            #[cfg(target_os = "linux")]
            Self::Tls(s) => s.sock.set_write_timeout(dur),
            #[cfg(not(target_os = "linux"))]
            Self::Tls(s) => s.get_ref().set_write_timeout(dur),
        }
    }
}

pub(crate) struct DesktopWsClient {
    reader: BufReader<WsStream>,
    mask_seed: u64,
}

fn parse_http_url(base_url: &str) -> Result<(bool, String, u16, String), String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let (tls, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else {
        return Err("WebSocket URL requires http:// or https:// base".into());
    };
    let (authority, prefix) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/')),
        None => (rest, ""),
    };
    let (host, port) = if let Some(h) = authority.strip_prefix('[') {
        let (addr, tail) = h.split_once(']').ok_or("invalid IPv6 host")?;
        let port = tail
            .strip_prefix(':')
            .map(|p| p.parse::<u16>().map_err(|_| "invalid port"))
            .transpose()?
            .unwrap_or(if tls { 443 } else { 80 });
        (addr.to_owned(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p.parse::<u16>().map_err(|_| "invalid port")?;
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), if tls { 443 } else { 80 })
    };
    let path = format!("{prefix}{DESKTOP_WS_PATH}");
    Ok((tls, host, port, path))
}

fn derive_accept(key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(WS_GUID.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(hasher.finalize())
}

impl DesktopWsClient {
    pub(crate) fn connect(base_url: &str, secret: &str, timeout: Duration) -> Result<Self, String> {
        let (tls, host, port, path) = parse_http_url(base_url)?;
        let addr_str = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let addr = addr_str
            .to_socket_addrs()
            .map_err(|e| format!("DNS resolution failed: {e}"))?
            .next()
            .ok_or_else(|| "no socket address resolved".to_owned())?;
        let tcp = TcpStream::connect_timeout(&addr, timeout)
            .map_err(|e| format!("TCP connect failed: {e}"))?;
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_read_timeout(Some(timeout));
        let _ = tcp.set_write_timeout(Some(timeout));

        let mut stream = if tls {
            connect_tls(tcp, &host)?
        } else {
            WsStream::Plain(tcp)
        };

        let nonce = *uuid::Uuid::new_v4().as_bytes();
        let ws_key = base64::engine::general_purpose::STANDARD.encode(nonce);
        let host_hdr = if (tls && port == 443) || (!tls && port == 80) {
            host.clone()
        } else {
            format!("{host}:{port}")
        };
        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {host_hdr}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {ws_key}\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Protocol: {DESKTOP_WS_SUBPROTOCOL}\r\n\
             X-Bridge-Secret: {secret}\r\n\
             \r\n"
        );
        stream
            .write_all(req.as_bytes())
            .and_then(|()| stream.flush())
            .map_err(|e| format!("WS handshake write failed: {e}"))?;

        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader
            .read_line(&mut status_line)
            .map_err(|e| format!("WS handshake read failed: {e}"))?;
        if !status_line.contains(" 101 ") {
            return Err(format!("WS upgrade rejected: {}", status_line.trim()));
        }
        let expected_accept = derive_accept(&ws_key);
        let mut accept_ok = false;
        loop {
            let mut line = String::new();
            let n = reader
                .read_line(&mut line)
                .map_err(|e| format!("WS header read failed: {e}"))?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("sec-websocket-accept")
                    && v.trim() == expected_accept
                {
                    accept_ok = true;
                }
            }
        }
        if !accept_ok {
            return Err("WS server returned invalid Sec-WebSocket-Accept".into());
        }

        let seed = u64::from_le_bytes(nonce[0..8].try_into().unwrap_or([1; 8])) | 1;
        Ok(Self {
            reader,
            mask_seed: seed,
        })
    }

    pub(crate) fn set_read_timeout(&self, dur: Option<Duration>) {
        let _ = self.reader.get_ref().set_read_timeout(dur);
    }

    pub(crate) fn set_write_timeout(&self, dur: Option<Duration>) {
        let _ = self.reader.get_ref().set_write_timeout(dur);
    }

    fn next_mask(&mut self) -> [u8; 4] {
        // xorshift64* for RFC 6455 client frame masking
        let mut x = self.mask_seed;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.mask_seed = x;
        let out = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        ((out >> 32) as u32).to_le_bytes()
    }

    fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mask = self.next_mask();
        let mut header = Vec::with_capacity(14);
        header.push(0x80 | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            header.push(0x80 | (len as u8));
        } else if len <= u16::MAX as usize {
            header.push(0x80 | 126);
            header.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            header.push(0x80 | 127);
            header.extend_from_slice(&(len as u64).to_be_bytes());
        }
        header.extend_from_slice(&mask);
        let mut masked = Vec::with_capacity(len);
        for (idx, &b) in payload.iter().enumerate() {
            masked.push(b ^ mask[idx & 3]);
        }
        let stream = self.reader.get_mut();
        stream.write_all(&header)?;
        stream.write_all(&masked)?;
        stream.flush()
    }

    pub(crate) fn send_json(&mut self, value: &Value) -> io::Result<()> {
        let bytes =
            serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.write_frame(0x1, &bytes)
    }

    pub(crate) fn close(&mut self) {
        let _ = self.write_frame(0x8, &[]);
    }

    /// Read one JSON text message, automatically replying to RFC 6455 Ping frames.
    /// Returns `Ok(None)` on read timeout (so caller can flush outboxes/heartbeats).
    pub(crate) fn recv_json(&mut self) -> io::Result<Option<Value>> {
        let mut assembled = Vec::new();
        loop {
            let mut hdr = [0u8; 2];
            match self.reader.read_exact(&mut hdr) {
                Ok(()) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) && assembled.is_empty() =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0f;
            let masked = (hdr[1] & 0x80) != 0;
            let mut len = u64::from(hdr[1] & 0x7f);
            if len == 126 {
                let mut ext = [0u8; 2];
                self.reader.read_exact(&mut ext)?;
                len = u64::from(u16::from_be_bytes(ext));
            } else if len == 127 {
                let mut ext = [0u8; 8];
                self.reader.read_exact(&mut ext)?;
                len = u64::from_be_bytes(ext);
            }
            if len as usize > MAX_WS_FRAME_BYTES
                || assembled.len().saturating_add(len as usize) > MAX_WS_FRAME_BYTES
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "WebSocket frame exceeds 16 MiB limit",
                ));
            }
            let mask = if masked {
                let mut m = [0u8; 4];
                self.reader.read_exact(&mut m)?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; len as usize];
            if !payload.is_empty() {
                self.reader.read_exact(&mut payload)?;
            }
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i & 3];
                }
            }
            match opcode {
                0x8 => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "WebSocket closed by peer",
                    ))
                }
                0x9 => {
                    let _ = self.write_frame(0xA, &payload);
                    continue;
                }
                0xA => continue,
                0x1 | 0x0 => {
                    assembled.extend_from_slice(&payload);
                    if fin {
                        let parsed = serde_json::from_slice(&assembled)
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                        return Ok(Some(parsed));
                    }
                }
                _ => continue,
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn connect_tls(tcp: TcpStream, host: &str) -> Result<WsStream, String> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| format!("TLS config failed: {e}"))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let server_name = rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|_| format!("invalid TLS host {host:?}"))?;
    let conn = rustls::ClientConnection::new(std::sync::Arc::new(config), server_name)
        .map_err(|e| format!("TLS client init failed: {e}"))?;
    Ok(WsStream::Tls(Box::new(rustls::StreamOwned::new(conn, tcp))))
}

#[cfg(not(target_os = "linux"))]
fn connect_tls(tcp: TcpStream, host: &str) -> Result<WsStream, String> {
    let connector =
        native_tls::TlsConnector::new().map_err(|e| format!("TLS connector failed: {e}"))?;
    let tls = connector
        .connect(host, tcp)
        .map_err(|e| format!("TLS handshake failed: {e}"))?;
    Ok(WsStream::Tls(Box::new(tls)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6455_accept_key_matches_spec_vector() {
        // RFC 6455 Section 1.3 test vector
        assert_eq!(
            derive_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn parse_http_url_preserves_prefix_and_default_ports() {
        assert_eq!(
            parse_http_url("http://127.0.0.1:15000").unwrap(),
            (false, "127.0.0.1".into(), 15000, "/api/desktop/ws".into())
        );
        assert_eq!(
            parse_http_url("https://tofu.example/app/").unwrap(),
            (
                true,
                "tofu.example".into(),
                443,
                "/app/api/desktop/ws".into()
            )
        );
    }

    #[test]
    fn ws_client_handshakes_and_exchanges_json_frames_over_loopback() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut ws_key = String::new();
            let mut secret = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    if k.eq_ignore_ascii_case("sec-websocket-key") {
                        ws_key = v.trim().to_string();
                    } else if k.eq_ignore_ascii_case("x-bridge-secret") {
                        secret = v.trim().to_string();
                    }
                }
            }
            assert_eq!(secret, "ws-test-secret");
            let accept = derive_accept(&ws_key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: tofu.desktop.v3\r\n\r\n"
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.flush().unwrap();

            // Read one masked client text frame
            let mut hdr = [0u8; 2];
            reader.read_exact(&mut hdr).unwrap();
            assert_eq!(hdr[0] & 0x0f, 0x1); // text frame
            assert_ne!(hdr[1] & 0x80, 0); // masked
            let len = (hdr[1] & 0x7f) as usize;
            let mut mask = [0u8; 4];
            reader.read_exact(&mut mask).unwrap();
            let mut payload = vec![0u8; len];
            reader.read_exact(&mut payload).unwrap();
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
            let received: Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(received["hello"], "skydive");

            // Send one unmasked server text frame
            let reply = br#"{"protocol_version":3,"server_time":123.5,"commands":[]}"#;
            let mut out = vec![0x81u8, reply.len() as u8];
            out.extend_from_slice(reply);
            stream.write_all(&out).unwrap();
            stream.flush().unwrap();
        });

        let mut client = DesktopWsClient::connect(
            &format!("http://{addr}"),
            "ws-test-secret",
            Duration::from_secs(3),
        )
        .unwrap();
        client.set_read_timeout(Some(Duration::from_secs(3)));
        client
            .send_json(&serde_json::json!({"hello": "skydive"}))
            .unwrap();
        let reply = client.recv_json().unwrap().expect("expected JSON frame");
        assert_eq!(reply["protocol_version"], 3);
        assert_eq!(reply["commands"], serde_json::json!([]));
        client.close();
        server.join().unwrap();
    }
}
