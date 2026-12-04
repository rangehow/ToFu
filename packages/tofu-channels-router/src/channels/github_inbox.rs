//! Owner-scoped GitHub notifications polling and durable channel event admission.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use serde_json::{json, Value};
use tofu_storage_client::{StorageError, StorageResult, StorageV2Client};
use url::Url;

use super::contracts::channels_contract;
use super::github;
use super::github_sender::{
    now_ms, protocol_error, request_target, GitHubAccount, GitHubOutbound, GitHubRequest,
    GitHubRequestError, GitHubResponse, NAMESPACE, STORAGE_LIST_PAGE_SIZE,
};
use super::{model, policy, runtime};

pub struct GitHubInbox {
    storage: Arc<StorageV2Client>,
    outbound: Arc<dyn GitHubOutbound>,
}

struct Poll<'a> {
    inbox: &'a GitHubInbox,
    account: GitHubAccount,
    active: &'a dyn Fn() -> bool,
}

#[derive(Default)]
struct Thread {
    row: Value,
    title: String,
    notified: bool,
    pull: bool,
}

impl GitHubInbox {
    pub fn new(storage: Arc<StorageV2Client>, outbound: Arc<dyn GitHubOutbound>) -> Self {
        Self { storage, outbound }
    }

    /// Run one serial pass. The return is the next provider- or route-directed wake.
    pub fn run_pass(&self, active: impl Fn() -> bool) -> StorageResult<Option<i64>> {
        let account_key = format!("u{}/account/github", self.storage.owner_id());
        let snapshot = self.get(&account_key)?;
        let record = &snapshot["value"];
        let Some(account) = GitHubAccount::from_record(record) else {
            return Ok(None);
        };
        let Some(frontier) = record["frontierAtMs"].as_i64().filter(|n| *n > 0) else {
            // Previous native outbox-only records without a start frontier
            // cannot start polling an unbounded historical window.
            return Ok(None);
        };
        let now = now_ms();
        let due = record["poll"]["nextAtMs"].as_i64();
        if due.is_some_and(|due| due > now) || !active() {
            return Ok(due);
        }
        let poll = Poll {
            inbox: self,
            account,
            active: &active,
        };
        let mut notifications = poll.url("/notifications")?;
        notifications
            .query_pairs_mut()
            .append_pair("all", "true")
            .append_pair("since", &github::iso_seconds(frontier.saturating_sub(1000)))
            .append_pair(
                "per_page",
                &contract_number("notificationsPerPage").to_string(),
            );
        let first = match poll.get(
            notifications.clone(),
            Some((
                "If-Modified-Since",
                record["poll"]["lastModified"].as_str().unwrap_or_default(),
            )),
        ) {
            Ok(response) => response,
            Err(error) => return Ok(schedule_after(record, error, now)),
        };
        if !active() {
            return Ok(None);
        }
        let interval = first
            .header("x-poll-interval")
            .parse::<i64>()
            .ok()
            .filter(|n| *n > 0)
            .or(record["poll"]["intervalS"].as_i64());
        let mut scheduled = record.clone();
        let observed_at = now_ms();
        let provider_pause = first.resume_at_ms(observed_at);
        let next = provider_pause
            .into_iter()
            .chain(
                interval.map(|interval| observed_at.saturating_add(interval.saturating_mul(1000))),
            )
            .max();
        if provider_pause.is_some() || first.status == 401 {
            let (state, detail) = if first.status == 401 {
                ("needs_login", "GitHub rejected the saved token")
            } else {
                ("disconnected", "GitHub rate limited notification polling")
            };
            scheduled["status"] = json!({"state":state,"detail":detail,"updatedAtMs":observed_at,
                "connectedAtMs":null});
        }
        if !scheduled["poll"].is_object() {
            scheduled["poll"] = json!({});
        }
        scheduled["poll"]["intervalS"] = json!(interval);
        scheduled["poll"]["lastAtMs"] = json!(now);
        scheduled["poll"]["nextAtMs"] = json!(next);
        scheduled["poll"]["providerRetryAtMs"] = json!(provider_pause);
        let Some(schedule_receipt) = self.put(&account_key, &snapshot, &scheduled)? else {
            return Ok(None);
        };
        if !matches!(first.status, 200 | 304) {
            return Ok(next);
        }
        let result = poll.admit(
            &account_key,
            &schedule_receipt,
            scheduled,
            notifications,
            first,
            frontier,
            now,
        );
        match result {
            Ok(()) => Ok(next),
            Err(PollError::Storage(error)) if error.code == "database_conflict" => Ok(next),
            Err(PollError::Storage(error)) => match next {
                Some(at) => Ok(Some(at)),
                None => Err(error),
            },
            Err(PollError::Retry(at)) => {
                let resume = at.into_iter().chain(next).max();
                if at.is_some() && active() {
                    let mut scheduled = schedule_receipt["value"].clone();
                    scheduled["poll"]["nextAtMs"] = json!(resume);
                    scheduled["poll"]["providerRetryAtMs"] = json!(at);
                    self.put(&account_key, &schedule_receipt, &scheduled)?;
                }
                Ok(resume)
            }
        }
    }

