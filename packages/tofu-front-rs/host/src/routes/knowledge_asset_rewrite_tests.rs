//! Independent business-entry verification for the real knowledge asset
//! `GET`/`HEAD` handler: same-inode in-place rewrites (changed length/mtime
//! and restored mtime), atomic replacement, stale `If-None-Match`,
//! `If-Modified-Since`, gzip negotiation, and `private, no-store`.
use super::*;

use crate::routes::ApiStoragePort;
use flate2::read::GzDecoder;
use http::header::{
    ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, ETAG,
    IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED, VARY,
};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

struct TextAssetStore;

impl ApiStoragePort for TextAssetStore {
    fn query(&self, op: &str, payload: &Map<String, Value>) -> Result<Value, RouteStorageError> {
        if op == "knowledge.asset.get"
            && payload.get("user_id").and_then(Value::as_i64) == Some(7)
            && payload.get("asset_id").and_then(Value::as_str) == Some("text-asset")
        {
            return Ok(json!({
                "id": "text-asset",
                "stored_name": "note.txt",
                "mime_type": "text/plain; charset=utf-8",
            }));
        }
        Ok(Value::Null)
    }

    fn command(
        &self,
        _: &str,
        _: &Map<String, Value>,
        _: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        Ok(json!({}))
    }
}

