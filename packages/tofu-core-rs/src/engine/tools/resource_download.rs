//! Save a completed web response into a confined project or registered workspace.
//! The normal web transport selects the source, and the workspace owner publishes the file.

use super::{ProductionToolPort, ToolRun};
use crate::engine::cancel::CancelToken;
use serde_json::{json, Value};

pub(crate) const NAME: &str = "download_file";

pub(crate) fn advertise(specs: &mut Vec<Value>) {
    if !specs
        .iter()
        .any(|spec| spec["name"] == NAME || spec["function"]["name"] == NAME)
    {
        specs.push(json!({"type":"function","function":{
            "name": NAME,
            "description":"Save a complete file from a public URL or an approved tofu://service address to the current project or a registered workspace address. Tofu can use an approved shared exit if the ordinary connection fails. Set overwrite only to replace an existing file.",
            "parameters":{"type":"object","properties":{
                "url":{"type":"string","description":"The public HTTP(S) file URL or tofu://service address."},
                "path":{"type":"string","description":"A project file path or tofu://workspace/... file address in an existing directory."},
                "overwrite":{"type":"boolean","description":"Replace an existing file. Defaults to false."}
            },"required":["url","path"],"additionalProperties":false}
        }}));
    }
}

impl ProductionToolPort {
    pub(super) fn download_file(&self, args: &Value, cancel: &CancelToken) -> ToolRun {
        #[cfg(unix)]
        {
            use super::{resolve_confined_path, web};
            use std::io::Seek;
            use tofu_resource_fabric::{
                migration::upload_file,
                workspace::parse_workspace_uri,
                workspace_mutation::{stage_download, FileUpload},
            };

            let refuse = |reason: String| ToolRun::RefusedBeforeEntry { reason };
            let failure = |detail: String| ToolRun::Finished {
                output: detail,
                is_error: true,
            };
            let Some(url) = args["url"].as_str().filter(|url| !url.trim().is_empty()) else {
                return refuse("download_file requires a URL.".into());
            };
            let Some(path) = args["path"].as_str().filter(|path| !path.is_empty()) else {
                return refuse("download_file requires a destination path.".into());
            };
            let workspace = match self.workspace.canonicalize() {
                Ok(path) => path,
                Err(error) => {
                    return refuse(format!("The project workspace is unavailable: {error}"))
                }
            };
            let logical = path.starts_with("tofu://");
            let local_target = if logical {
                if !parse_workspace_uri(path).is_ok_and(|(_, _, relative)| !relative.is_empty()) {
                    return refuse("Provide a registered workspace file address.".into());
                }
                #[cfg(target_os = "linux")]
                if self.web_config.home_resources.is_none() {
                    return refuse(
                        "This conversation has no connection to the Home resource authority."
                            .into(),
                    );
                }
                #[cfg(not(target_os = "linux"))]
                return refuse("Registered workspace downloads require a Linux Home.".into());
                #[cfg(target_os = "linux")]
                None
            } else {
                match resolve_confined_path(&workspace, path) {
                    Ok(target) => Some(target),
                    Err(error) => return refuse(error),
                }
            };

            let mut staging = match stage_download(&workspace) {
                Ok(file) => file,
                Err(error) => {
                    return refuse(format!("The project cannot stage a download: {error}"))
                }
            };
            let (_, bytes) = match web::download_to(&self.web_config, url, &mut staging, cancel) {
                Ok(result) => result,
                Err(web::HttpFetchError::Cancelled) => return ToolRun::Cancelled { entered: true },
                Err(web::HttpFetchError::SharedRouteApproval {
                    direct_failure,
                    review,
                }) if self.exposes_resource_reviews() => {
                    return web::web_read_result(
                        format!("Download failed: network error: {direct_failure}"),
                        true,
                        [review],
                    );
                }
                Err(error) => return failure(format!("Download failed: {error}")),
            };
            if cancel.is_cancelled() {
                return ToolRun::Cancelled { entered: true };
            }
            if let Err(error) = staging.rewind() {
                return failure(format!("The completed download could not be read: {error}"));
            }
            let file = FileUpload {
                bytes,
                overwrite: args["overwrite"].as_bool().unwrap_or(false),
            };

            if let Some(target) = local_target {
                let _guard = self.file_mutex.lock_paths(std::slice::from_ref(&target));
                if cancel.is_cancelled() {
                    return ToolRun::Cancelled { entered: true };
                }
                let relative = match resolve_confined_path(&workspace, path) {
                    Ok(current) if current == target => current
                        .strip_prefix(&workspace)
                        .ok()
                        .and_then(|p| p.to_str())
                        .map(str::to_owned),
                    _ => None,
                };
                let Some(relative) = relative else {
                    return failure("The project destination changed during the download.".into());
                };
                return match upload_file(&workspace, &relative, file, staging) {
                    Ok(summary) => ToolRun::Finished {
                        output: format!("{summary} to {path}"),
                        is_error: false,
                    },
                    Err(error) => failure(format!("Could not save {path}: {error}")),
                };
            }

            #[cfg(target_os = "linux")]
            {
                use std::net::Shutdown;
                use tofu_resource_fabric::{
                    network::relay_socket, workspace_mutation::WorkspaceUploadRequest,
                };
                let endpoint = self
                    .web_config
                    .home_resources
                    .as_ref()
                    .expect("workspace connection checked");
                let stream =
                    match relay_socket::connect(&endpoint.data_dir, self.web_config.timeout) {
                        Ok(stream) => stream,
                        Err(_) => {
                            return failure("The Home resource connection is unavailable.".into())
                        }
                    };
                let cancel_stream = match stream.try_clone() {
                    Ok(stream) => stream,
                    Err(_) => {
                        return failure("The Home resource connection could not be opened.".into())
                    }
                };
                let _cancel = cancel.on_cancel(move || {
                    let _ = cancel_stream.shutdown(Shutdown::Both);
                });
                if cancel.is_cancelled() {
                    return ToolRun::Cancelled { entered: true };
                }
                let request = WorkspaceUploadRequest {
                    uri: path.into(),
                    file,
                };
                match relay_socket::upload_workspace_file(stream, endpoint.owner, &request, staging)
                {
                    Ok(Ok(summary)) => ToolRun::Finished {
                        output: summary,
                        is_error: false,
                    },
                    Ok(Err(error)) => failure(format!("Could not save {path}: {error}")),
                    Err(_) => ToolRun::LostAfterEntry {
                        detail: format!(
                            "The save to {path} is unconfirmed. Inspect that file before retrying."
                        ),
                    },
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                refuse("Registered workspace downloads require a Linux Home.".into())
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (args, cancel);
            ToolRun::RefusedBeforeEntry {
                reason: "File downloads require a POSIX workspace host.".into(),
            }
        }
    }
}
