#![forbid(unsafe_code)]
//! Unified zero-I/O native cloud-drive protocol engine for ToFu Resource Center.
//!
//! Supports domestic Chinese and global cloud drives without requiring `rclone`
//! or FUSE mounts on the host:
//! - **Baidu Netdisk (`baidu_pan`)**: Official Open API (`access_token`) & Web Cookie (`BDUSS`)
//! - **Quark Drive (`quark_pan`)**: Quark PC Cloud Drive API (`Cookie`)
//! - **Aliyun Drive (`aliyun_drive`)**: Official Open API (`openapi.alipan.com`)
//! - **123Pan (`pan123`)**: Official Open API (`open-api.123pan.com`, `client_id:client_secret` or Bearer)
//! - **AList / OpenList (`alist`)**: Native REST API (`/api/fs/*`, aggregating 40+ domestic/global drives)
//! - **WebDAV (`webdav` / `nutstore`)**: RFC 4918 `PROPFIND`/`GET`/`PUT`/`MKCOL` (Nutstore 坚果云, Nextcloud, NAS)
//! - **S3-Compatible Object Storage (`s3_oss`)**: AWS Signature V4 (`ListObjectsV2`/`GetObject`/`PutObject` for Aliyun OSS, Tencent COS, Huawei OBS, Qiniu Kodo, Cloudflare R2, AWS S3, MinIO)
//! - **OneDrive (`onedrive`)**: Microsoft Graph `/v1.0/me/drive`
//! - **Dropbox (`dropbox`)**: Dropbox API v2
//!
//! Transport abstraction (`CloudHttpTransport`) keeps this crate free of HTTP/async-runtime
//! dependencies so both `tofu-front-host` (UI browser & health probes) and `tofu-mcp`
//! (resident `resource_storage` agent tool) share one authoritative protocol implementation.

pub(super) const QUARK_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

// ═══════════════════════════════════════════════════════════════════════════
// Public unified async dispatcher across all 9 native cloud drive drivers
// ═══════════════════════════════════════════════════════════════════════════

pub async fn probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    now_secs: i64,
) -> Result<CloudDriveQuota, CloudDriveError> {
    match config.driver {
        CloudDriveDriver::BaiduPan => baidu_probe(config, transport).await,
        CloudDriveDriver::QuarkPan => quark_probe(config, transport).await,
        CloudDriveDriver::AliyunDrive => aliyun_probe(config, transport).await,
        CloudDriveDriver::Pan123 => pan123_probe(config, transport).await,
        CloudDriveDriver::Alist => alist_probe(config, transport).await,
        CloudDriveDriver::WebDav => webdav_probe(config, transport).await,
        CloudDriveDriver::S3Compat => s3_probe(config, transport, now_secs).await,
        CloudDriveDriver::OneDrive => onedrive_probe(config, transport).await,
        CloudDriveDriver::Dropbox => dropbox_probe(config, transport).await,
    }
}

