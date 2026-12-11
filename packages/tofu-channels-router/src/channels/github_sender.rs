//! Owner-scoped GitHub text-comment delivery over storage.v2 and the outbound authority.
//! The host supplies credential resolution and networking through `GitHubOutbound`.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tofu_storage_client::{CredentialFiles, StorageError, StorageResult, StorageV2Client};
use url::Url;

use super::contracts::channels_contract;
use super::github;
use super::model::ThreadKey;
use super::outbox;

pub(super) const NAMESPACE: &str = "channels.v1";
// Both storage authorities cap record.list pages at 1000.
pub(super) const STORAGE_LIST_PAGE_SIZE: usize = 1000;

/// The shared network authority resolves the named credential for this owner
/// on each call, applies its route policy, and returns one response.
/// It may retry before submission only when it can prove no bytes reached GitHub.
/// It must return redirects to the adapter and must not log the credential or body.
pub trait GitHubOutbound: Send + Sync {
    fn request(&self, request: GitHubRequest<'_>) -> Result<GitHubResponse, GitHubRequestError>;

    fn get_conditional(
        &self,
        request: GitHubRequest<'_>,
        _condition: Option<(&str, &str)>,
    ) -> Result<GitHubResponse, GitHubRequestError> {
        self.request(request)
    }
}

pub struct GitHubRequest<'a> {
    pub owner_id: u64,
    pub credential_name: &'a str,
    pub github_user_id: &'a str,
    pub api_base_url: &'a Url,
    pub url: &'a Url,
    pub api_version: &'a str,
    /// A JSON body selects POST. An absent body selects GET.
    pub body: Option<&'a Value>,
}

#[derive(Debug, Clone, Copy)]
pub enum GitHubRequestError {
    /// No request reached the provider. A shared route may supply its recovery hint.
    NotSubmitted {
        retry_after_ms: Option<i64>,
    },
    Ambiguous,
}

/// Exact-name, owner-scoped access to the vault used by channel Settings.
/// The outbound host resolves a token immediately before preparing its routed
/// request. Account changes or an owner mismatch fail closed.
pub struct GitHubVault {
    client: Arc<StorageV2Client>,
    files: CredentialFiles,
}

impl GitHubVault {
    pub fn new(client: Arc<StorageV2Client>, config_dir: &Path) -> Self {
        Self {
            client,
            files: CredentialFiles::in_config_dir(config_dir),
        }
    }

    pub fn resolve(
        &self,
        request: &GitHubRequest<'_>,
    ) -> Result<Option<GitHubToken>, GitHubRequestError> {
        if request.owner_id != self.client.owner_id() || request.owner_id == 0 {
            return Ok(None);
        }
        let account = read_account(&self.client).map_err(|_| GitHubRequestError::NotSubmitted {
            retry_after_ms: None,
        })?;
        let Some(account) = account.filter(|account| {
            account.credential == request.credential_name
                && account.uid == request.github_user_id
                && &account.base == request.api_base_url
                && approved_origin(&account.base, request.url)
        }) else {
            return Ok(None);
        };
        if account.credential != account.credential.to_ascii_lowercase() {
            return Ok(None);
        }
        if !github::is_managed_credential(request.owner_id, &account.credential)
            && (account.credential.starts_with("channel.")
                || account.credential.starts_with("skill."))
        {
            return Ok(None);
        }
        let value = self
            .files
            .read_vault_entry(&account.credential)
            .map_err(|_| GitHubRequestError::NotSubmitted {
                retry_after_ms: None,
            })?;
        Ok(value
            .filter(|token| !token.is_empty() && !token.contains(char::is_whitespace))
            .filter(|token| {
                account
                    .fingerprint
                    .as_ref()
                    .is_none_or(|expected| &github::token_fingerprint(token) == expected)
            })
            .map(GitHubToken))
    }
}

/// Plaintext is scoped to the routed request and deliberately has no Debug implementation.
pub struct GitHubToken(String);

impl GitHubToken {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub struct GitHubResponse {
    pub status: i64,
    pub body: Value,
    /// Header names use ASCII lowercase.
    pub headers: std::collections::HashMap<String, String>,
}

impl GitHubResponse {
    pub(super) fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", String::as_str)
    }

