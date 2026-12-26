use super::*;
use serde_json::json;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use url::Url;

#[test]
fn crypto_vectors_match_rfc_and_fips() {
    // RFC 1321 MD5
    assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(
        md5_hex(b"message digest"),
        "f96b697d7cb7938d525a2f31aaf161d0"
    );
    // FIPS 180-4 SHA-1
    assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
    assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
    // RFC 4231 HMAC-SHA256 test case 2 ("Jefe" / "what do ya want for nothing?")
    assert_eq!(
        hex_encode(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    assert_eq!(
        sigv4_timestamps(1_700_000_000),
        ("20231114".to_owned(), "20231114T221320Z".to_owned())
    );
}

#[test]
fn parses_webdav_xml_with_chinese_names_and_quota() {
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <D:multistatus xmlns:D="DAV:">
          <D:response>
            <D:href>/dav/</D:href>
            <D:propstat><D:prop>
              <D:resourcetype><D:collection/></D:resourcetype>
              <D:quota-used-bytes>1048576</D:quota-used-bytes>
              <D:quota-available-bytes>9437184</D:quota-available-bytes>
            </D:prop></D:propstat>
          </D:response>
          <D:response>
            <D:href>/dav/%E7%A7%91%E7%A0%94%E7%AC%94%E8%AE%B0/</D:href>
            <D:propstat><D:prop>
              <D:resourcetype><D:collection/></D:resourcetype>
            </D:prop></D:propstat>
          </D:response>
          <D:response>
            <D:href>/dav/report%20&amp;%20plan.md</D:href>
            <D:propstat><D:prop>
              <D:resourcetype/>
              <D:getcontentlength>4096</D:getcontentlength>
              <D:getcontenttype>text/markdown</D:getcontenttype>
            </D:prop></D:propstat>
          </D:response>
        </D:multistatus>"#;
    let base = Url::parse("https://dav.jianguoyun.com/dav/").unwrap();
    let (entries, used, avail) = parse_webdav_multistatus(xml, &base, "/");
    assert_eq!(used, Some(1_048_576));
    assert_eq!(avail, Some(9_437_184));
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name, "科研笔记");
    assert!(entries[0].is_folder);
    assert_eq!(entries[1].name, "report & plan.md");
    assert_eq!(entries[1].size_bytes, Some(4096));
}

#[test]
fn parses_s3_list_objects_v2_and_signs_sigv4() {
    let xml = r#"<ListBucketResult>
          <CommonPrefixes><Prefix>datasets/2026/</Prefix></CommonPrefixes>
          <Contents><Key>datasets/readme.md</Key><Size>128</Size><LastModified>2026-12-13T00:00:00Z</LastModified></Contents>
        </ListBucketResult>"#;
    let entries = parse_s3_list_objects_v2(xml, "datasets/");
    assert_eq!(entries.len(), 2);
    assert!(entries[0].is_folder);
    assert_eq!(entries[0].name, "2026");
    assert_eq!(entries[1].name, "readme.md");
    assert_eq!(entries[1].size_bytes, Some(128));

    let url = Url::parse("https://mybucket.oss-cn-hangzhou.aliyuncs.com/?list-type=2&max-keys=1")
        .unwrap();
    let req = sign_s3_request(
        "GET",
        &url,
        "cn-hangzhou",
        "AKID",
        "SECRET",
        None,
        &[],
        1_700_000_000,
    );
    let auth = req
        .headers
        .iter()
        .find(|(k, _)| k == "authorization")
        .map(|(_, v)| v.as_str())
        .unwrap();
    assert!(
        auth.starts_with("AWS4-HMAC-SHA256 Credential=AKID/20231114/cn-hangzhou/s3/aws4_request")
    );
}

struct MockTransport {
    handler: Box<dyn Fn(HttpRequest) -> HttpReply + Send + Sync>,
    calls: Mutex<Vec<String>>,
}

impl CloudHttpTransport for MockTransport {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpReply, String>> + Send + 'a>> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("{} {}", request.method, request.url));
        let rep = (self.handler)(request);
        Box::pin(async move { Ok(rep) })
    }
}

fn run_sync<F: Future>(fut: F) -> F::Output {
    use std::task::{Context, Poll, Waker};
    let mut fut = Box::pin(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(val) => val,
        Poll::Pending => panic!("mock transport must resolve synchronously"),
    }
}

