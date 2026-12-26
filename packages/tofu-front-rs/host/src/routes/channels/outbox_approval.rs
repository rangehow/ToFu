// An owner approval publishes the owned conversation draft and its queue indexes.

use super::*;

pub(super) async fn approve(
    routes: &NativeRoutes,
    item_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(ctx) = principal else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !ctx.has_scope("conversations") {
        return v4_forbidden(method, "conversations scope required", path, request_id);
    }
    let outbox_key = format!("u{owner}/outbox/{item_id}");
    let mut conflict = None;
    let item = loop {
        let (mut item, item_version) = match store_get(routes, &outbox_key).await {
            Ok((Some(item), version)) => (item, version),
            Ok((None, _)) => {
                return channel_error(
                    method,
                    "not_found",
                    "Outbox item not found",
                    path,
                    request_id,
                )
            }
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        };
        match item.get("state").and_then(Value::as_str).unwrap_or("") {
            "queued" | "sending" | "unknown" | "sent" => break item,
            "draft" => {}
            state => {
                return channel_error(
                    method,
                    "invalid_state",
                    &format!("Only drafts can be approved (state {state})"),
                    path,
                    request_id,
                )
            }
        }
        let thread_id = item.get("thread").and_then(Value::as_str).unwrap_or("");
        let Ok(key) = parse_thread_key(thread_id) else {
            return channel_error(
                method,
                "invalid_thread",
                INVALID_THREAD_KEY_DETAIL,
                path,
                request_id,
            );
        };
        if key.canonical != thread_id || item.get("id").and_then(Value::as_str) != Some(item_id) {
            return channel_error(
                method,
                "invalid_outbox_item",
                "Stored outbox identity differs",
                path,
                request_id,
            );
        }
        let (thread, thread_version) =
            match store_get(routes, &format!("u{owner}/thread/{thread_id}")).await {
                Ok(pair) => pair,
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            };
        let versions = (item_version, thread_version);
        if let Some((failed_versions, error)) = conflict.take() {
            if versions == failed_versions {
                // A third record (the new active index) can conflict without either
                // owner record advancing. Retrying that exact write cannot succeed.
                return v4_storage_problem(method, &error, path, request_id, true);
            }
        }
        let mut thread = thread.unwrap_or_else(|| {
            Map::from_iter([
                ("key".to_owned(), json!(key.canonical)),
                ("kind".to_owned(), json!(key.kind)),
                ("title".to_owned(), json!("")),
                ("mode".to_owned(), Value::Null),
                ("replyPolicy".to_owned(), Value::Null),
                ("subscribers".to_owned(), json!([])),
                ("watermark".to_owned(), Value::Null),
                ("sinceMs".to_owned(), Value::Null),
                ("lastEventAtMs".to_owned(), Value::Null),
            ])
        });
        let previous = item.get("queueSeq").and_then(Value::as_u64).unwrap_or(0);
        let Some(sequence) = thread
            .get("outboxSeq")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .checked_add(1)
            .filter(|value| *value > previous && i64::try_from(*value).is_ok())
        else {
            return channel_error(
                method,
                "invalid_outbox_item",
                "Outbox sequence does not advance",
                path,
                request_id,
            );
        };
        thread.insert("outboxSeq".into(), json!(sequence));
        let now = now_millis();
        item.insert("state".into(), json!("queued"));
        item.insert("queueSeq".into(), json!(sequence));
        item.insert("queuedAtMs".into(), json!(now));
        item.insert("updatedAtMs".into(), json!(now));
        item.insert("error".into(), Value::Null);
        item.insert(
            "decision".into(),
            json!({"kind":"approved","by":"owner_settings","atMs":now,"turnId":""}),
        );
        let payload = Map::from_iter([
            ("namespace".into(), json!(CHANNELS_NAMESPACE)),
            ("user_id".into(), json!(owner)),
            (
                "channels_approval".into(),
                json!({
                    "item_id":item_id,"item_version":item_version,"previous_queue_seq":previous,"item":item,
                    "thread_version":thread_version,"thread":thread,
                }),
            ),
        ]);
        let command_id = match random_hex(16) {
            Ok(suffix) => format!("channels-approve:{suffix}"),
            Err(message) => {
                return v4_storage_problem(
                    method,
                    &RouteStorageError::new("database_unavailable", message, true, Some(100), None),
                    path,
                    request_id,
                    false,
                )
            }
        };
        match routes
            .command("record.put", payload, Some(command_id))
            .await
        {
            Ok(receipt)
                if receipt["key"] == outbox_key
                    && receipt["version"].as_i64() == item_version.checked_add(1) =>
            {
                break item
            }
            Ok(_) => {
                return channel_error(
                    method,
                    "engine_error",
                    "Storage did not confirm outbox approval",
                    path,
                    request_id,
                )
            }
            Err(error) if error.code == "database_conflict" => conflict = Some((versions, error)),
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        }
    };

    // A wake is advisory. The item and its active index are already committed.
    if let Some(hub) = routes.push_hub() {
        let frame = json!({
            "type": "approval.approved",
            "item_id": item_id,
            "thread": item.get("thread").and_then(Value::as_str).unwrap_or(""),
            "state": item.get("state").and_then(Value::as_str).unwrap_or("queued"),
        })
        .to_string();
        hub.deliver(
            "approval",
            item_id,
            &owner.to_string(),
            None,
            std::sync::Arc::from(frame),
        );
    }
    routes.notify_attention_changed(owner, "outbox_draft");
    if item.get("state").and_then(Value::as_str) != Some("sent") {
        routes.channel_outbox_wake().notify_one();
        if let Some(execution) = routes.task_execution().cloned() {
            let _ = crate::spawn_blocking(move || execution.wake_channel_outbox(owner)).await;
        }
    }
    let titles = match hydrate_thread_titles(routes, owner, std::slice::from_ref(&item)).await {
        Ok(titles) => titles,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let thread = item.get("thread").and_then(Value::as_str).unwrap_or("");
    match outbox_item_view(&item, titles.get(thread).map(String::as_str).unwrap_or("")) {
        Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
        Err(message) => channel_error(method, "invalid_outbox_item", message, path, request_id),
    }
}