    pub(super) fn resume_at_ms(&self, now: i64) -> Option<i64> {
        github::rate_limit_resume_ms(
            self.status,
            self.header("retry-after"),
            self.header("x-ratelimit-remaining"),
            self.header("x-ratelimit-reset"),
            github::http_date_ms(self.header("date")),
            self.body["message"].as_str().unwrap_or(""),
            now,
        )
    }
}

#[derive(Clone)]
pub(super) struct GitHubAccount {
    pub(super) base: Url,
    pub(super) credential: String,
    fingerprint: Option<String>,
    poll_provider_pause: Option<i64>,
    pub(super) uid: String,
}

impl GitHubAccount {
    pub(super) fn from_record(record: &Value) -> Option<Self> {
        if record["enabled"] != true {
            return None;
        }
        let credential = record["credential"]["name"].as_str()?;
        let uid = record["identity"]["uid"].as_str()?;
        if credential.is_empty() || uid.is_empty() {
            return None;
        }
        let base =
            Url::parse(&github::normalize_api_base_url(record.get("apiBaseUrl")).ok()?).ok()?;
        Some(Self {
            base,
            credential: credential.into(),
            fingerprint: record["credential"]["verifiedFingerprint"]
                .as_str()
                .map(str::to_owned),
            uid: uid.into(),
            poll_provider_pause: record["poll"]["providerRetryAtMs"].as_i64(),
        })
    }

    fn binding(&self) -> Value {
        json!([self.uid, self.credential, self.base.as_str()])
    }