#[test]
fn path_normalization_blocks_traversal() {
    assert!(normalize_remote_path("/a/../secret").is_err());
    assert_eq!(
        normalize_remote_path("  /工作/2026/ ").unwrap(),
        "/工作/2026"
    );
    assert_eq!(normalize_remote_path(".").unwrap(), "/");
}

#[test]
fn baidu_and_quark_drivers_parse_and_execute_end_to_end() {
    let transport = MockTransport {
        calls: Mutex::new(Vec::new()),
        handler: Box::new(|req| {
            if req.url.contains("pan.baidu.com/api/quota") {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({
                        "errno": 0, "total": 5_000_000_000_000u64, "used": 1_000_000_000_000u64
                    }))
                    .unwrap(),
                }
            } else if req.url.contains("method=uinfo") {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({
                        "errno": 0, "baidu_name": "Rangehow", "vip_type": 2
                    }))
                    .unwrap(),
                }
            } else if req.url.contains("method=list") {
                HttpReply {
                        status: 200,
                        headers: vec![],
                        body: serde_json::to_vec(&json!({
                            "errno": 0,
                            "list": [
                                {"fs_id": 1001, "path": "/论文", "server_filename": "论文", "isdir": 1, "size": 0},
                                {"fs_id": 1002, "path": "/notes.md", "server_filename": "notes.md", "isdir": 0, "size": 42}
                            ]
                        }))
                        .unwrap(),
                    }
            } else if req.url.contains("method=filemetas") {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({
                        "errno": 0,
                        "list": [{"fs_id": 1002, "dlink": "https://d.pcs.baidu.com/file/1002"}]
                    }))
                    .unwrap(),
                }
            } else if req.url.contains("d.pcs.baidu.com/file/1002") {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: b"# Baidu Note\nhello world".to_vec(),
                }
            } else if req.url.contains("drive-pc.quark.cn/1/clouddrive/member") {
                HttpReply {
                        status: 200,
                        headers: vec![],
                        body: serde_json::to_vec(&json!({
                            "status": 200, "code": 0,
                            "data": {"use_capacity": 200_000_000_000u64, "total_capacity": 6_000_000_000_000u64, "member_type": "SVIP"}
                        }))
                        .unwrap(),
                    }
            } else if req.url.contains("pan.quark.cn/account/info") {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({"data": {"nickname": "夸克用户"}})).unwrap(),
                }
            } else if req.url.contains("drive-pc.quark.cn/1/clouddrive/file/sort") {
                HttpReply {
                        status: 200,
                        headers: vec![],
                        body: serde_json::to_vec(&json!({
                            "status": 200, "code": 0,
                            "data": {"list": [{"fid": "qf1", "file_name": "课程资料", "dir": true, "size": 0}]}
                        }))
                        .unwrap(),
                    }
            } else if req
                .url
                .contains("openapi.alipan.com/adrive/v1.0/user/getDriveInfo")
            {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({
                        "resource_drive_id": "drv_res_1", "nick_name": "AliUser"
                    }))
                    .unwrap(),
                }
            } else if req
                .url
                .contains("openapi.alipan.com/adrive/v1.0/user/getSpaceInfo")
            {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({
                        "personal_space_info": {"used_size": 1024u64, "total_size": 102400u64}
                    }))
                    .unwrap(),
                }
            } else if req.url.contains("open-api.123pan.com/api/v1/access_token") {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({
                        "code": 0, "data": {"accessToken": "tok_123"}
                    }))
                    .unwrap(),
                }
            } else if req.url.contains("open-api.123pan.com/api/v1/user/info") {
                HttpReply {
                        status: 200,
                        headers: vec![],
                        body: serde_json::to_vec(&json!({
                            "code": 0, "data": {"nickname": "123User", "spaceUsed": 500u64, "spacePermanent": 2000u64, "spaceTemp": 0u64}
                        }))
                        .unwrap(),
                    }
            } else if req.url.contains("127.0.0.1:5244/api/me") {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({"code": 200, "data": {"username": "admin"}}))
                        .unwrap(),
                }
            } else if req.url.contains("127.0.0.1:5244/api/fs/list") {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({
                        "code": 200,
                        "data": {"content": [{"name": "115网盘", "is_dir": true, "size": 0}]}
                    }))
                    .unwrap(),
                }
            } else {
                HttpReply {
                    status: 404,
                    headers: vec![],
                    body: vec![],
                }
            }
        }),
    };

    let baidu_cfg = CloudDriveConfig {
        driver: CloudDriveDriver::BaiduPan,
        endpoint: Some("baidu://netdisk".into()),
        region: None,
        secret: Some("tok_baidu_123".into()),
        cached_drive_id: None,
    };
    let q = run_sync(probe(&baidu_cfg, &transport, 1_700_000_000)).unwrap();
    assert_eq!(q.account_label.as_deref(), Some("Rangehow · SVIP"));
    assert_eq!(q.total_bytes, Some(5_000_000_000_000));
    let entries = run_sync(list(&baidu_cfg, &transport, "/", 50, 1_700_000_000)).unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries[0].is_folder);
    assert_eq!(entries[0].name, "论文");
    let content = run_sync(read(
        &baidu_cfg,
        &transport,
        "/notes.md",
        Some("1002"),
        4096,
        1_700_000_000,
    ))
    .unwrap();
    assert!(!content.binary);
    assert_eq!(
        content.content.as_deref(),
        Some("# Baidu Note\nhello world")
    );

    let quark_cfg = CloudDriveConfig {
        driver: CloudDriveDriver::QuarkPan,
        endpoint: Some("quark://drive".into()),
        region: None,
        secret: Some("Cookie: __pus=abc; __puus=def".into()),
        cached_drive_id: None,
    };
    let qq = run_sync(probe(&quark_cfg, &transport, 1_700_000_000)).unwrap();
    assert_eq!(qq.account_label.as_deref(), Some("夸克用户 · SVIP"));
    assert_eq!(qq.total_bytes, Some(6_000_000_000_000));
    let qentries = run_sync(list(&quark_cfg, &transport, "/", 50, 1_700_000_000)).unwrap();
    assert_eq!(qentries.len(), 1);
    assert_eq!(qentries[0].name, "课程资料");

    let aliyun_cfg = CloudDriveConfig {
        driver: CloudDriveDriver::AliyunDrive,
        endpoint: Some("alipan://drive".into()),
        region: None,
        secret: Some("tok_ali".into()),
        cached_drive_id: None,
    };
    let aq = run_sync(probe(&aliyun_cfg, &transport, 1_700_000_000)).unwrap();
    assert_eq!(aq.drive_id.as_deref(), Some("drv_res_1"));
    assert_eq!(aq.total_bytes, Some(102400));

    let pan123_cfg = CloudDriveConfig {
        driver: CloudDriveDriver::Pan123,
        endpoint: Some("pan123://drive".into()),
        region: None,
        secret: Some("cid:csec".into()),
        cached_drive_id: None,
    };
    let pq = run_sync(probe(&pan123_cfg, &transport, 1_700_000_000)).unwrap();
    assert_eq!(pq.account_label.as_deref(), Some("123User"));
    assert_eq!(pq.used_bytes, Some(500));

    let alist_cfg = CloudDriveConfig {
        driver: CloudDriveDriver::Alist,
        endpoint: Some("http://127.0.0.1:5244".into()),
        region: None,
        secret: Some("alist-tok".into()),
        cached_drive_id: None,
    };
    let alq = run_sync(probe(&alist_cfg, &transport, 1_700_000_000)).unwrap();
    assert_eq!(alq.account_label.as_deref(), Some("admin"));
    let al_entries = run_sync(list(&alist_cfg, &transport, "/", 50, 1_700_000_000)).unwrap();
    assert_eq!(al_entries[0].name, "115网盘");
}

