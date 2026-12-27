//! Recover the replay terminal for an owned, published motion job on disk.

use super::*;
use crate::routes::{tasks, v4_json_response, v4_problem_with_code, v4_service_unavailable};
use http::StatusCode;
use std::fs;
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_bounded;

pub(super) fn dispatch(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let poll = path.strip_prefix("/api/v4/motion/videos/poll/");
    let raw_id = poll.or_else(|| path.strip_prefix("/api/v4/motion/videos/abort/"))?;
    let task = percent_decode_segment(raw_id)?;
    let not_found = || v4_not_found(method, "not_found", path, request_id);
    if !valid_motion_job_id(&task) {
        return Some(not_found());
    }
    let job = routes
        .data_dir()
        .join("motion_video")
        .join("jobs")
        .join(&task);
    match fs::symlink_metadata(&job) {
        Ok(meta) if meta.is_dir() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        _ => return Some(not_found()),
    }
    let manifest_path = job.join("job.json");
    let manifest = read_regular_nofollow_bounded(&manifest_path, MAX_FRAME_BODY_BYTES)
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok());
    let Some(manifest) = manifest.filter(|value| {
        manifest_owner(value) == Some(owner) && motion_tenant_matches(routes, &task, tenant, value)
    }) else {
        return Some(not_found());
    };
    let durable_film =
        task.starts_with(FILM_TASK_PREFIX) && manifest["film_publication_version"] == 1;
    if durable_film && poll.is_none() {
        return Some(match manifest["state"].as_str() {
            Some("done" | "degraded" | "aborted" | "failed" | "error") => v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "motion_task_not_cancellable",
                "The motion task has already settled.",
                path,
                request_id,
            ),
            _ => v4_service_unavailable(
                method,
                "No live owner can cancel the motion job.",
                path,
                request_id,
            ),
        });
    }
    // An owned legacy abort request can still enter the runtime's cancellation path.
    poll?;
    let (status, result, error) = match manifest["state"].as_str() {
        Some("done" | "degraded")
            if regular_file(&job.join("final.mp4"))
                && (!durable_film
                    || (manifest["duration"]
                        .as_f64()
                        .is_some_and(|duration| duration.is_finite() && duration > 0.0)
                        && fs::symlink_metadata(job.join("final.mp4"))
                            .is_ok_and(|media| media.len() > 0))) =>
        {
            (
                "done",
                json!({"task_id":task,"final_path":"final.mp4","duration":manifest["duration"].as_f64().filter(|duration| duration.is_finite() && *duration > 0.0)}),
                Value::Null,
            )
        }
        Some("aborted" | "cancelled") => ("aborted", Value::Null, Value::Null),
        Some("failed" | "error") => (
            "error",
            Value::Null,
            json!({"kind":"motion_render_failed","message":"The motion job failed."}),
        ),
        _ => {
            return Some(v4_service_unavailable(
                method,
                "The motion job has no confirmed terminal result.",
                path,
                request_id,
            ))
        }
    };
    let requested = tasks::safe_replay_cursor(query);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "format":tasks::TASK_REPLAY_FORMAT,
            "taskId":task,"status":status,"done":true,"events":[],
            "cursor":{"requested":requested,"next":0,"reset":requested != 0},
            "next_cursor":0,"result":result,"error":error,
        }),
        request_id,
    ))
}

fn manifest_owner(manifest: &Value) -> Option<i64> {
    let value = &manifest["user_id"];
    value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|owner| *owner > 0)
}