pub async fn list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
    now_secs: i64,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let limit = limit.clamp(1, 200);
    let mut entries = match config.driver {
        CloudDriveDriver::BaiduPan => baidu_list(config, transport, path, limit).await?,
        CloudDriveDriver::QuarkPan => quark_list(config, transport, path, limit).await?,
        CloudDriveDriver::AliyunDrive => aliyun_list(config, transport, path, limit).await?,
        CloudDriveDriver::Pan123 => pan123_list(config, transport, path, None, limit).await?,
        CloudDriveDriver::Alist => alist_list(config, transport, path, limit).await?,
        CloudDriveDriver::WebDav => webdav_list(config, transport, path, limit).await?,
        CloudDriveDriver::S3Compat => s3_list(config, transport, path, limit, now_secs).await?,
        CloudDriveDriver::OneDrive => onedrive_list(config, transport, path, limit).await?,
        CloudDriveDriver::Dropbox => dropbox_list(config, transport, path, limit).await?,
    };
    entries.sort_by(|a, b| {
        b.is_folder
            .cmp(&a.is_folder)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(entries)
}

pub async fn search(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    query: &str,
    limit: usize,
    now_secs: i64,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let q = query.trim();
    if q.is_empty() {
        return Err(CloudDriveError::InvalidInput(
            "search requires a non-empty query.".into(),
        ));
    }
    let limit = limit.clamp(1, 200);
    match config.driver {
        CloudDriveDriver::BaiduPan => baidu_search(config, transport, q, limit).await,
        CloudDriveDriver::QuarkPan => quark_search(config, transport, q, limit).await,
        CloudDriveDriver::AliyunDrive => aliyun_search(config, transport, q, limit).await,
        CloudDriveDriver::Pan123 => pan123_list(config, transport, "/", Some(q), limit).await,
        CloudDriveDriver::Alist => alist_search(config, transport, q, limit).await,
        CloudDriveDriver::WebDav => {
            let entries = webdav_list(config, transport, "/", 200).await?;
            let needle = q.to_lowercase();
            Ok(entries
                .into_iter()
                .filter(|e| e.name.to_lowercase().contains(&needle))
                .take(limit)
                .collect())
        }
        CloudDriveDriver::S3Compat => s3_search(config, transport, q, limit, now_secs).await,
        CloudDriveDriver::OneDrive => onedrive_search(config, transport, q, limit).await,
        CloudDriveDriver::Dropbox => dropbox_search(config, transport, q, limit).await,
    }
}

pub async fn stat(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    now_secs: i64,
) -> Result<Option<CloudDriveEntry>, CloudDriveError> {
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    if norm == "/" {
        return Ok(Some(CloudDriveEntry {
            id: "root".into(),
            name: "/".into(),
            path: "/".into(),
            is_folder: true,
            size_bytes: None,
            mime_type: None,
            modified_time: None,
            web_view_link: None,
        }));
    }
    let segments = split_remote_path(&norm).map_err(CloudDriveError::InvalidInput)?;
    let Some((target_name, parent_segs)) = segments.split_last() else {
        return Ok(None);
    };
    let parent_path = if parent_segs.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", parent_segs.join("/"))
    };
    let entries = list(config, transport, &parent_path, 200, now_secs).await?;
    Ok(entries.into_iter().find(|e| e.name == *target_name))
}

pub async fn read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    file_id: Option<&str>,
    max_bytes: usize,
    now_secs: i64,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    read_unclamped(
        config,
        transport,
        path,
        file_id,
        max_bytes.clamp(1, 262_144),
        now_secs,
    )
    .await
}

/// Download a cloud drive file with its raw bytes preserved in
/// [`CloudDriveReadResult::raw_bytes`] (without the 256 KiB inline-preview clamp)
/// for server-side ingestion such as Knowledge Base indexing.
pub async fn read_raw(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    file_id: Option<&str>,
    now_secs: i64,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    read_unclamped(config, transport, path, file_id, usize::MAX, now_secs).await
}

async fn read_unclamped(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    file_id: Option<&str>,
    max_bytes: usize,
    now_secs: i64,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    match config.driver {
        CloudDriveDriver::BaiduPan => baidu_read(config, transport, path, file_id, max_bytes).await,
        CloudDriveDriver::QuarkPan => quark_read(config, transport, path, file_id, max_bytes).await,
        CloudDriveDriver::AliyunDrive => {
            aliyun_read(config, transport, path, file_id, max_bytes).await
        }
        CloudDriveDriver::Pan123 => pan123_read(config, transport, path, file_id, max_bytes).await,
        CloudDriveDriver::Alist => alist_read(config, transport, path, max_bytes).await,
        CloudDriveDriver::WebDav => webdav_read(config, transport, path, max_bytes).await,
        CloudDriveDriver::S3Compat => s3_read(config, transport, path, max_bytes, now_secs).await,
        CloudDriveDriver::OneDrive => onedrive_read(config, transport, path, max_bytes).await,
        CloudDriveDriver::Dropbox => dropbox_read(config, transport, path, max_bytes).await,
    }
}