#[test]
fn cloud_drive_hardening_ssrf_s3_prefix_webdav_dropbox_and_upload_completion() {
    // 1. WebDAV /dav vs /dav2 prefix collision is avoided.
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <D:multistatus xmlns:D="DAV:">
          <D:response><D:href>/dav/</D:href><D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat></D:response>
          <D:response><D:href>/dav/inside.txt</D:href><D:propstat><D:prop><D:resourcetype/></D:prop></D:propstat></D:response>
          <D:response><D:href>/dav2/sibling.txt</D:href><D:propstat><D:prop><D:resourcetype/></D:prop></D:propstat></D:response>
        </D:multistatus>"#;
    let base = Url::parse("https://dav.example.com/dav/").unwrap();
    let (entries, _, _) = parse_webdav_multistatus(xml, &base, "/");
    assert_eq!(entries[0].path, "/inside.txt");
    assert_eq!(entries[1].path, "/dav2/sibling.txt");

    // 2. S3 base_prefix is stripped from returned entry paths so read(entry.path) does not double-prefix.
    let s3_transport = MockTransport {
        calls: Mutex::new(Vec::new()),
        handler: Box::new(|_| HttpReply {
            status: 200,
            headers: vec![],
            body: br#"<ListBucketResult>
                <CommonPrefixes><Prefix>team/sub/</Prefix></CommonPrefixes>
                <Contents><Key>team/notes.md</Key><Size>10</Size></Contents>
            </ListBucketResult>"#
                .to_vec(),
        }),
    };
    let s3_cfg = CloudDriveConfig {
        driver: CloudDriveDriver::S3Compat,
        endpoint: Some("https://mybucket.oss-cn-hangzhou.aliyuncs.com/team".into()),
        region: Some("cn-hangzhou".into()),
        secret: Some("AK:SK".into()),
        cached_drive_id: None,
    };
    let s3_entries = run_sync(list(&s3_cfg, &s3_transport, "/", 50, 1_700_000_000)).unwrap();
    assert_eq!(s3_entries[0].path, "/sub");
    assert_eq!(s3_entries[1].path, "/notes.md");

    // 3. Dropbox-API-Arg escapes non-ASCII characters to pure ASCII \uXXXX.
    let dropbox_transport = MockTransport {
        calls: Mutex::new(Vec::new()),
        handler: Box::new(|req| {
            let arg = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("dropbox-api-arg"))
                .map(|(_, v)| v.as_str())
                .unwrap_or("");
            assert!(arg.is_ascii(), "Dropbox-API-Arg must be pure ASCII: {arg}");
            assert!(arg.contains("\\u"), "expected unicode escape in {arg}");
            HttpReply {
                status: 200,
                headers: vec![],
                body: b"ok".to_vec(),
            }
        }),
    };
    let dbx_cfg = CloudDriveConfig {
        driver: CloudDriveDriver::Dropbox,
        endpoint: None,
        region: None,
        secret: Some("tok_dbx".into()),
        cached_drive_id: None,
    };
    let res = run_sync(read(
        &dbx_cfg,
        &dropbox_transport,
        "/论文.txt",
        None,
        1024,
        1_700_000_000,
    ))
    .unwrap();
    assert_eq!(res.content.as_deref(), Some("ok"));

    // 4. Baidu rejects untrusted SSRF download dlink before forwarding access_token.
    let ssrf_baidu = MockTransport {
        calls: Mutex::new(Vec::new()),
        handler: Box::new(|req| {
            if req.url.contains("method=filemetas") {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({
                        "errno": 0,
                        "list": [{"fs_id": 1002, "dlink": "http://169.254.169.254/latest/meta-data"}]
                    }))
                    .unwrap(),
                }
            } else {
                panic!("SSRF target should never be contacted: {}", req.url);
            }
        }),
    };
    let baidu_cfg = CloudDriveConfig {
        driver: CloudDriveDriver::BaiduPan,
        endpoint: Some("baidu://netdisk".into()),
        region: None,
        secret: Some("tok_secret".into()),
        cached_drive_id: None,
    };
    assert!(run_sync(read(
        &baidu_cfg,
        &ssrf_baidu,
        "/a.txt",
        Some("1002"),
        1024,
        1_700_000_000
    ))
    .is_err());

    // 5. Aliyun write fails closed when part_info_list omits upload_url (and rapid_upload is false).
    let aliyun_missing_url = MockTransport {
        calls: Mutex::new(Vec::new()),
        handler: Box::new(|req| {
            if req.url.contains("openFile/create") {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({
                        "file_id": "f1",
                        "upload_id": "u1",
                        "part_info_list": []
                    }))
                    .unwrap(),
                }
            } else {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({"resource_drive_id": "drv1"})).unwrap(),
                }
            }
        }),
    };
    let ali_cfg = CloudDriveConfig {
        driver: CloudDriveDriver::AliyunDrive,
        endpoint: None,
        region: None,
        secret: Some("tok_ali".into()),
        cached_drive_id: Some("drv1".into()),
    };
    assert!(run_sync(write(
        &ali_cfg,
        &aliyun_missing_url,
        "/test.txt",
        b"hi",
        1_700_000_000
    ))
    .is_err());

    // 6. 123Pan write fails closed when upload_complete returns non-zero code.
    let pan123_comp_fail = MockTransport {
        calls: Mutex::new(Vec::new()),
        handler: Box::new(|req| {
            if req.url.contains("file/create") {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({"code": 0, "data": {"preuploadID": "p1"}}))
                        .unwrap(),
                }
            } else if req.url.contains("get_upload_url") {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({"code": 0, "data": {"presignedURL": "https://upload.123pan.com/part1"}}))
                        .unwrap(),
                }
            } else if req.url.contains("upload.123pan.com/part1") {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: vec![],
                }
            } else if req.url.contains("upload_complete") {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(
                        &json!({"code": 5001, "message": "checksum mismatch"}),
                    )
                    .unwrap(),
                }
            } else {
                HttpReply {
                    status: 404,
                    headers: vec![],
                    body: vec![],
                }
            }
        }),
    };
    let p123_cfg = CloudDriveConfig {
        driver: CloudDriveDriver::Pan123,
        endpoint: None,
        region: None,
        secret: Some("eyJtoken".into()),
        cached_drive_id: None,
    };
    assert!(run_sync(write(
        &p123_cfg,
        &pan123_comp_fail,
        "/a.txt",
        b"hi",
        1_700_000_000
    ))
    .is_err());

    // 7. Quark write uses live RFC1123 date (not 1970) and completes OSS multipart upload before finish.
    let quark_transport = MockTransport {
        calls: Mutex::new(Vec::new()),
        handler: Box::new(|req| {
            if req.url.contains("upload/pre") {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({
                        "status": 200, "code": 0,
                        "data": {
                            "task_id": "t1",
                            "obj_key": "k/file.txt",
                            "bucket": "pds-bucket",
                            "upload_url": "https://oss-cn-shanghai.aliyuncs.com",
                            "upload_id": "uid-1",
                            "auth_info": "ai-1"
                        }
                    }))
                    .unwrap(),
                }
            } else if req.url.contains("update/hash") {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(
                        &json!({"status": 200, "code": 0, "data": {"finish": false}}),
                    )
                    .unwrap(),
                }
            } else if req.url.contains("upload/auth") {
                let body_str = String::from_utf8_lossy(&req.body);
                assert!(
                    !body_str.contains("1970"),
                    "must not sign with 1970 epoch date: {body_str}"
                );
                assert!(
                    body_str.contains("Tue, 14 Nov 2023 22:13:20 GMT"),
                    "missing real UTC date: {body_str}"
                );
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(
                        &json!({"status": 200, "code": 0, "data": {"auth_key": "OSS key:sig"}}),
                    )
                    .unwrap(),
                }
            } else if req.method == "PUT" && req.url.contains("partNumber=1") {
                HttpReply {
                    status: 200,
                    headers: vec![("etag".into(), "\"ETAG123\"".into())],
                    body: vec![],
                }
            } else if req.method == "POST" && req.url.contains("uploadId=uid-1") {
                let xml_body = String::from_utf8_lossy(&req.body);
                assert!(xml_body.contains("<CompleteMultipartUpload>"));
                assert!(xml_body.contains("\"ETAG123\""));
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: vec![],
                }
            } else if req.url.contains("upload/finish") {
                HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(
                        &json!({"status": 200, "code": 0, "data": {"fid": "qf99"}}),
                    )
                    .unwrap(),
                }
            } else {
                HttpReply {
                    status: 404,
                    headers: vec![],
                    body: vec![],
                }
            }
        }),
    };
    let quark_cfg = CloudDriveConfig {
        driver: CloudDriveDriver::QuarkPan,
        endpoint: None,
        region: None,
        secret: Some("Cookie: __pus=abc".into()),
        cached_drive_id: None,
    };
    let qres = run_sync(write(
        &quark_cfg,
        &quark_transport,
        "/hello.txt",
        b"data",
        1_700_000_000,
    ))
    .unwrap();
    assert_eq!(qres.id.as_deref(), Some("qf99"));
    let calls = quark_transport.calls.lock().unwrap();
    assert!(
        calls.iter().any(|c| c.starts_with(
            "POST https://pds-bucket.oss-cn-shanghai.aliyuncs.com/k/file.txt?uploadId=uid-1"
        )),
        "missing OSS CompleteMultipartUpload call in {:?}",
        *calls
    );
}
