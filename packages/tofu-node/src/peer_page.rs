//! First-party public page client for paired compute nodes. The ordinary node
//! route is attempted first. Only a failed DNS or TCP connection can borrow a
//! shared route from one explicitly selected Home.

use crate::http::{self, BorrowedPage, PublicPageFailure};
use crate::{commands, config, pairing};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Map, Value};
use std::io::{self, Read, Write};
use std::process::ExitCode;
use tofu_resource_fabric::network::http_service;
use tofu_resource_fabric::network::public_page::{
    PeerPageRequest, PublicPage, PublicPageHead, PublicPageReply, PAGE_REQUEST_TIMEOUT,
};

const USAGE: &str = "usage: tofu node fetch <URL> [--home <attachment ID or name>] [--json]";

pub(crate) fn run(args: &[String]) -> ExitCode {
    if args == ["--help"] || args == ["-h"] {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let mut url = None;
    let mut home = None;
    let mut as_json = false;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--home" if home.is_none() => {
                home = args
                    .next()
                    .filter(|name| !name.is_empty() && !name.starts_with('-'));
                if home.is_none() {
                    eprintln!("{USAGE}");
                    return ExitCode::from(2);
                }
            }
            "--json" => as_json = true,
            arg if !arg.starts_with('-') && url.is_none() => url = Some(arg),
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let url = url.unwrap_or_default();
    let result = match PublicPage::parse(url) {
        Some(page) => fetch(&page, home, as_json),
        None if http_service::parse_address(url).is_some() => borrow(url, home, as_json, true),
        _ => {
            eprintln!("Use a public HTTP(S) URL or a tofu://service address.\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(status) if status < 400 => ExitCode::SUCCESS,
        Ok(_) => ExitCode::from(1),
        Err(message) => {
            eprintln!("tofu node fetch: {message}");
            ExitCode::from(1)
        }
    }
}

fn fetch(page: &PublicPage, home: Option<&str>, as_json: bool) -> Result<u16, String> {
    match http::try_public_page(page, PAGE_REQUEST_TIMEOUT, !as_json) {
        Ok(response) if as_json => {
            let reply = commands::public_page_response(response)
                .ok_or("The page returned an unreadable response.")?;
            display(reply, false, true)
        }
        Ok(response) => {
            let head = commands::public_page_head(&response)
                .ok_or("The page returned unreadable response headers.")?;
            display_stream(head, response.into_reader())
        }
        Err(PublicPageFailure::RequestFailed) => {
            Err("The ordinary public page request failed on this node.".into())
        }
        Err(PublicPageFailure::ConnectionUnavailable) => {
            borrow(page.target(), home, as_json, false)
        }
    }
}

fn borrow(url: &str, home: Option<&str>, as_json: bool, service: bool) -> Result<u16, String> {
    let PairedHome { base, secret, node_id } = paired_home(home)?;
    let request = PeerPageRequest { node_id, url: url.into() };
    match http::borrow_public_page(&base, &secret, &request, service || !as_json)
        .map_err(|failure| failure.message())?
    {
        BorrowedPage::Buffered(reply) => display(reply, true, as_json),
        BorrowedPage::Stream(response) => {
            let mut body = response.into_reader();
            let head = PublicPageHead::read(&mut body)
                .map_err(|_| "The shared webpage stream has no valid response headers.")?;
            if as_json {
                let reply = crate::commands::egress::read_page_response(head, body)
                    .ok_or("The shared HTTP response ended early.")?;
                display(reply, true, true)
            } else {
                display_stream(head, body)
            }
        }
    }
}

pub(crate) struct PairedHome {
    pub base: String,
    pub secret: String,
    pub node_id: tofu_resource_fabric::NodeId,
}

pub(crate) fn paired_home(home: Option<&str>) -> Result<PairedHome, String> {
    let attachments = config::attachments()?;
    let attachment = select_home(&attachments, home)?;
    let base = attachment["url"]
        .as_str()
        .and_then(|url| pairing::http_base(url).ok())
        .ok_or("The saved Home address is invalid.")?;
    let secret = attachment["secret"]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or("The saved Home pairing has no credential.")?;
    let identity = config::node_identity()?;
    let node_id = tofu_resource_fabric::NodeId::parse(identity.node_id)
        .map_err(|error| error.message)?;
    Ok(PairedHome { base, secret: secret.to_owned(), node_id })
}

fn select_home<'a>(
    attachments: &'a [Map<String, Value>],
    home: Option<&str>,
) -> Result<&'a Map<String, Value>, String> {
    let mut candidates = attachments.iter().filter(|attachment| {
        attachment
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("active")
            == "active"
            && home.is_none_or(|name| {
                ["id", "label"]
                    .iter()
                    .any(|key| attachment.get(*key).and_then(Value::as_str) == Some(name))
            })
    });
    let selected = candidates
        .next()
        .ok_or("Select an active paired Home with an approved route.")?;
    if candidates.next().is_some() {
        return Err("Select one Home by its attachment ID with --home.".into());
    }
    Ok(selected)
}

fn display_stream(head: PublicPageHead, mut body: impl Read) -> Result<u16, String> {
    let mut stdout = io::stdout().lock();
    copy_body(&head, &mut body, &mut stdout)?;
    stdout.flush().map_err(|error| error.to_string())?;
    if !(200..300).contains(&head.status) {
        eprintln!("HTTP {}", head.status);
    }
    Ok(head.status)
}

pub(crate) fn copy_body(head: &PublicPageHead, body: &mut impl Read, output: &mut impl Write) -> Result<(), String> {
    let received = io::copy(body, output)
        .map_err(|error| format!("The webpage stream did not finish: {error}"))?;
    if !matches!(head.status, 204 | 304)
        && head.content_length.is_some_and(|expected| expected != received)
    {
        return Err("The webpage stream ended before confirming the complete body.".into());
    }
    Ok(())
}

fn display(reply: PublicPageReply, borrowed: bool, as_json: bool) -> Result<u16, String> {
    let status = reply.status;
    if as_json {
        println!(
            "{}",
            json!({"route": if borrowed { "shared" } else { "direct" }, "response": reply})
        );
    } else {
        if reply.truncated {
            return Err("The legacy shared response was truncated.".into());
        }
        let bytes = STANDARD
            .decode(&reply.body_b64)
            .map_err(|_| "Invalid public page response body.")?;
        io::stdout()
            .lock()
            .write_all(&bytes)
            .map_err(|error| error.to_string())?;
        if !(200..300).contains(&status) {
            eprintln!("HTTP {status}");
        }
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_read_never_guesses_among_homes() {
        let rows: Vec<Map<String, Value>> = serde_json::from_value(json!([
            {"id":"one", "label":"lab"},
            {"id":"two", "label":"lab", "state":"active"},
            {"id":"revoked", "label":"old", "state":"revoked"},
        ]))
        .unwrap();
        assert!(select_home(&rows, None).is_err());
        assert!(select_home(&rows, Some("lab")).is_err());
        assert!(select_home(&rows, Some("revoked")).is_err());
        assert_eq!(select_home(&rows, Some("two")).unwrap()["id"], "two");
    }
}