async fn asset_request(
    routes: &NativeRoutes,
    owner: &AuthContext,
    method: &Method,
    headers: &HeaderMap,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = handle(
        routes,
        method,
        "/api/v4/knowledge/assets/text-asset",
        None,
        headers,
        &[],
        Some(owner),
        "verify-knowledge-asset-rewrite",
    )
    .await
    .expect("knowledge asset route must match");
    let status = response.status();
    let headers = response.headers().clone();
    use http_body_util::BodyExt;
    let body = response
        .into_body()
        .collect()
        .await
        .expect("collect asset body")
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

fn header_str(headers: &HeaderMap, name: http::header::HeaderName) -> String {
    headers
        .get(&name)
        .unwrap_or_else(|| panic!("missing header {}", name.as_str()))
        .to_str()
        .unwrap()
        .to_owned()
}

fn assert_no_store_nosniff(headers: &HeaderMap) {
    assert_eq!(
        headers.get(CACHE_CONTROL).and_then(|v| v.to_str().ok()),
        Some("private, no-store")
    );
    assert_eq!(
        headers
            .get(X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
}

fn gunzip_text(bytes: &[u8]) -> String {
    let mut decoder = GzDecoder::new(bytes);
    let mut text = String::new();
    decoder.read_to_string(&mut text).unwrap();
    text
}

#[tokio::test]
async fn knowledge_asset_get_head_revalidates_in_place_and_atomic_rewrites_with_gzip_and_no_store()
{
    let tmp = tempfile::tempdir().unwrap();
    let assets_dir = tmp.path().join("knowledge-files").join("7").join("assets");
    std::fs::create_dir_all(&assets_dir).unwrap();
    let asset_path = assets_dir.join("note.txt");

    let v1 = "first-version-".repeat(200);
    let v2 = "second-version-".repeat(400);
    let v3 = "third-version--".repeat(400);
    let v4 = "fourth-version-".repeat(333);
    assert_eq!(v2.len(), v3.len());
    assert_ne!(v2, v3);

    let base_mtime_secs = 1_700_000_000u64;
    std::fs::write(&asset_path, &v1).unwrap();
    let set_mtime = |path: &std::path::Path, secs: u64| {
        let time = UNIX_EPOCH + Duration::from_secs(secs);
        std::fs::File::open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(time))
            .unwrap();
    };
    set_mtime(&asset_path, base_mtime_secs);

    let routes = NativeRoutes::with_store(Arc::new(TextAssetStore)).with_data_dir(tmp.path());
    let owner = AuthContext {
        key_id: "k7".into(),
        name: "u7".into(),
        scopes: BTreeSet::from(["admin".into()]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(7),
        account_user_id: String::new(),
        tenant_id: None,
    };
    let empty = HeaderMap::new();

    // Baseline identity GET/HEAD, 304 via ETag, and 304 via IMS.
    let (status, get1_headers, get1_body) =
        asset_request(&routes, &owner, &Method::GET, &empty).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(get1_body, v1.as_bytes());
    assert_no_store_nosniff(&get1_headers);
    assert_eq!(
        header_str(&get1_headers, CONTENT_TYPE),
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        header_str(&get1_headers, CONTENT_LENGTH)
            .parse::<usize>()
            .unwrap(),
        v1.len()
    );
    let etag_v1 = header_str(&get1_headers, ETAG);
    let lm_v1 = header_str(&get1_headers, LAST_MODIFIED);

    let (status, head1_headers, head1_body) =
        asset_request(&routes, &owner, &Method::HEAD, &empty).await;
    assert_eq!(status, StatusCode::OK);
    assert!(head1_body.is_empty());
    assert_no_store_nosniff(&head1_headers);
    assert_eq!(header_str(&head1_headers, ETAG), etag_v1);
    assert_eq!(
        header_str(&head1_headers, CONTENT_LENGTH)
            .parse::<usize>()
            .unwrap(),
        v1.len()
    );

    let mut if_none_match_v1 = HeaderMap::new();
    if_none_match_v1.insert(IF_NONE_MATCH, HeaderValue::from_str(&etag_v1).unwrap());
    let (status, nm_headers, nm_body) =
        asset_request(&routes, &owner, &Method::GET, &if_none_match_v1).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(nm_body.is_empty());
    assert_no_store_nosniff(&nm_headers);
    assert_eq!(header_str(&nm_headers, ETAG), etag_v1);

    let mut if_modified_since_v1 = HeaderMap::new();
    if_modified_since_v1.insert(IF_MODIFIED_SINCE, HeaderValue::from_str(&lm_v1).unwrap());
    let (status, ims_headers, ims_body) =
        asset_request(&routes, &owner, &Method::GET, &if_modified_since_v1).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(ims_body.is_empty());
    assert_no_store_nosniff(&ims_headers);

    // Baseline gzip negotiation: compressed body, gzip-variant ETag, Vary,
    // HEAD parity, and conditional 304 all keep private, no-store.
    let gzip_only = {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        headers
    };
    let (status, gz1_headers, gz1_body) =
        asset_request(&routes, &owner, &Method::GET, &gzip_only).await;
    assert_eq!(status, StatusCode::OK);
    assert_no_store_nosniff(&gz1_headers);
    assert_eq!(header_str(&gz1_headers, CONTENT_ENCODING), "gzip");
    assert!(header_str(&gz1_headers, VARY).contains("Accept-Encoding"));
    let gz_etag_v1 = header_str(&gz1_headers, ETAG);
    assert_ne!(gz_etag_v1, etag_v1);
    assert_eq!(gunzip_text(&gz1_body), v1);

    let (status, gz_head1_headers, gz_head1_body) =
        asset_request(&routes, &owner, &Method::HEAD, &gzip_only).await;
    assert_eq!(status, StatusCode::OK);
    assert!(gz_head1_body.is_empty());
    assert_no_store_nosniff(&gz_head1_headers);
    assert_eq!(header_str(&gz_head1_headers, CONTENT_ENCODING), "gzip");
    assert_eq!(header_str(&gz_head1_headers, ETAG), gz_etag_v1);

    let mut gzip_if_none_match_v1 = gzip_only.clone();
    gzip_if_none_match_v1.insert(IF_NONE_MATCH, HeaderValue::from_str(&gz_etag_v1).unwrap());
    let (status, gz304_headers, gz304_body) =
        asset_request(&routes, &owner, &Method::GET, &gzip_if_none_match_v1).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(gz304_body.is_empty());
    assert_no_store_nosniff(&gz304_headers);
    assert_eq!(header_str(&gz304_headers, ETAG), gz_etag_v1);

    // 1. Same-inode rewrite with changed length and advanced mtime.
    let inode_before = std::fs::metadata(&asset_path).unwrap().ino();
    let len_before = std::fs::metadata(&asset_path).unwrap().len();
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&asset_path)
            .unwrap();
        file.write_all(v2.as_bytes()).unwrap();
        file.sync_all().unwrap();
    }
    set_mtime(&asset_path, base_mtime_secs + 100);
    let meta_v2 = std::fs::metadata(&asset_path).unwrap();
    assert_eq!(meta_v2.ino(), inode_before, "rewrite must keep the inode");
    assert_ne!(meta_v2.len(), len_before);
    assert_eq!(
        meta_v2.modified().unwrap(),
        UNIX_EPOCH + Duration::from_secs(base_mtime_secs + 100)
    );

    let (status, get2_headers, get2_body) =
        asset_request(&routes, &owner, &Method::GET, &if_none_match_v1).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "old ETag must not 304 after in-place rewrite"
    );
    assert_eq!(get2_body, v2.as_bytes());
    assert_no_store_nosniff(&get2_headers);
    assert_eq!(
        header_str(&get2_headers, CONTENT_LENGTH)
            .parse::<usize>()
            .unwrap(),
        v2.len()
    );
    let etag_v2 = header_str(&get2_headers, ETAG);
    let lm_v2 = header_str(&get2_headers, LAST_MODIFIED);
    assert_ne!(etag_v2, etag_v1);
    assert_ne!(lm_v2, lm_v1);

    let (status, head2_headers, head2_body) =
        asset_request(&routes, &owner, &Method::HEAD, &if_none_match_v1).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "old ETag must not 304 HEAD after in-place rewrite"
    );
    assert!(head2_body.is_empty());
    assert_no_store_nosniff(&head2_headers);
    assert_eq!(header_str(&head2_headers, ETAG), etag_v2);
    assert_eq!(
        header_str(&head2_headers, CONTENT_LENGTH)
            .parse::<usize>()
            .unwrap(),
        v2.len()
    );

    let mut if_none_match_v2 = HeaderMap::new();
    if_none_match_v2.insert(IF_NONE_MATCH, HeaderValue::from_str(&etag_v2).unwrap());
    let (status, _, body) = asset_request(&routes, &owner, &Method::GET, &if_none_match_v2).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());

    let (status, ims_old_headers, ims_old_body) =
        asset_request(&routes, &owner, &Method::GET, &if_modified_since_v1).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "old IMS must not 304 after mtime advance"
    );
    assert_eq!(ims_old_body, v2.as_bytes());
    assert_no_store_nosniff(&ims_old_headers);
    assert_eq!(header_str(&ims_old_headers, ETAG), etag_v2);

    let mut if_modified_since_v2 = HeaderMap::new();
    if_modified_since_v2.insert(IF_MODIFIED_SINCE, HeaderValue::from_str(&lm_v2).unwrap());
    let (status, ims304_v2_headers, body) =
        asset_request(&routes, &owner, &Method::GET, &if_modified_since_v2).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_no_store_nosniff(&ims304_v2_headers);

    let mut gzip_if_none_match_old = gzip_only.clone();
    gzip_if_none_match_old.insert(IF_NONE_MATCH, HeaderValue::from_str(&gz_etag_v1).unwrap());
    let (status, gz2_headers, gz2_body) =
        asset_request(&routes, &owner, &Method::GET, &gzip_if_none_match_old).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "old gzip ETag must not 304 after in-place rewrite"
    );
    assert_no_store_nosniff(&gz2_headers);
    assert_eq!(header_str(&gz2_headers, CONTENT_ENCODING), "gzip");
    let gz_etag_v2 = header_str(&gz2_headers, ETAG);
    assert_ne!(gz_etag_v2, gz_etag_v1);
    assert_ne!(gz_etag_v2, etag_v2);
    assert_eq!(gunzip_text(&gz2_body), v2);

    let (status, gz_head2_headers, gz_head2_body) =
        asset_request(&routes, &owner, &Method::HEAD, &gzip_if_none_match_old).await;
    assert_eq!(status, StatusCode::OK);
    assert!(gz_head2_body.is_empty());
    assert_no_store_nosniff(&gz_head2_headers);
    assert_eq!(header_str(&gz_head2_headers, ETAG), gz_etag_v2);

    let mut gzip_if_none_match_v2 = gzip_only.clone();
    gzip_if_none_match_v2.insert(IF_NONE_MATCH, HeaderValue::from_str(&gz_etag_v2).unwrap());
    let (status, gz304_v2_headers, body) =
        asset_request(&routes, &owner, &Method::GET, &gzip_if_none_match_v2).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_no_store_nosniff(&gz304_v2_headers);
    assert_eq!(header_str(&gz304_v2_headers, ETAG), gz_etag_v2);

    // 2. Same-inode rewrite with same length and restored mtime: the validator
    // must still change because it is recomputed from the fresh bytes.
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&asset_path)
            .unwrap();
        file.write_all(v3.as_bytes()).unwrap();
        file.sync_all().unwrap();
    }
    set_mtime(&asset_path, base_mtime_secs + 100);
    let meta_v3 = std::fs::metadata(&asset_path).unwrap();
    assert_eq!(
        meta_v3.ino(),
        inode_before,
        "second rewrite must keep the inode"
    );
    assert_eq!(meta_v3.len(), meta_v2.len(), "length stays unchanged");
    assert_eq!(
        meta_v3.modified().unwrap(),
        meta_v2.modified().unwrap(),
        "mtime restored to previous value"
    );

    let (status, get3_headers, get3_body) =
        asset_request(&routes, &owner, &Method::GET, &if_none_match_v2).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "old ETag must not 304 after same-length same-mtime rewrite"
    );
    assert_eq!(get3_body, v3.as_bytes());
    assert_no_store_nosniff(&get3_headers);
    let etag_v3 = header_str(&get3_headers, ETAG);
    assert_ne!(etag_v3, etag_v2);

    let (status, head3_headers, head3_body) =
        asset_request(&routes, &owner, &Method::HEAD, &if_none_match_v2).await;
    assert_eq!(status, StatusCode::OK);
    assert!(head3_body.is_empty());
    assert_no_store_nosniff(&head3_headers);
    assert_eq!(header_str(&head3_headers, ETAG), etag_v3);

    // If-None-Match supersedes If-Modified-Since: even though the restored
    // mtime equals the old Last-Modified, the stale ETag must yield 200.
    let mut stale_both = HeaderMap::new();
    stale_both.insert(IF_NONE_MATCH, HeaderValue::from_str(&etag_v2).unwrap());
    stale_both.insert(IF_MODIFIED_SINCE, HeaderValue::from_str(&lm_v2).unwrap());
    let (status, both_headers, both_body) =
        asset_request(&routes, &owner, &Method::GET, &stale_both).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "If-None-Match must supersede restored If-Modified-Since"
    );
    assert_eq!(both_body, v3.as_bytes());
    assert_no_store_nosniff(&both_headers);
    assert_eq!(header_str(&both_headers, ETAG), etag_v3);

    // IMS-only control: with mtime restored, HTTP-date validation alone sees
    // a 304 (protocol mtime granularity limitation), never serving a body.
    let (status, ims_restored_headers, ims_restored_body) =
        asset_request(&routes, &owner, &Method::GET, &if_modified_since_v2).await;
    assert_eq!(
        status,
        StatusCode::NOT_MODIFIED,
        "IMS-only compares the restored mtime"
    );
    assert!(ims_restored_body.is_empty());
    assert_no_store_nosniff(&ims_restored_headers);

    let mut gzip_if_none_match_v3_old = gzip_only.clone();
    gzip_if_none_match_v3_old.insert(IF_NONE_MATCH, HeaderValue::from_str(&gz_etag_v2).unwrap());
    let (status, gz3_headers, gz3_body) =
        asset_request(&routes, &owner, &Method::GET, &gzip_if_none_match_v3_old).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "old gzip ETag must not 304 after same-length same-mtime rewrite"
    );
    assert_no_store_nosniff(&gz3_headers);
    assert_eq!(header_str(&gz3_headers, CONTENT_ENCODING), "gzip");
    let gz_etag_v3 = header_str(&gz3_headers, ETAG);
    assert_ne!(gz_etag_v3, gz_etag_v2);
    assert_eq!(gunzip_text(&gz3_body), v3);

    let (status, gz_head3_headers, gz_head3_body) =
        asset_request(&routes, &owner, &Method::HEAD, &gzip_if_none_match_v3_old).await;
    assert_eq!(status, StatusCode::OK);
    assert!(gz_head3_body.is_empty());
    assert_no_store_nosniff(&gz_head3_headers);
    assert_eq!(header_str(&gz_head3_headers, ETAG), gz_etag_v3);

    let mut gzip_if_none_match_v3 = gzip_only.clone();
    gzip_if_none_match_v3.insert(IF_NONE_MATCH, HeaderValue::from_str(&gz_etag_v3).unwrap());
    let (status, gz304_v3_headers, body) =
        asset_request(&routes, &owner, &Method::GET, &gzip_if_none_match_v3).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_no_store_nosniff(&gz304_v3_headers);
    assert_eq!(header_str(&gz304_v3_headers, ETAG), gz_etag_v3);

    // 3. Atomic replacement (write sibling temp then rename): new inode,
    // changed bytes and mtime, all stale validators rejected.
    let inode_v3 = std::fs::metadata(&asset_path).unwrap().ino();
    let tmp_asset = assets_dir.join("note.txt.next");
    std::fs::write(&tmp_asset, &v4).unwrap();
    set_mtime(&tmp_asset, base_mtime_secs + 200);
    std::fs::rename(&tmp_asset, &asset_path).unwrap();
    let meta_v4 = std::fs::metadata(&asset_path).unwrap();
    assert_ne!(
        meta_v4.ino(),
        inode_v3,
        "atomic replacement must install a new inode"
    );
    assert_eq!(meta_v4.len() as usize, v4.len());
    assert_eq!(
        meta_v4.modified().unwrap(),
        UNIX_EPOCH + Duration::from_secs(base_mtime_secs + 200)
    );

    let (status, get4_headers, get4_body) =
        asset_request(&routes, &owner, &Method::GET, &if_none_match_v2).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "old ETag must not 304 after atomic replacement"
    );
    assert_eq!(get4_body, v4.as_bytes());
    assert_no_store_nosniff(&get4_headers);
    assert_eq!(
        header_str(&get4_headers, CONTENT_LENGTH)
            .parse::<usize>()
            .unwrap(),
        v4.len()
    );
    let etag_v4 = header_str(&get4_headers, ETAG);
    let lm_v4 = header_str(&get4_headers, LAST_MODIFIED);
    assert_ne!(etag_v4, etag_v3);
    assert_ne!(lm_v4, lm_v2);

    let (status, head4_headers, head4_body) =
        asset_request(&routes, &owner, &Method::HEAD, &if_none_match_v2).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "old ETag must not 304 HEAD after atomic replacement"
    );
    assert!(head4_body.is_empty());
    assert_no_store_nosniff(&head4_headers);
    assert_eq!(header_str(&head4_headers, ETAG), etag_v4);
    assert_eq!(
        header_str(&head4_headers, CONTENT_LENGTH)
            .parse::<usize>()
            .unwrap(),
        v4.len()
    );

    let mut if_none_match_v4 = HeaderMap::new();
    if_none_match_v4.insert(IF_NONE_MATCH, HeaderValue::from_str(&etag_v4).unwrap());
    let (status, _, body) = asset_request(&routes, &owner, &Method::GET, &if_none_match_v4).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());

    let (status, ims4_old_headers, ims4_old_body) =
        asset_request(&routes, &owner, &Method::GET, &if_modified_since_v2).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "old IMS must not 304 after replacement"
    );
    assert_eq!(ims4_old_body, v4.as_bytes());
    assert_no_store_nosniff(&ims4_old_headers);

    let mut if_modified_since_v4 = HeaderMap::new();
    if_modified_since_v4.insert(IF_MODIFIED_SINCE, HeaderValue::from_str(&lm_v4).unwrap());
    let (status, ims4_headers, body) =
        asset_request(&routes, &owner, &Method::GET, &if_modified_since_v4).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_no_store_nosniff(&ims4_headers);

    let mut gzip_if_none_match_v4_old = gzip_only.clone();
    gzip_if_none_match_v4_old.insert(IF_NONE_MATCH, HeaderValue::from_str(&gz_etag_v3).unwrap());
    let (status, gz4_headers, gz4_body) =
        asset_request(&routes, &owner, &Method::GET, &gzip_if_none_match_v4_old).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "old gzip ETag must not 304 after atomic replacement"
    );
    assert_no_store_nosniff(&gz4_headers);
    assert_eq!(header_str(&gz4_headers, CONTENT_ENCODING), "gzip");
    let gz_etag_v4 = header_str(&gz4_headers, ETAG);
    assert_ne!(gz_etag_v4, gz_etag_v3);
    assert_ne!(gz_etag_v4, etag_v4);
    assert_eq!(gunzip_text(&gz4_body), v4);

    let (status, gz_head4_headers, gz_head4_body) =
        asset_request(&routes, &owner, &Method::HEAD, &gzip_if_none_match_v4_old).await;
    assert_eq!(status, StatusCode::OK);
    assert!(gz_head4_body.is_empty());
    assert_no_store_nosniff(&gz_head4_headers);
    assert_eq!(header_str(&gz_head4_headers, ETAG), gz_etag_v4);

    let mut gzip_if_none_match_v4 = gzip_only.clone();
    gzip_if_none_match_v4.insert(IF_NONE_MATCH, HeaderValue::from_str(&gz_etag_v4).unwrap());
    let (status, gz304_v4_headers, body) =
        asset_request(&routes, &owner, &Method::GET, &gzip_if_none_match_v4).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_no_store_nosniff(&gz304_v4_headers);
    assert_eq!(header_str(&gz304_v4_headers, ETAG), gz_etag_v4);
}