    fn get(&self, key: &str) -> StorageResult<Value> {
        let payload = json!({"namespace":NAMESPACE,"key":key});
        self.storage
            .query("record.get", payload.as_object(), None, None)
    }

    fn put(&self, key: &str, row: &Value, value: &Value) -> StorageResult<Option<Value>> {
        let payload = json!({"namespace":NAMESPACE,"key":key,"value":value,
            "expected_version":row["version"].as_u64().unwrap_or_default()});
        match self
            .storage
            .command("record.put", payload.as_object(), None, None)
        {
            Ok(receipt) if receipt["version"].is_u64() => {
                Ok(Some(json!({"version":receipt["version"],"value":value})))
            }
            Ok(_) => Err(protocol_error("GitHub inbox receipt missing version")),
            Err(error) if error.code == "database_conflict" => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn watches(&self, active: &dyn Fn() -> bool) -> StorageResult<BTreeMap<String, Thread>> {
        let prefix = format!("u{}/thread/github:", self.storage.owner_id());
        let mut result = BTreeMap::new();
        let mut after = String::new();
        while active() {
            let mut payload = json!({"namespace":NAMESPACE,"prefix":prefix,
                "limit":STORAGE_LIST_PAGE_SIZE,"include_value":true});
            if !after.is_empty() {
                payload["after_key"] = json!(after);
            }
            let page = self
                .storage
                .query("record.list", payload.as_object(), None, None)?;
            let rows = page
                .as_array()
                .ok_or_else(|| protocol_error("Invalid GitHub thread page"))?;
            for row in rows {
                let Some(key) = row["value"]["key"].as_str() else {
                    continue;
                };
                if row["value"]["mode"] == "watch"
                    && row["value"]["github"]["unavailable"] != true
                    && row["key"] == format!("u{}/thread/{key}", self.storage.owner_id())
                {
                    result.insert(
                        key.to_owned(),
                        Thread {
                            row: row.clone(),
                            ..Thread::default()
                        },
                    );
                }
            }
            if rows.len() < STORAGE_LIST_PAGE_SIZE {
                break;
            }
            let last = rows
                .last()
                .and_then(|row| row["key"].as_str())
                .unwrap_or_default();
            if last <= after.as_str() {
                return Err(protocol_error("GitHub thread page did not advance"));
            }
            after = last.to_owned();
        }
        Ok(result)
    }
}

enum PollError {
    Storage(StorageError),
    Retry(Option<i64>),
}
impl From<StorageError> for PollError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl Poll<'_> {
    fn url(&self, path: &str) -> StorageResult<Url> {
        Url::parse(&format!(
            "{}{path}",
            self.account.base.as_str().trim_end_matches('/')
        ))
        .map_err(|_| protocol_error("Invalid GitHub API URL"))
    }

    fn get(
        &self,
        mut url: Url,
        condition: Option<(&str, &str)>,
    ) -> Result<GitHubResponse, GitHubRequestError> {
        let mut visited = HashSet::new();
        while (self.active)() && visited.insert(url.clone()) {
            let response = self.inbox.outbound.get_conditional(
                GitHubRequest {
                    owner_id: self.inbox.storage.owner_id(),
                    credential_name: &self.account.credential,
                    github_user_id: &self.account.uid,
                    api_base_url: &self.account.base,
                    url: &url,
                    api_version: github::api_version(),
                    body: None,
                },
                condition,
            )?;
            if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            url = request_target(&self.account.base, &url, response.header("location"))
                .ok_or(GitHubRequestError::Ambiguous)?;
        }
        Err(GitHubRequestError::Ambiguous)
    }

    fn pages(&self, mut url: Url, mut response: GitHubResponse) -> Result<Vec<Value>, PollError> {
        let mut result = Vec::new();
        let mut seen = HashSet::new();
        while (self.active)() && seen.insert(url.clone()) {
            if response.status != 200 {
                return Err(PollError::Retry(response.resume_at_ms(now_ms())));
            }
            let rows = response
                .body
                .as_array()
                .ok_or_else(|| protocol_error("Invalid GitHub response page"))?;
            result.extend(rows.iter().cloned());
            let link = github::parse_link_rel(response.header("link"), "next");
            if link.is_empty() {
                return Ok(result);
            }
            // GitHub may supply an absolute or relative link. Resolve it
            // against this URL and enforce the credential's original origin.
            url = request_target(&self.account.base, &url, &link).ok_or(PollError::Retry(None))?;
            response = self.get(url.clone(), None).map_err(request_error)?;
        }
        Err(PollError::Retry(None))
    }

    #[allow(clippy::too_many_arguments)]
    fn admit(
        &self,
        account_key: &str,
        receipt: &Value,
        mut adjusted: Value,
        notifications: Url,
        first: GitHubResponse,
        frontier: i64,
        now: i64,
    ) -> Result<(), PollError> {
        let skew =
            github::http_date_ms(first.header("date")).map_or(0, |date| now.saturating_sub(date));
        let last_modified = if first.status == 200 {
            first.header("last-modified").to_owned()
        } else {
            String::new()
        };
        let mut threads = self.inbox.watches(self.active)?;
        let mut newest = frontier;
        if first.status == 200 {
            for item in self.pages(notifications, first)? {
                let projected = github::notification_thread(&item);
                let Some(key) = projected["thread"]["str"].as_str() else {
                    continue;
                };
                newest = newest.max(
                    github::parse_time_ms(item["updated_at"].as_str().unwrap_or_default())
                        .unwrap_or(frontier),
                );
                let entry = threads.entry(key.to_owned()).or_default();
                entry.notified = true;
                entry.pull = projected["is_pull"] == true;
                entry.title = projected["title"].as_str().unwrap_or_default().to_owned();
            }
        }
        for (key, thread) in threads {
            self.check_account(account_key, receipt)?;
            self.read_thread(&key, thread, &adjusted, frontier, skew, || {
                self.check_account(account_key, receipt)
            })?;
        }
        self.check_account(account_key, receipt)?;
        if !last_modified.is_empty() {
            adjusted["poll"]["lastModified"] = json!(last_modified);
        }
        adjusted["frontierAtMs"] = json!(newest);
        if adjusted["status"]["state"] != "connected" {
            adjusted["status"] =
                json!({"state":"connected","detail":"","updatedAtMs":now,"connectedAtMs":now});
        }
        if adjusted != receipt["value"] {
            self.inbox.put(account_key, receipt, &adjusted)?;
        }
        Ok(())
    }

    fn check_account(&self, key: &str, receipt: &Value) -> Result<(), PollError> {
        if !(self.active)() {
            return Err(PollError::Retry(None));
        }
        if self.inbox.get(key)?["version"] != receipt["version"] {
            return Err(StorageError::new(
                "database_conflict",
                "GitHub account changed during polling",
            )
            .into());
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn read_thread(
        &self,
        key: &str,
        thread: Thread,
        account: &Value,
        frontier: i64,
        skew: i64,
        current: impl Fn() -> Result<(), PollError>,
    ) -> Result<(), PollError> {
        let parsed = model::ThreadKey::parse(key)
            .map_err(|_| protocol_error("Invalid GitHub thread key"))?;
        let (repo, number) = parsed
            .external_id
            .split_once('#')
            .ok_or_else(|| protocol_error("Invalid GitHub issue key"))?;
        let row_key = format!("u{}/thread/{key}", self.inbox.storage.owner_id());
        let row = if thread.row.is_null() {
            self.inbox.get(&row_key)?
        } else {
            thread.row
        };
        let mut record = row["value"].clone();
        if !record.is_object() {
            record = runtime::dispatch(
                "channels.store.default_thread",
                &json!({"key":key,"kind":parsed.kind}),
            )
            .map_err(|_| protocol_error("Invalid GitHub thread projection"))?["thread"]
                .clone();
        }
        let mode = policy::effective_mode(&parsed, Some(&record), Some(account));
        if !thread.title.is_empty() {
            record["title"] = json!(thread.title);
        }
        if mode != "ignore" {
            let window = github::dispatch(
                "channels.github.thread_window",
                &json!({"record":record,"frontier":frontier,"skew":skew}),
            )
            .map_err(|_| protocol_error("Invalid GitHub thread cursor"))?;
            let start = window["start"].as_i64().unwrap_or(frontier);
            let floor = window["floor"].as_i64().unwrap_or_default();
            let path = format!("/repos/{repo}/issues/{number}");
            let mut state = record["github"]
                .as_object()
                .cloned()
                .map(Value::Object)
                .unwrap_or(json!({}));
            let original_state = state.clone();
            let mut events = Vec::new();
            if state["createdAtMs"].as_i64().unwrap_or_default() == 0 {
                let response = self.get(self.url(&path)?, None).map_err(request_error)?;
                if matches!(response.status, 404 | 410) {
                    state["unavailable"] = json!(true);
                } else if response.status == 200 && response.body.is_object() {
                    let issue = response.body;
                    let created =
                        github::parse_time_ms(issue["created_at"].as_str().unwrap_or_default())
                            .ok_or_else(|| protocol_error("GitHub issue creation time missing"))?;
                    state["createdAtMs"] = json!(created);
                    state["isPullRequest"] =
                        json!(issue["pull_request"].is_object() || thread.pull);
                    state["htmlUrl"] = issue["html_url"].clone();
                    if let Some(title) = issue["title"].as_str() {
                        record["title"] = json!(title);
                    }
                    if created > start {
                        events.push(
                            github::issue_event(&issue, key, &account["identity"])
                                .map_err(|_| protocol_error("Invalid GitHub opening post"))?,
                        );
                    }
                } else {
                    return Err(PollError::Retry(response.resume_at_ms(now_ms())));
                }
            }
            if thread.notified && state["createdAtMs"].as_i64().is_some() {
                state
                    .as_object_mut()
                    .expect("GitHub state")
                    .remove("unavailable");
            }
            if state["unavailable"] != true {
                let title = record["title"].as_str().unwrap_or_default();
                let mut lists = vec![("issueComments", format!("{path}/comments"), "issueComment")];
                if thread.pull || state["isPullRequest"] == true {
                    lists.push((
                        "reviewComments",
                        format!("/repos/{repo}/pulls/{number}/comments"),
                        "reviewComment",
                    ));
                }
                for (name, path, kind) in lists {
                    if !self.comments(
                        &mut state,
                        &mut events,
                        name,
                        &path,
                        kind,
                        key,
                        title,
                        account,
                        start,
                        floor,
                    )? {
                        break;
                    }
                }
            }
            if state["unavailable"] != true {
                current()?;
                if row["version"] != self.inbox.get(&row_key)?["version"] {
                    return Err(StorageError::new(
                        "database_conflict",
                        "GitHub thread changed during polling",
                    )
                    .into());
                }
                for event in events.iter().filter(|event| !event.is_null()) {
                    if !(self.active)() {
                        return Err(PollError::Retry(None));
                    }
                    self.claim_event(key, event, &mode, account)?;
                    record["lastEventAtMs"] = json!(record["lastEventAtMs"]
                        .as_i64()
                        .unwrap_or_default()
                        .max(event["sent_at_ms"].as_i64().unwrap_or_default()));
                }
            }
            if state["unavailable"] == true {
                state = original_state;
                state["unavailable"] = json!(true);
            }
            record["github"] = state;
        }
        if !(self.active)() {
            return Err(PollError::Retry(None));
        }
        current()?;
        if record != row["value"] && self.inbox.put(&row_key, &row, &record)?.is_none() {
            return Err(StorageError::new(
                "database_conflict",
                "GitHub thread changed during polling",
            )
            .into());
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn comments(
        &self,
        state: &mut Value,
        events: &mut Vec<Value>,
        name: &str,
        path: &str,
        kind: &str,
        key: &str,
        title: &str,
        account: &Value,
        start: i64,
        floor: i64,
    ) -> Result<bool, PollError> {
        let cursor = state["cursors"][name].as_i64().unwrap_or_default();
        // GitHub filters by updated time. Keep the last second inclusive
        // so comments sharing a timestamp are replayed through their claims.
        let since = github::iso_seconds(if cursor == 0 {
            start
        } else {
            cursor.saturating_sub(1000).max(floor)
        });
        let known = &state["etags"][name];
        let etag = known["etag"]
            .as_str()
            .filter(|_| known["since"] == since)
            .unwrap_or_default();
        let mut url = self.url(path)?;
        url.query_pairs_mut()
            .append_pair("since", &since)
            .append_pair("per_page", &contract_number("listPerPage").to_string());
        let first = self
            .get(url.clone(), Some(("If-None-Match", etag)))
            .map_err(request_error)?;
        if matches!(first.status, 404 | 410) {
            state["unavailable"] = json!(true);
            return Ok(false);
        }
        if first.status == 304 {
            return Ok(true);
        }
        let etag = first.header("etag").to_owned();
        let rows = self.pages(url, first)?;
        let comment_kind = channels_contract()["x-github"]["contentKinds"][kind]
            .as_i64()
            .expect("GitHub content kind");
        let mut newest = cursor;
        for row in &rows {
            let Some(updated) = row["updated_at"].as_str().and_then(github::parse_time_ms) else {
                return Err(protocol_error("GitHub comment update time missing").into());
            };
            newest = newest.max(updated);
            let (reply, author) = if kind == "reviewComment" {
                self.review_parent(path, row, &rows, comment_kind)?
            } else {
                (String::new(), String::new())
            };
            let event = github::comment_event(
                row,
                key,
                comment_kind,
                &account["identity"],
                title,
                &reply,
                &author,
            )
            .map_err(|_| protocol_error("Invalid GitHub comment projection"))?;
            if !event.is_null() {
                events.push(event);
            }
        }
        state["etags"][name] = json!({"since":since,"etag":etag});
        if newest > cursor {
            state["cursors"][name] = json!(newest);
        }
        Ok(true)
    }

    fn review_parent(
        &self,
        path: &str,
        row: &Value,
        rows: &[Value],
        kind: i64,
    ) -> Result<(String, String), PollError> {
        let Some(id) = row["in_reply_to_id"].as_i64().filter(|id| *id > 0) else {
            return Ok((String::new(), String::new()));
        };
        let fetched;
        let parent = if let Some(parent) = rows.iter().find(|parent| parent["id"] == id) {
            parent
        } else {
            let (repository, _) = path
                .rsplit_once("/pulls/")
                .ok_or_else(|| protocol_error("Invalid review-comment path"))?;
            let response = self
                .get(
                    self.url(&format!("{repository}/pulls/comments/{id}"))?,
                    None,
                )
                .map_err(request_error)?;
            match response.status {
                200 if response.body["id"] == id => {
                    fetched = response.body;
                    &fetched
                }
                404 | 410 => return Ok((String::new(), String::new())),
                _ => return Err(PollError::Retry(response.resume_at_ms(now_ms()))),
            }
        };
        github::comment_reference(parent, kind)
            .map_err(|_| protocol_error("Invalid GitHub review-comment parent").into())
    }

    fn claim_event(
        &self,
        thread: &str,
        event: &Value,
        mode: &str,
        account: &Value,
    ) -> Result<(), PollError> {
        let external = event["external_id"].as_str().unwrap_or_default();
        let order =
            model::order_key(external).map_err(|_| protocol_error("Invalid GitHub event ID"))?;
        let sender = event["sender_id"].as_str().unwrap_or_default();
        let owner = self.inbox.storage.owner_id();
        let owner_uid = policy::owner_uid(Some(account));
        if let Some(marker) = event["outbox_marker"]
            .as_str()
            .filter(|marker| marker.starts_with("ob"))
        {
            if sender == owner_uid {
                let own = self.inbox.get(&format!("u{owner}/outbox/{marker}"))?;
                if own["value"]["thread"] == thread
                    && own["value"]["id"] == marker
                    && matches!(
                        own["value"]["state"].as_str(),
                        Some("sending" | "unknown" | "sent")
                    )
                {
                    return Ok(());
                }
            }
        }
        let mentions = event["mentioned_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let disposition = policy::classify_event(
            "github",
            false,
            sender,
            "user",
            &mentions,
            false,
            event["reply_to_sender_id"].as_str().unwrap_or_default(),
            mode,
            &owner_uid,
            false,
        )
        .map_err(|_| protocol_error("Invalid GitHub event policy"))?;
        if disposition == "drop" {
            return Ok(());
        }
        let key = format!("u{owner}/event/{thread}/{order}");
        let event_id = format!("{thread}/{external}");
        let value = json!({"eventId":event_id,"thread":thread,"externalId":external,
            "senderId":sender,"senderName":event["sender_name"],"senderKind":"user",
            "text":event["text"],"sentAtMs":event["sent_at_ms"],"threadTitle":event["thread_title"],
            "messageType":event["message_type"],"mentionedIds":mentions,"mentionsAll":false,
            "replyToExternalId":event["reply_to_external_id"].as_str().unwrap_or_default(),
            "replyToSenderId":event["reply_to_sender_id"].as_str().unwrap_or_default(),
            "replyToMessageId":"","clientId":"","url":event["url"],"media":[],
            "disposition":disposition,"state":"pending","deliveries":[],"recordedAtMs":now_ms(),
            "ingressSource":super::pending_delivery::github_source(&self.inbox.storage,&self.account)});
        if self.inbox.put(&key, &Value::Null, &value)?.is_none()
            && self.inbox.get(&key)?["value"]["eventId"] != event_id
        {
            return Err(protocol_error("Conflicting GitHub event claim").into());
        }
        Ok(())
    }
}

fn request_error(error: GitHubRequestError) -> PollError {
    PollError::Retry(match error {
        GitHubRequestError::NotSubmitted { retry_after_ms } => retry_after_ms
            .filter(|delay| *delay > 0)
            .map(|delay| now_ms().saturating_add(delay)),
        GitHubRequestError::Ambiguous => None,
    })
}

fn schedule_after(record: &Value, error: GitHubRequestError, now: i64) -> Option<i64> {
    let PollError::Retry(shared) = request_error(error) else {
        unreachable!()
    };
    shared.or_else(|| {
        record["poll"]["intervalS"]
            .as_i64()
            .filter(|s| *s > 0)
            .map(|interval| now.saturating_add(interval.saturating_mul(1000)))
    })
}

fn contract_number(key: &str) -> u64 {
    channels_contract()["x-github"][key]
        .as_u64()
        .expect("GitHub page size")
}
