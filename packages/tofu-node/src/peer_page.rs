//! First-party public page client for paired compute nodes. The ordinary node
//! route is attempted first. Only a failed DNS or TCP connection can borrow a
//! shared route from one explicitly selected Home.

use crate::http::{self, PublicPageFailure};
use crate::{commands, config, pairing};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Map, Value};
use std::io::{self, Write};
use std::process::ExitCode;
use tofu_resource_fabric::network::public_page::{
    PeerPageRequest, PublicPage, PublicPageReply, PAGE_REQUEST_TIMEOUT,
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
    let Some(page) = url.and_then(PublicPage::parse) else {
        eprintln!("Use a public HTTP(S) URL without credentials, a query or a fragment.\n{USAGE}");
        return ExitCode::from(2);
    };
    match fetch(&page, home).and_then(|(reply, borrowed)| display(reply, borrowed, as_json)) {
        Ok(status) if status < 400 => ExitCode::SUCCESS,
        Ok(_) => ExitCode::from(1),
        Err(message) => {
            eprintln!("tofu node fetch: {message}");
            ExitCode::from(1)
        }
    }
}

fn fetch(page: &PublicPage, home: Option<&str>) -> Result<(PublicPageReply, bool), String> {
    match http::try_public_page(page, PAGE_REQUEST_TIMEOUT) {
        Ok(response) => commands::public_page_response(response)
            .map(|reply| (reply, false))
            .ok_or_else(|| "The page returned an unreadable response.".into()),
        Err(PublicPageFailure::RequestFailed) => {
            Err("The ordinary public page request failed on this node.".into())
        }
        Err(PublicPageFailure::ConnectionUnavailable) => {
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
            let request = PeerPageRequest {
                node_id,
                url: page.target().into(),
            };
            http::borrow_public_page(&base, secret, &request).map(|reply| (reply, true))
        }
    }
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

fn display(reply: PublicPageReply, borrowed: bool, as_json: bool) -> Result<u16, String> {
    let status = reply.status;
    if as_json {
        println!(
            "{}",
            json!({"route": if borrowed { "shared" } else { "direct" }, "response": reply})
        );
    } else {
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
        if reply.truncated {
            eprintln!("The response reached the public page size limit.");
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
