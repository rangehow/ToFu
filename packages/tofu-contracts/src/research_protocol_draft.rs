//! Storage and metered identity for paid Research protocol draft receipts.

use serde::{Deserialize, Serialize};

pub const NAMESPACE: &str = "research.protocol_draft.v1";
pub const MAX_OUTPUT_TOKENS: u64 = 4_000;
const REQUEST_PREFIX: &str = "research-draft-";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftScope {
    pub owner: u64,
    pub tenant: String,
    pub wallet: Option<String>,
    pub retry_digest: Option<String>,
    pub source_task_id: String,
    pub source_version: u64,
    pub idea_id: String,
    pub model: String,
    pub prompt_digest: String,
}

impl DraftScope {
    /// An explicit retry key binds one owner/wallet attempt independently of mutable inputs.
    pub fn identity_material(&self) -> Result<Vec<u8>, serde_json::Error> {
        match &self.retry_digest {
            Some(retry) => serde_json::to_vec(&(&self.owner, &self.tenant, &self.wallet, retry)),
            None => serde_json::to_vec(self),
        }
    }
}

pub fn digest_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn request_id(attempt: &str) -> Option<String> {
    digest_hex(attempt).then(|| format!("{REQUEST_PREFIX}{attempt}"))
}

pub fn request_digest(request: &str) -> Option<&str> {
    request
        .strip_prefix(REQUEST_PREFIX)
        .filter(|digest| digest_hex(digest))
}

pub fn owned_key(owner: u64, key: &str) -> bool {
    key.strip_prefix(&format!("{owner}:"))
        .and_then(request_digest)
        .is_some()
}