pub async fn write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
    now_secs: i64,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    match config.driver {
        CloudDriveDriver::BaiduPan => baidu_write(config, transport, path, content).await,
        CloudDriveDriver::QuarkPan => quark_write(config, transport, path, content, now_secs).await,
        CloudDriveDriver::AliyunDrive => aliyun_write(config, transport, path, content).await,
        CloudDriveDriver::Pan123 => pan123_write(config, transport, path, content).await,
        CloudDriveDriver::Alist => alist_write(config, transport, path, content).await,
        CloudDriveDriver::WebDav => webdav_write(config, transport, path, content).await,
        CloudDriveDriver::S3Compat => s3_write(config, transport, path, content, now_secs).await,
        CloudDriveDriver::OneDrive => onedrive_write(config, transport, path, content).await,
        CloudDriveDriver::Dropbox => dropbox_write(config, transport, path, content).await,
    }
}

pub async fn mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    now_secs: i64,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    match config.driver {
        CloudDriveDriver::BaiduPan => baidu_mkdir(config, transport, path).await,
        CloudDriveDriver::QuarkPan => quark_mkdir(config, transport, path).await,
        CloudDriveDriver::AliyunDrive => aliyun_mkdir(config, transport, path).await,
        CloudDriveDriver::Pan123 => pan123_mkdir(config, transport, path).await,
        CloudDriveDriver::Alist => alist_mkdir(config, transport, path).await,
        CloudDriveDriver::WebDav => webdav_mkdir(config, transport, path).await,
        CloudDriveDriver::S3Compat => s3_mkdir(config, transport, path, now_secs).await,
        CloudDriveDriver::OneDrive => onedrive_mkdir(config, transport, path).await,
        CloudDriveDriver::Dropbox => dropbox_mkdir(config, transport, path).await,
    }
}

mod alist;
mod aliyun;
mod baidu;
mod dropbox;
mod helpers;
mod onedrive;
mod pan123;
mod quark;
mod s3;
#[cfg(test)]
mod tests;
mod types;
mod webdav;

pub use helpers::{
    hex_encode, hmac_sha256, md5_hex, normalize_remote_path, percent_decode_utf8,
    percent_encode_uri, sha1_hex, sha256_hex, sigv4_timestamps, split_remote_path, xml_tag_blocks,
    xml_tag_text, xml_unescape,
};
pub use s3::{parse_s3_list_objects_v2, sign_s3_request};
pub use types::{
    CloudDriveConfig, CloudDriveDriver, CloudDriveEntry, CloudDriveError, CloudDriveQuota,
    CloudDriveReadResult, CloudDriveWriteResult, CloudHttpTransport, HttpReply, HttpRequest,
};
pub use webdav::parse_webdav_multistatus;

use alist::{alist_list, alist_mkdir, alist_probe, alist_read, alist_search, alist_write};
use aliyun::{aliyun_list, aliyun_mkdir, aliyun_probe, aliyun_read, aliyun_search, aliyun_write};
use baidu::{baidu_list, baidu_mkdir, baidu_probe, baidu_read, baidu_search, baidu_write};
use dropbox::{
    dropbox_list, dropbox_mkdir, dropbox_probe, dropbox_read, dropbox_search, dropbox_write,
};
use onedrive::{
    onedrive_list, onedrive_mkdir, onedrive_probe, onedrive_read, onedrive_search, onedrive_write,
};
use pan123::{pan123_list, pan123_mkdir, pan123_probe, pan123_read, pan123_write};
use quark::{quark_list, quark_mkdir, quark_probe, quark_read, quark_search, quark_write};
use s3::{s3_list, s3_mkdir, s3_probe, s3_read, s3_search, s3_write};
use webdav::{webdav_list, webdav_mkdir, webdav_probe, webdav_read, webdav_write};
