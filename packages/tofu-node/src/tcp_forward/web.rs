//! Paired adapter for loopback HTTP clients. The existing Home peer reader
//! authorizes and places every path requested by the local listener.

use crate::http::{self, BorrowedPage};
use crate::peer_page::{self, PairedHome};
use std::io::{self, Cursor, Write};
use std::sync::Arc;
use tofu_resource_fabric::network::{
    public_page::{PeerPageRequest, PublicPage, PublicPageHead},
    web_forward::{PageRead, PageReader, WebForward, WebTarget},
};

pub(super) fn listen(page: PublicPage, port: u16, home: Option<&str>) -> Result<(), String> {
    let target = WebTarget::Public(page);
    let forward = WebForward::bind(
        target.clone(),
        port,
        reader(Arc::new(peer_page::paired_home(home)?), false),
    )
    .map_err(|error| format!("Could not bind the loopback listener: {error}"))?;
    println!("{}", forward.url(&target));
    io::stdout().flush().map_err(|error| error.to_string())?;
    forward.wait().map_err(|error| error.to_string())
}

pub(super) fn reader(home: Arc<PairedHome>, shared_export: bool) -> PageReader {
    Arc::new(move |page| open(&home, page, shared_export))
}

fn open(home: &PairedHome, target: &WebTarget, shared_export: bool) -> PageRead {
    let request = PeerPageRequest {
        node_id: home.node_id.clone(),
        url: target.address().into_owned(),
        shared_export,
    };
    match http::borrow_public_page(&home.base, &home.secret, &request, true) {
        Ok(BorrowedPage::Stream(response)) => {
            let mut body = response.into_reader();
            let head = PublicPageHead::read(&mut body).map_err(|_| 502_u16)?;
            Ok((head, body))
        }
        Ok(BorrowedPage::Buffered(response)) => match response.into_complete_body() {
            Ok(Some((head, bytes))) if (200..600).contains(&head.status) => {
                Ok((head, Box::new(Cursor::new(bytes))))
            }
            _ => Err(502),
        },
        Err(failure) => Err(failure.status()),
    }
}