    fn comments(&self, canonical: &str) -> Option<Url> {
        let thread = ThreadKey::parse(canonical).ok()?;
        let (repository, number) = thread.external_id.split_once('#')?;
        let base = self.base.as_str().trim_end_matches('/');
        Url::parse(&format!(
            "{base}/repos/{repository}/issues/{number}/comments"
        ))
        .ok()
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct GitHubPass {
    /// A future provider-directed wake time, if the pass was deferred.
    pub retry_at_ms: Option<i64>,
}

/// The resident owner can run one pass on startup, from its existing
/// wake callback, or at a provider-directed retry time. A per-owner runner
/// serializes locally. The storage version CAS arbitrates distinct processes.
pub struct GitHubOutbox {
    client: Arc<StorageV2Client>,
    outbound: Arc<dyn GitHubOutbound>,
    state: Mutex<PassState>,
}

#[derive(Default)]
struct PassState {
    last_mutation: Option<Instant>,
    blocked_until_ms: i64,
}

impl GitHubOutbox {
    pub fn new(client: Arc<StorageV2Client>, outbound: Arc<dyn GitHubOutbound>) -> Self {
        Self {
            client,
            outbound,
            state: Mutex::new(PassState::default()),
        }
    }

    pub fn run_pass(&self) -> StorageResult<GitHubPass> {
        self.run_pass_while(|| true)
    }

    pub fn run_pass_while(&self, active: impl Fn() -> bool) -> StorageResult<GitHubPass> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut report = GitHubPass::default();
        if !active() {
            return Ok(report);
        }
        if state.blocked_until_ms > now_ms() {
            report.retry_at_ms = Some(state.blocked_until_ms);
            return Ok(report);
        }
        let Some(account) = read_account(&self.client)? else {
            return Ok(report);
        };
        if let Some(at) = account.poll_provider_pause.filter(|at| *at > now_ms()) {
            report.retry_at_ms = Some(at);
            return Ok(report);
        }
        let owner = self.client.owner_id();
        let rows = self.scan_index(owner, &active)?;
        let mut items = Vec::new();
        for index in rows {
            if !active() {
                return Ok(report);
            }
            let Some(id) = index["value"]["itemId"].as_str().filter(|id| valid_id(id)) else {
                continue;
            };
            let key = format!("u{owner}/outbox/{id}");
            let row = self.get(&key)?;
            let item = &row["value"];
            let Some(thread) = item["thread"].as_str().filter(|t| t.starts_with("github:")) else {
                continue;
            };
            let Some(seq) = item["queueSeq"].as_u64() else {
                continue;
            };
            if item["id"] != id
                || index["key"] != format!("u{owner}/outbox-active/{thread}/{seq:020}-{id}")
            {
                continue;
            }
            if matches!(item["state"].as_str(), Some("sent" | "discarded")) {
                self.remove_index(&index)?;
                continue;
            }
            items.push((key, index, row));
        }
        let records: Vec<&Value> = items.iter().map(|(_, _, row)| &row["value"]).collect();
        // A restart must respect a provider pause recovered from storage for
        // this account before it processes any thread.
        let now = now_ms();
        let binding = account.binding();
        if let Some(resume_at_ms) = records
            .iter()
            .filter(|item| {
                item["error"] == "rate_limited" && item["githubDeliveryBinding"] == binding
            })
            .filter_map(|item| item["notBeforeMs"].as_i64())
            .filter(|at| *at > now)
            .max()
        {
            state.blocked_until_ms = resume_at_ms;
            report.retry_at_ms = Some(resume_at_ms);
            return Ok(report);
        }
        let plan = transition(
            "channels.outbox.plan_execute_pass",
            json!({"items": records}),
        )?;
        for indices in plan["groups"].as_array().into_iter().flatten() {
            for idx in indices.as_array().into_iter().flatten() {
                if !active() {
                    return Ok(report);
                }
                let (key, index, row) = &items[idx.as_u64().expect("outbox plan index") as usize];
                let item = &row["value"];
                if let Some(at) = item["notBeforeMs"].as_i64().filter(|at| *at > now_ms()) {
                    report.retry_at_ms = Some(report.retry_at_ms.map_or(at, |other| other.min(at)));
                    break;
                }
                let Some(current) = read_account(&self.client)? else {
                    return Ok(report);
                };
                if current.binding() != account.binding() {
                    return Ok(report);
                }
                let Some(url) = account.comments(item["thread"].as_str().unwrap_or_default())
                else {
                    break;
                };
                let step = match item["state"].as_str() {
                    Some("queued") => self.send(&account, &url, key, row, &mut state)?,
                    Some("sending" | "unknown") => {
                        self.reconcile(&account, &url, key, row, &mut state)?
                    }
                    _ => Step::Blocked,
                };
                match step {
                    Step::Sent => self.remove_index(index)?,
                    Step::Failed => (),
                    Step::Deferred(at) => {
                        if let Some(at) = at {
                            report.retry_at_ms =
                                Some(report.retry_at_ms.map_or(at, |other| other.min(at)));
                        }
                        break;
                    }
                    Step::Blocked => {
                        if state.blocked_until_ms > now_ms() {
                            report.retry_at_ms = Some(state.blocked_until_ms);
                            return Ok(report);
                        }
                        break;
                    }
                }
            }
        }
        Ok(report)
    }

    fn scan_index(&self, owner: u64, active: &impl Fn() -> bool) -> StorageResult<Vec<Value>> {
        let prefix = format!("u{owner}/outbox-active/github:");
        let mut after = String::new();
        let mut rows = Vec::new();
        while active() {
            let mut payload = json!({"namespace": NAMESPACE, "prefix": prefix,
                "limit": STORAGE_LIST_PAGE_SIZE, "include_value": true});
            if !after.is_empty() {
                payload["after_key"] = json!(after);
            }
            let page = self
                .client
                .query("record.list", payload.as_object(), None, None)?;
            let page = json_array(page)?;
            let last = page
                .last()
                .and_then(|row| row["key"].as_str())
                .unwrap_or("");
            if page.len() >= STORAGE_LIST_PAGE_SIZE && (last.is_empty() || last <= after.as_str()) {
                return Err(protocol_error("Outbox page did not advance"));
            }
            after = last.to_owned();
            let finished = page.len() < STORAGE_LIST_PAGE_SIZE;
            rows.extend(page);
            if finished {
                break;
            }
        }
        Ok(rows)
    }

    fn get(&self, key: &str) -> StorageResult<Value> {
        let payload = json!({"namespace": NAMESPACE, "key": key});
        self.client
            .query("record.get", payload.as_object(), None, None)
    }

    fn compare_put(
        &self,
        key: &str,
        row: &Value,
        mut value: Value,
    ) -> StorageResult<Option<Value>> {
        value["updatedAtMs"] = json!(now_ms());
        let payload = json!({"namespace": NAMESPACE, "key": key, "value": value,
            "expected_version": row["version"]});
        // The storage client assigns a unique receipt ID per call. Independent
        // claimants must receive a conflict, never the first caller's receipt.
        match self
            .client
            .command("record.put", payload.as_object(), None, None)
        {
            Ok(receipt) if receipt["version"].is_u64() => Ok(Some(json!({
                "version": receipt["version"], "value": value
            }))),
            Ok(_) => Err(protocol_error("Outbox CAS receipt had no version")),
            Err(error) if error.code == "database_conflict" => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn remove_index(&self, row: &Value) -> StorageResult<()> {
        let payload = json!({"namespace": NAMESPACE, "key": row["key"],
            "expected_version": row["version"]});
        match self
            .client
            .command("record.delete", payload.as_object(), None, None)
        {
            Ok(_) => Ok(()),
            Err(error) if error.code == "database_conflict" => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn send(
        &self,
        account: &GitHubAccount,
        url: &Url,
        key: &str,
        row: &Value,
        state: &mut PassState,
    ) -> StorageResult<Step> {
        let item = &row["value"];
        let text_check = outbox::dispatch(
            "channels.outbox.delivery_text_check",
            &json!({"record": item}),
        )
        .map_err(|_| protocol_error("GitHub outbox delivery text check failed"))?;
        // Per docs/CHANNELS.md C5: when no translator is configured (or
        // translation is unavailable), preserve the original text and deliver
        // immediately rather than permanently blocking the thread.
        let preserved_untranslated = text_check["translate"] == true;
        let reply = ["replyTo", "replyToExternalId"]
            .iter()
            .any(|field| !item[field].is_null() && item[field] != "");
        let attachments = !item["attachments"].is_null()
            && item["attachments"].as_array().is_none_or(|a| !a.is_empty());
        let text = item["text"].as_str().filter(|text| !text.trim().is_empty());
        let input = match (reply, attachments, text) {
            (_, true, _) => Err("attachment_rejected"),
            (true, _, _) | (_, _, None) => Err("invalid_input"),
            (false, false, Some(text)) => Ok(text),
        };
        let contract = &channels_contract()["x-github"];
        if input.is_ok() {
            if let Some(last) = state.last_mutation {
                let spacing = Duration::from_millis(
                    contract["mutationSpacingMs"]
                        .as_u64()
                        .expect("GitHub mutation spacing"),
                );
                std::thread::sleep(spacing.saturating_sub(last.elapsed()));
            }
            // The owner could change the account while waiting for GitHub's rate spacing.
            if read_account(&self.client)?
                .is_none_or(|current| current.binding() != account.binding())
            {
                return Ok(Step::Blocked);
            }
        }
        let mut claimed = transition(
            "channels.outbox.transition_claim",
            json!({
                "record": item, "now_ms": now_ms()
            }),
        )?["record"]
            .clone();
        claimed["githubDeliveryBinding"] = account.binding();
        if preserved_untranslated {
            claimed["deliveryTextReady"] = json!(true);
        }
        let Some(claim) = self.compare_put(key, row, claimed)? else {
            return Ok(Step::Blocked);
        };
        let result = match input {
            Ok(text) => {
                let item_id = item["id"].as_str().expect("validated outbox ID");
                let marker = github::marker_suffix(item_id);
                let payload = json!({"body": format!("{text}{marker}")});
                let response = self.request(account, url.clone(), Some(&payload));
                if let Err(GitHubRequestError::NotSubmitted { retry_after_ms }) = response {
                    let next = transition(
                        "channels.outbox.transition_defer",
                        json!({
                            "record": claim["value"], "code": "not_connected",
                            "now_ms": now_ms(), "retry_after_ms": retry_after_ms,
                        }),
                    )?["record"]
                        .clone();
                    let at = next["notBeforeMs"].as_i64();
                    return Ok(self
                        .compare_put(key, &claim, next)?
                        .map_or(Step::Blocked, |_| Step::Deferred(at)));
                }
                state.last_mutation = Some(Instant::now());
                classify_submission(response, state, item_id, &account.uid)
            }
            Err(code) => failed(code),
        };
        let mut next = transition(
            "channels.outbox.transition_settle_send",
            json!({
                "record": claim["value"], "result": result
            }),
        )?["record"]
            .clone();
        if state.blocked_until_ms > now_ms() && next["state"] == "unknown" {
            next["notBeforeMs"] = json!(state.blocked_until_ms);
        }
        let step = match next["state"].as_str() {
            Some("sent") => Step::Sent,
            Some("failed") => Step::Failed,
            _ => Step::Blocked,
        };
        Ok(self
            .compare_put(key, &claim, next)?
            .map_or(Step::Blocked, |_| step))
    }

    fn reconcile(
        &self,
        account: &GitHubAccount,
        url: &Url,
        key: &str,
        row: &Value,
        state: &mut PassState,
    ) -> StorageResult<Step> {
        let item = &row["value"];
        let item_id = item["id"].as_str().expect("validated outbox ID");
        if !item["githubDeliveryBinding"].is_null()
            && item["githubDeliveryBinding"] != account.binding()
        {
            return Ok(Step::Blocked);
        }
        let mut page = url.clone();
        let per_page = channels_contract()["x-github"]["listPerPage"]
            .as_u64()
            .expect("GitHub page size");
        page.query_pairs_mut()
            .append_pair("per_page", &per_page.to_string());
        let mut visited = HashSet::new();
        while visited.insert(page.clone()) {
            let response = match self.request(account, page.clone(), None) {
                Ok(response) => response,
                Err(GitHubRequestError::NotSubmitted {
                    retry_after_ms: Some(delay),
                }) if delay > 0 => {
                    // Only the history read was deferred. Keep the prior POST's state
                    // and evidence so the next pass can only reconcile it again.
                    let retry_at = now_ms().saturating_add(delay);
                    let mut waiting = item.clone();
                    waiting["notBeforeMs"] = json!(retry_at);
                    return Ok(self
                        .compare_put(key, row, waiting)?
                        .map_or(Step::Blocked, |_| Step::Deferred(Some(retry_at))));
                }
                Err(_) => return Ok(Step::Blocked),
            };
            if let Some(at) = response.resume_at_ms(now_ms()) {
                state.blocked_until_ms = at;
            }
            let Some(comments) = response.body.as_array().filter(|_| response.status == 200) else {
                return Ok(Step::Blocked);
            };
            for comment in comments {
                let Some(external_id) = delivery_witness(comment, item_id, &account.uid) else {
                    continue;
                };
                let mut next = transition(
                    "channels.outbox.reconcile_text",
                    json!({
                        "record": item, "owner_uid": account.uid, "now_ms": now_ms(),
                        "history": [{"outbox_marker": item_id, "external_id": external_id}]
                    }),
                )?["record"]
                    .clone();
                next.as_object_mut()
                    .expect("reconciliation record")
                    .remove("notBeforeMs");
                return Ok(self
                    .compare_put(key, row, next)?
                    .map_or(Step::Blocked, |_| Step::Sent));
            }
            let next = github::parse_link_rel(response.header("link"), "next");
            // A definitive rate-limit response permits retry after complete
            // reconciliation. A timeout or interrupted send has no such evidence.
            if next.is_empty() && item["state"] == "unknown" && item["error"] == "rate_limited" {
                let now = now_ms();
                let mut queued = transition(
                    "channels.outbox.reconcile_text",
                    json!({"record": item, "owner_uid": account.uid, "now_ms": now, "history": []}),
                )?["record"]
                    .clone();
                queued
                    .as_object_mut()
                    .expect("reconciliation record")
                    .remove("notBeforeMs");
                return Ok(self
                    .compare_put(key, row, queued)?
                    .map_or(Step::Blocked, |_| Step::Deferred(Some(now))));
            }
            let Some(next_page) = request_target(&account.base, &page, &next) else {
                break;
            };
            page = next_page;
        }
        // A negative read does not prove that a previously interrupted POST
        // will never appear (or that its comment was not removed).
        Ok(Step::Blocked)
    }

    fn request(
        &self,
        account: &GitHubAccount,
        mut url: Url,
        body: Option<&Value>,
    ) -> Result<GitHubResponse, GitHubRequestError> {
        let mut visited = HashSet::new();
        while visited.insert(url.clone()) {
            let response = self.outbound.request(GitHubRequest {
                owner_id: self.client.owner_id(),
                credential_name: &account.credential,
                github_user_id: &account.uid,
                api_base_url: &account.base,
                url: &url,
                api_version: github::api_version(),
                body,
            })?;
            if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            url = request_target(&account.base, &url, response.header("location"))
                .ok_or(GitHubRequestError::Ambiguous)?;
        }
        Err(GitHubRequestError::Ambiguous)
    }
}

#[derive(Clone, Copy)]
enum Step {
    Sent,
    Failed,
    Deferred(Option<i64>),
    Blocked,
}

fn issue_comment_kind() -> i64 {
    channels_contract()["x-github"]["contentKinds"]["issueComment"]
        .as_i64()
        .expect("GitHub comment kind")
}

/// Only a comment by the authorized GitHub owner carrying this item's
/// exact marker can acknowledge delivery or settle an ambiguous POST.
fn delivery_witness(comment: &Value, item_id: &str, owner_uid: &str) -> Option<String> {
    let marker = github::outbox_marker(comment["body"].as_str()?);
    if marker != item_id {
        return None;
    }
    let (external_id, author_uid) =
        github::comment_reference(comment, issue_comment_kind()).ok()?;
    (author_uid == owner_uid && !external_id.is_empty()).then_some(external_id)
}

fn classify_submission(
    response: Result<GitHubResponse, GitHubRequestError>,
    state: &mut PassState,
    item_id: &str,
    owner_uid: &str,
) -> Value {
    let Ok(response) = response else {
        return failed("unknown");
    };
    if let Some(at) = response.resume_at_ms(now_ms()) {
        state.blocked_until_ms = at;
        return failed("rate_limited");
    }
    if response.status == 201 {
        if let Some(external_id) = delivery_witness(&response.body, item_id, owner_uid) {
            return json!({"ok": true, "externalId": external_id});
        }
        return failed("unknown");
    }
    if response.status == 401 {
        return failed("auth_failed");
    }
    let classified = github::dispatch(
        "channels.github.send_error_code",
        &json!({"status": response.status}),
    );
    failed(
        classified
            .as_ref()
            .ok()
            .and_then(|v| v["code"].as_str())
            .unwrap_or("unknown"),
    )
}

pub(super) fn request_target(base: &Url, current: &Url, target: &str) -> Option<Url> {
    if target.is_empty() {
        return None;
    }
    let target = current.join(target).ok()?;
    approved_origin(base, &target).then_some(target)
}

fn approved_origin(base: &Url, target: &Url) -> bool {
    target.origin() == base.origin()
        && target.username().is_empty()
        && target.password().is_none()
        && target.fragment().is_none()
}

fn read_account(client: &StorageV2Client) -> StorageResult<Option<GitHubAccount>> {
    let key = format!("u{}/account/github", client.owner_id());
    let payload = json!({"namespace": NAMESPACE, "key": key});
    let row = client.query("record.get", payload.as_object(), None, None)?;
    Ok(GitHubAccount::from_record(&row["value"]))
}

fn transition(operation: &str, payload: Value) -> StorageResult<Value> {
    outbox::dispatch(operation, &payload)
        .map_err(|_| protocol_error("GitHub outbox transition failed"))
}

fn failed(code: &str) -> Value {
    json!({"ok": false, "error": {"code": code}})
}

fn json_array(value: Value) -> StorageResult<Vec<Value>> {
    match value {
        Value::Array(rows) => Ok(rows),
        _ => Err(protocol_error("Outbox list returned a non-array")),
    }
}

pub(super) fn protocol_error(message: &str) -> StorageError {
    StorageError::new("database_protocol_error", message)
}

fn valid_id(id: &str) -> bool {
    id.strip_prefix("ob").is_some_and(|suffix| {
        suffix.len() == 32
            && suffix
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

pub(super) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
