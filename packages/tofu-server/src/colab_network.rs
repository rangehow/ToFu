//! Binds the front host's Colab protocol to Tofu's shared outbound network.

use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex},
};
use tofu_front_host::routes::colab::{
    ColabBody, ColabNetworkError, ColabReply, ColabRequest, ColabTransport,
};
use tofu_mcp::network::{native::NativeNetworkBinding, NetworkClient};
use tokio::runtime::Handle;

pub(crate) struct ColabNetwork {
    config_dir: PathBuf,
    clients: Mutex<HashMap<u64, Arc<NetworkClient>>>,
}

impl ColabNetwork {
    pub(crate) fn new(config_dir: PathBuf) -> Self {
        Self {
            config_dir,
            clients: Mutex::new(HashMap::new()),
        }
    }

    fn client(&self, owner: u64) -> Result<Arc<NetworkClient>, ColabNetworkError> {
        let mut clients = self.clients.lock().map_err(|_| ColabNetworkError)?;
        if let Some(client) = clients.get(&owner) {
            return Ok(Arc::clone(client));
        }
        let runtime = Handle::try_current().map_err(|_| ColabNetworkError)?;
        let binding =
            NativeNetworkBinding::for_process(owner, self.config_dir.clone(), runtime, None)
                .map_err(|_| ColabNetworkError)?;
        let client = Arc::new(binding.exact_client(None));
        clients.insert(owner, Arc::clone(&client));
        Ok(client)
    }
}

impl ColabTransport for ColabNetwork {
    fn send<'a>(
        &'a self,
        owner: u64,
        request: ColabRequest,
        bearer: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<ColabReply, ColabNetworkError>> + Send + 'a>> {
        Box::pin(async move {
            let client = self.client(owner)?;
            let url = request.url.as_str();
            let response = client
                .send(url, |client| {
                    let request = match &request.body {
                        ColabBody::Empty => client.get(url),
                        ColabBody::Json(body) => client.post(url).json(body),
                        ColabBody::Form(form) => client
                            .post(url)
                            .header("content-type", "application/x-www-form-urlencoded")
                            .body(form.clone()),
                    };
                    match bearer {
                        Some(bearer) => request.bearer_auth(bearer),
                        None => request,
                    }
                })
                .await
                .map_err(|_| ColabNetworkError)?;
            let status = response.status();
            let body = match response.json().await {
                Ok(body) => body,
                Err(_) if !status.is_success() => serde_json::Value::Null,
                Err(_) => return Err(ColabNetworkError),
            };
            Ok(ColabReply { status, body })
        })
    }
}
