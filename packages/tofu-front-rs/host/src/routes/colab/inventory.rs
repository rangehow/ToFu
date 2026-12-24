use super::*;
use colab::CredentialSource;
use std::time::Duration;

// Bound the whole enable transaction including the POST and all operation reads.
const ENABLE_DEADLINE: Duration = Duration::from_secs(20);
// Service Usage's default mutate/read quotas are per second.
const OPERATION_POLL: Duration = Duration::from_secs(1);

pub(super) struct LiveInventory {
    pub runtimes: Vec<Runtime>,
    pub specs: Vec<colab::AvailableSpec>,
    pub runtimes_authoritative: bool,
    pub warning: Option<&'static str>,
}

impl Access<'_> {
    async fn discovery(&self) -> Result<LiveInventory, AccessError> {
        match tokio::join!(self.runtimes(), self.specs()) {
            (Ok(runtimes), Ok(specs)) => Ok(LiveInventory {
                runtimes,
                specs,
                runtimes_authoritative: true,
                warning: None,
            }),
            (Err(AccessError::Reconnect), _) | (_, Err(AccessError::Reconnect)) => {
                Err(AccessError::Reconnect)
            }
            (Err(disabled @ AccessError::Disabled(_)), _)
            | (_, Err(disabled @ AccessError::Disabled(_))) => Err(disabled),
            // Tolerate partial Google discovery glitches so one failing sub-endpoint
            // does not prevent the user from seeing live runtimes or launching a GPU.
            (Ok(runtimes), Err(_)) => Ok(LiveInventory {
                runtimes,
                specs: Vec::new(),
                runtimes_authoritative: true,
                warning: Some("Could not refresh available Colab hardware specs right now."),
            }),
            (Err(_), Ok(specs)) => Ok(LiveInventory {
                runtimes: Vec::new(),
                specs,
                runtimes_authoritative: false,
                warning: Some("Could not refresh live Colab runtimes right now."),
            }),
            (Err(error), _) => Err(error),
        }
    }

    pub(super) async fn inventory(&self) -> Result<LiveInventory, AccessError> {
        // Concurrent inventory endpoints can both report the same disabled service.
        // Only this interactive path can initiate the single enable transaction.
        let disabled = match self.discovery().await {
            Err(error @ AccessError::Disabled(_)) => error,
            result => return result,
        };
        let (CredentialSource::CustomByo, Some(project)) =
            (self.source, self.project_id.as_deref())
        else {
            return Err(disabled);
        };
        if !matches!(
            tokio::time::timeout(ENABLE_DEADLINE, self.enable(project)).await,
            Ok(Some(()))
        ) {
            return Err(disabled);
        }
        self.discovery().await
    }

    async fn enable(&self, project: &str) -> Option<()> {
        let mut request = colab::enable_api(project)?;
        loop {
            let reply = self.send(request).await.ok()?;
            if !reply.status.is_success() || !reply.body["error"].is_null() {
                return None;
            }
            if reply.body["done"] == true {
                return Some(());
            }
            request = colab::service_operation(reply.body["name"].as_str()?)?;
            tokio::time::sleep(OPERATION_POLL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    #[derive(Default)]
    struct Google {
        requests: Mutex<Vec<String>>,
        failure: Option<&'static str>,
    }

    impl ColabTransport for Google {
        fn send<'a>(
            &'a self,
            owner: u64,
            request: ColabRequest,
            bearer: Option<&'a str>,
        ) -> Pin<Box<dyn Future<Output = Result<ColabReply, ColabNetworkError>> + Send + 'a>>
        {
            Box::pin(async move {
                assert_eq!((owner, bearer), (7, Some("owner-token")));
                let mut requests = self.requests.lock().unwrap();
                let path = request.url.path();
                requests.push(path.into());
                let mut status = StatusCode::OK;
                let body = match request.url.host_str().unwrap() {
                    "colaboratory.googleapis.com" => {
                        assert!(matches!(request.body, ColabBody::Empty));
                        if self.failure == Some("empty")
                            || (requests.iter().any(|r| r == "/v1/operations/op-1")
                                && self.failure != Some("still_disabled"))
                        {
                            json!({})
                        } else {
                            status = StatusCode::FORBIDDEN;
                            let reason = if self.failure == Some("iam") {
                                "IAM_PERMISSION_DENIED"
                            } else {
                                "SERVICE_DISABLED"
                            };
                            json!({"error":{"details":[{"reason":reason,"metadata":{"service":"colaboratory.googleapis.com"}}]}})
                        }
                    }
                    "serviceusage.googleapis.com" if path.ends_with(":enable") => {
                        assert_eq!(
                            path,
                            "/v1/projects/my-project/services/colaboratory.googleapis.com:enable"
                        );
                        assert!(matches!(request.body, ColabBody::Json(_)));
                        if self.failure == Some("forbidden") {
                            status = StatusCode::FORBIDDEN;
                        }
                        json!({"name":"operations/op-1"})
                    }
                    "serviceusage.googleapis.com" => {
                        assert_eq!(path, "/v1/operations/op-1");
                        assert!(matches!(request.body, ColabBody::Empty));
                        if self.failure == Some("operation") {
                            json!({"done":true,"error":{"code":7}})
                        } else {
                            json!({"done":true})
                        }
                    }
                    _ => panic!("unexpected provider"),
                };
                Ok(ColabReply { status, body })
            })
        }
    }

    fn access<'a>(
        google: &'a Google,
        source: CredentialSource,
        project: Option<&str>,
    ) -> Access<'a> {
        Access {
            transport: google,
            owner: 7,
            token: "owner-token".into(),
            grant_id: "grant".into(),
            source,
            project_id: project.map(String::from),
        }
    }

    #[tokio::test]
    async fn colab_disabled_enables_once_polls_and_retries_once() {
        for failure in [
            None,
            Some("forbidden"),
            Some("operation"),
            Some("still_disabled"),
        ] {
            let google = Google {
                failure,
                ..Default::default()
            };
            let result = access(&google, CredentialSource::CustomByo, Some("my-project"))
                .inventory()
                .await;
            if failure.is_some() {
                let Err(AccessError::Disabled(url)) = result else {
                    panic!("missing recovery link")
                };
                assert_eq!(url,"https://console.cloud.google.com/apis/library/colaboratory.googleapis.com?project=my-project");
            } else {
                assert!(result.is_ok());
            }
            let calls = google.requests.lock().unwrap();
            assert_eq!(calls.iter().filter(|r| r.ends_with(":enable")).count(), 1);
            assert_eq!(
                calls
                    .iter()
                    .filter(|r| r.starts_with("/v1/operations"))
                    .count(),
                usize::from(failure != Some("forbidden"))
            );
            assert_eq!(
                calls
                    .iter()
                    .filter(|r| r.as_str() == "/v1beta/runtimes")
                    .count(),
                if matches!(failure, None | Some("still_disabled")) {
                    2
                } else {
                    1
                }
            );
        }
    }

    #[tokio::test]
    async fn colab_empty_iam_builtin_and_missing_project_never_enable() {
        for (mode, project, failure) in [
            (CredentialSource::BuiltIn, Some("my-project"), None),
            (CredentialSource::CustomByo, None, None),
            (
                CredentialSource::CustomByo,
                Some("my-project"),
                Some("empty"),
            ),
            (CredentialSource::CustomByo, Some("my-project"), Some("iam")),
        ] {
            let google = Google {
                failure,
                ..Default::default()
            };
            let result = access(&google, mode, project).inventory().await;
            match failure {
                Some("empty") => assert!(result.is_ok()),
                Some("iam") => assert!(matches!(result, Err(AccessError::Provider(..)))),
                _ => assert!(
                    matches!(result,Err(AccessError::Disabled(url)) if url=="https://console.cloud.google.com/apis/library/colaboratory.googleapis.com")
                ),
            }
            assert_eq!(google.requests.lock().unwrap().len(), 2);
        }
    }
}