fn regular_file(path: &std::path::Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use http_body_util::BodyExt;
    use std::sync::Arc;

    struct DiskJobsOnly;
    impl ApiStoragePort for DiskJobsOnly {
        fn query(&self, _: &str, _: &Map<String, Value>) -> Result<Value, RouteStorageError> {
            panic!("finished motion poll reads the manifest")
        }
        fn command(
            &self,
            _: &str,
            _: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            panic!("finished motion poll never writes")
        }
    }

    fn principal(owner: i64) -> AuthContext {
        AuthContext {
            key_id: format!("test-{owner}"),
            name: "media test".into(),
            scopes: ["chat"].into_iter().map(str::to_owned).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: String::new(),
            tenant_id: None,
        }
        .validate()
        .unwrap()
    }

    #[tokio::test]
    async fn completed_job_uses_owner_scoped_replay_after_process_restart() {
        let suffix = crate::routes::random_hex(12).unwrap();
        let data = std::env::temp_dir().join(format!("motion-poll-{suffix}"));
        let job = data.join("motion_video/jobs/film");
        fs::create_dir_all(&job).unwrap();
        fs::write(
            job.join("job.json"),
            br#"{"user_id":"41","state":"done","duration":8,"private_metadata":"hidden"}"#,
        )
        .unwrap();
        fs::write(job.join("final.mp4"), b"published film").unwrap();
        let routes = NativeRoutes::with_store(Arc::new(DiskJobsOnly)).with_data_dir(data.clone());
        let headers = HeaderMap::new();
        let poll = "/api/v4/motion/videos/poll/film";
        for (user, expected) in [(42, StatusCode::NOT_FOUND), (41, StatusCode::OK)] {
            let owner = principal(user);
            let response = handle(
                &routes,
                &Method::GET,
                poll,
                Some("cursor=25"),
                &headers,
                b"",
                Some(&owner),
                "restored-poll",
            )
            .await
            .unwrap();
            assert_eq!(response.status(), expected);
            if expected == StatusCode::OK {
                let bytes = response.into_body().collect().await.unwrap().to_bytes();
                let result: Value = serde_json::from_slice(&bytes).unwrap();
                let replay = &result["data"];
                assert_eq!(replay["format"], tasks::TASK_REPLAY_FORMAT);
                assert_eq!(replay["status"], "done");
                assert_eq!(replay["cursor"]["reset"], true);
                assert_eq!(replay["result"]["duration"], 8.0);
                assert!(replay.get("private_metadata").is_none());
            }
        }
        fs::remove_file(job.join("final.mp4")).unwrap();
        let response = handle(
            &routes,
            &Method::GET,
            poll,
            None,
            &headers,
            b"",
            Some(&principal(41)),
            "missing-film",
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let abort = handle(
            &routes,
            &Method::POST,
            "/api/v4/motion/videos/abort/film",
            None,
            &headers,
            b"",
            Some(&principal(42)),
            "foreign-abort",
        )
        .await
        .unwrap();
        assert_eq!(abort.status(), StatusCode::NOT_FOUND);
        fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn scoped_film_replays_only_for_its_tenant_and_owner() {
        let suffix = crate::routes::random_hex(16).unwrap();
        let data = std::env::temp_dir().join(format!("motion-poll-{suffix}"));
        let task = format!("{FILM_TASK_PREFIX}{suffix}");
        let job = data.join("motion_video/jobs").join(&task);
        fs::create_dir_all(&job).unwrap();
        let manifest = json!({"task_id":task,"user_id":41,"tenant_id":"17","film_publication_version":1,
            "state":"done","duration":8.0});
        fs::write(job.join("job.json"), serde_json::to_vec(&manifest).unwrap()).unwrap();
        fs::write(job.join("final.mp4"), b"published film").unwrap();
        let routes = NativeRoutes::with_store(Arc::new(DiskJobsOnly)).with_data_dir(data.clone());
        let poll = format!("/api/v4/motion/videos/poll/{task}");
        let abort = format!("/api/v4/motion/videos/abort/{task}");
        let headers = HeaderMap::new();
        for (user, tenant, expected) in [
            (41, "18", StatusCode::NOT_FOUND),
            (42, "17", StatusCode::NOT_FOUND),
            (41, "17", StatusCode::OK),
        ] {
            let mut caller = principal(user);
            caller.tenant_id = Some(tenant.to_owned());
            let response = handle(
                &routes,
                &Method::GET,
                &poll,
                Some("cursor=25"),
                &headers,
                b"",
                Some(&caller),
                "film-durable-poll",
            )
            .await
            .unwrap();
            assert_eq!(response.status(), expected);
            if expected == StatusCode::OK {
                let bytes = response.into_body().collect().await.unwrap().to_bytes();
                let result: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(result["data"]["events"], json!([]));
                assert_eq!(result["data"]["status"], "done");
                assert_eq!(result["data"]["cursor"]["reset"], true);
            }
            let response = handle(
                &routes,
                &Method::POST,
                &abort,
                None,
                &headers,
                b"",
                Some(&caller),
                "film-durable-abort",
            )
            .await
            .unwrap();
            assert_eq!(
                response.status(),
                if expected == StatusCode::OK {
                    StatusCode::CONFLICT
                } else {
                    expected
                }
            );
        }
        fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn rejects_symlinked_fifo_and_oversized_job_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let job = data.join("motion_video/jobs/film");
        fs::create_dir_all(&job).unwrap();
        fs::write(job.join("final.mp4"), b"published film").unwrap();
        let routes = NativeRoutes::with_store(Arc::new(DiskJobsOnly)).with_data_dir(data);
        let headers = HeaderMap::new();
        let poll = "/api/v4/motion/videos/poll/film";
        let valid = r#"{"user_id":1,"state":"done","duration":8.0}"#;
        let manifest_path = job.join("job.json");

        #[cfg(unix)]
        {
            let real_manifest = tmp.path().join("real-job.json");
            fs::write(&real_manifest, valid).unwrap();
            std::os::unix::fs::symlink(&real_manifest, &manifest_path).unwrap();
            let resp = handle(
                &routes,
                &Method::GET,
                poll,
                None,
                &headers,
                b"",
                Some(&principal(1)),
                "symlink-job",
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
            fs::remove_file(&manifest_path).unwrap();
        }

        fs::write(&manifest_path, valid).unwrap();
        let resp = handle(
            &routes,
            &Method::GET,
            poll,
            None,
            &headers,
            b"",
            Some(&principal(1)),
            "valid-job",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        fs::remove_file(&manifest_path).unwrap();

        #[cfg(unix)]
        {
            crate::test_fs_helpers::make_fifo(&manifest_path);
            let resp = crate::test_fs_helpers::run_async_no_fifo_block(
                &manifest_path,
                false,
                "finished_poll FIFO",
                handle(
                    &routes,
                    &Method::GET,
                    poll,
                    None,
                    &headers,
                    b"",
                    Some(&principal(1)),
                    "fifo-job",
                ),
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
            fs::remove_file(&manifest_path).unwrap();
        }

        let mut payload =
            serde_json::to_string(&json!({"user_id":1,"state":"done","duration":8.0})).unwrap();
        payload.push_str(&" ".repeat(
            tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES + 1 - payload.len(),
        ));
        fs::write(&manifest_path, payload).unwrap();
        let resp = handle(
            &routes,
            &Method::GET,
            poll,
            None,
            &headers,
            b"",
            Some(&principal(1)),
            "oversize-job",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }
}
