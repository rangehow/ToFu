use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudDriveDriver {
    BaiduPan,
    QuarkPan,
    AliyunDrive,
    Pan123,
    Alist,
    WebDav,
    S3Compat,
    OneDrive,
    Dropbox,
}

impl CloudDriveDriver {
    pub fn from_subtype(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "baidu_pan" | "baidu" | "baidupan" => Some(Self::BaiduPan),
            "quark_pan" | "quark" | "quark_drive" => Some(Self::QuarkPan),
            "aliyun_drive" | "alipan" | "aliyundrive" => Some(Self::AliyunDrive),
            "pan123" | "123pan" | "123_pan" => Some(Self::Pan123),
            "alist" | "openlist" => Some(Self::Alist),
            "webdav" | "nutstore" | "jianguoyun" | "nextcloud" => Some(Self::WebDav),
            "s3_oss" | "s3" | "oss" | "cos" | "obs" | "r2" | "minio" => Some(Self::S3Compat),
            "onedrive" | "sharepoint" => Some(Self::OneDrive),
            "dropbox" => Some(Self::Dropbox),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::BaiduPan => "baidu_pan",
            Self::QuarkPan => "quark_pan",
            Self::AliyunDrive => "aliyun_drive",
            Self::Pan123 => "pan123",
            Self::Alist => "alist",
            Self::WebDav => "webdav",
            Self::S3Compat => "s3_oss",
            Self::OneDrive => "onedrive",
            Self::Dropbox => "dropbox",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::BaiduPan => "Baidu Netdisk",
            Self::QuarkPan => "Quark Drive",
            Self::AliyunDrive => "Aliyun Drive",
            Self::Pan123 => "123Pan",
            Self::Alist => "AList / OpenList",
            Self::WebDav => "WebDAV",
            Self::S3Compat => "S3 / OSS / COS / R2",
            Self::OneDrive => "OneDrive",
            Self::Dropbox => "Dropbox",
        }
    }

    pub fn is_domestic_cn(self) -> bool {
        matches!(
            self,
            Self::BaiduPan | Self::QuarkPan | Self::AliyunDrive | Self::Pan123 | Self::Alist
        )
    }
}

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            method: "GET".into(),
            url: url.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn post(url: impl Into<String>) -> Self {
        Self {
            method: "POST".into(),
            url: url.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn with_json(mut self, value: &Value) -> Self {
        self.headers.push((
            "content-type".into(),
            "application/json; charset=utf-8".into(),
        ));
        self.body = serde_json::to_vec(value).unwrap_or_default();
        self
    }

    pub fn with_form(mut self, form: String) -> Self {
        self.headers.push((
            "content-type".into(),
            "application/x-www-form-urlencoded".into(),
        ));
        self.body = form.into_bytes();
        self
    }

    pub fn with_body(mut self, content_type: impl Into<String>, bytes: Vec<u8>) -> Self {
        self.headers
            .push(("content-type".into(), content_type.into()));
        self.body = bytes;
        self
    }
}

#[derive(Debug, Clone)]
pub struct HttpReply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpReply {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    pub fn text_lossy(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub trait CloudHttpTransport: Send + Sync {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpReply, String>> + Send + 'a>>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudDriveEntry {
    pub id: String,
    pub name: String,
    pub path: String,
    pub is_folder: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_view_link: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudDriveQuota {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudDriveReadResult {
    pub entry: CloudDriveEntry,
    pub binary: bool,
    pub size_bytes: usize,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Raw downloaded bytes for server-side consumers (e.g., Knowledge Base
    /// ingestion). Skipped on JSON wire serialization so preview payloads stay
    /// compact and backward-compatible.
    #[serde(skip)]
    pub raw_bytes: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudDriveWriteResult {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub bytes_written: usize,
    pub is_folder: bool,
    pub ok: bool,
}

#[derive(Debug, Clone)]
pub struct CloudDriveConfig {
    pub driver: CloudDriveDriver,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub secret: Option<String>,
    pub cached_drive_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudDriveError {
    Auth(String),
    InvalidInput(String),
    NotFound(String),
    Unsupported(String),
    Upstream {
        status: Option<u16>,
        message: String,
    },
}

impl std::fmt::Display for CloudDriveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auth(m)
            | Self::InvalidInput(m)
            | Self::NotFound(m)
            | Self::Unsupported(m)
            | Self::Upstream { message: m, .. } => f.write_str(m),
        }
    }
}

impl std::error::Error for CloudDriveError {}
