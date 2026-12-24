use super::*;
use flate2::{write::GzEncoder, Compression};
use std::os::unix::fs::PermissionsExt;
use tokio::net::TcpListener;

const PAYLOAD_URL: &str =
    "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.2.3/linux-x64/cli_linux_x64.tar.gz";
const EXECUTABLE: &[u8] = b"local installation fixture";

fn archive() -> Vec<u8> {
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    let mut member = tar::Header::new_gnu();
    member.set_size(EXECUTABLE.len() as u64);
    member.set_mode(0o755);
    archive
        .append_data(&mut member, "antigravity", EXECUTABLE)
        .unwrap();
    archive.into_inner().unwrap().finish().unwrap()
}

fn manifest(url: &str, sha512: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({"version":"1.2.3","url":url,"sha512":sha512})).unwrap()
}

fn ready(root: &Path) -> Staging {
    let Preparation::Ready(staging) =
        prepare_at(root, &root.join("bin"), || None).expect("prepare private target")
    else {
        panic!("fixture target unexpectedly exists");
    };
    staging
}

async fn fixture(
    responses: Vec<(&'static str, &'static str, Vec<u8>)>,
) -> (
    impl Fn(String) -> FetchResponse,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        for (path, status, body) in responses {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio::io::BufReader::new(socket);
            use tokio::io::AsyncBufReadExt;
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            assert_eq!(line, format!("GET {path} HTTP/1.1\r\n"));
            loop {
                line.clear();
                let length = socket.read_line(&mut line).await.unwrap();
                if length == 0 || line == "\r\n" {
                    break;
                }
            }
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            socket.write_all(&body).await.unwrap();
        }
    });
    tofu_front_host::ensure_tls_crypto_provider();
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let fetch = move |url: String| -> FetchResponse {
        let path = if url == format!("{MANIFEST_BASE}/linux_amd64.json") {
            "/manifest"
        } else {
            assert_eq!(url, PAYLOAD_URL);
            "/payload"
        };
        let client = client.clone();
        Box::pin(async move {
            client
                .get(format!("http://{service}{path}"))
                .send()
                .await
                .map_err(|_| "download_failed")
        })
    };
    (fetch, task)
}

#[tokio::test]
async fn publishes_verified_archive_and_coalesces_the_same_destination() {
    let root = tempfile::tempdir().unwrap();
    let payload = archive();
    let checksum = format!("{:x}", Sha512::digest(&payload));
    let (fetch, service) = fixture(vec![
        ("/manifest", "200 OK", manifest(PAYLOAD_URL, &checksum)),
        ("/payload", "200 OK", payload),
    ])
    .await;
    let staging = ready(root.path());
    let target = staging.target.clone();
    let lock = File::open(root.path().join("bin/.tofu-antigravity-install.lock")).unwrap();
    assert!(fs2::FileExt::try_lock_exclusive(&lock).is_err());
    let result = fetch_and_publish("linux_amd64", staging, fetch)
        .await
        .unwrap();
    service.await.unwrap();
    assert_eq!(result["status"], "installed");
    assert_eq!(result["version"], "1.2.3");
    assert_eq!(fs::read(&target).unwrap(), EXECUTABLE);
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let second = prepare_at(
        &root.path().join("other-data-root"),
        &root.path().join("bin"),
        || Some(target.clone()),
    );
    assert!(matches!(second, Ok(Preparation::Existing(path)) if path == target));
    assert_eq!(
        fs::read_dir(root.path().join("subscription-install"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn refuses_nonapproved_manifest_and_wrong_payload_without_publishing() {
    let root = tempfile::tempdir().unwrap();
    let checksum = "0".repeat(128);
    let (fetch, service) = fixture(vec![(
        "/manifest",
        "200 OK",
        manifest("https://example.invalid/releases/agy.tar.gz", &checksum),
    )])
    .await;
    assert_eq!(
        fetch_and_publish("linux_amd64", ready(root.path()), fetch).await,
        Err("manifest_invalid")
    );
    service.await.unwrap();

    let (fetch, service) = fixture(vec![
        ("/manifest", "200 OK", manifest(PAYLOAD_URL, &checksum)),
        ("/payload", "200 OK", archive()),
    ])
    .await;
    assert_eq!(
        fetch_and_publish("linux_amd64", ready(root.path()), fetch).await,
        Err("checksum_mismatch")
    );
    service.await.unwrap();
    assert!(!root.path().join("bin/agy").exists());
    assert_eq!(
        fs::read_dir(root.path().join("subscription-install"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn reads_only_a_regular_archive_member_and_preserves_an_existing_binary() {
    let root = tempfile::tempdir().unwrap();
    let staging = ready(root.path());
    let payload = staging.scratch.path().join("fixture");
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    let mut entry = tar::Header::new_gnu();
    entry.set_entry_type(tar::EntryType::Symlink);
    entry.set_size(0);
    entry.set_link_name("other").unwrap();
    archive
        .append_data(&mut entry, "antigravity", io::empty())
        .unwrap();
    fs::write(&payload, archive.into_inner().unwrap().finish().unwrap()).unwrap();
    assert_eq!(publish(&payload, &staging, true), Err("archive_invalid"));
    assert!(!staging.target.exists());

    fs::write(&payload, EXECUTABLE).unwrap();
    fs::write(&staging.target, b"existing executable").unwrap();
    assert_eq!(
        publish(&payload, &staging, false),
        Err("destination_exists")
    );
    assert_eq!(fs::read(&staging.target).unwrap(), b"existing executable");
}

#[tokio::test]
async fn bounds_manifest_stream_and_fails_redirect_status() {
    let root = tempfile::tempdir().unwrap();
    let (fetch, service) = fixture(vec![(
        "/manifest",
        "200 OK",
        vec![b' '; MANIFEST_LIMIT + 1],
    )])
    .await;
    assert_eq!(
        fetch_and_publish("linux_amd64", ready(root.path()), fetch).await,
        Err("manifest_invalid")
    );
    service.await.unwrap();
    let (fetch, service) = fixture(vec![("/manifest", "302 Found", Vec::new())]).await;
    assert_eq!(
        fetch_and_publish("linux_amd64", ready(root.path()), fetch).await,
        Err("download_failed")
    );
    service.await.unwrap();
}

#[test]
fn rejects_oversized_gzip_decompression() {
    let root = tempfile::tempdir().unwrap();
    let payload = root.path().join("bomb.tar.gz");
    {
        let mut raw = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut raw);
            let mut member = tar::Header::new_gnu();
            member.set_size(EXECUTABLE.len() as u64);
            member.set_mode(0o755);
            builder
                .append_data(&mut member, "antigravity", EXECUTABLE)
                .unwrap();
            builder.finish().unwrap();
        }
        raw.resize(raw.len() + 16384, 0);
        let file = File::create(&payload).unwrap();
        let mut enc = GzEncoder::new(file, Compression::fast());
        enc.write_all(&raw).unwrap();
        enc.finish().unwrap();
    }
    let mut staged = NamedTempFile::new_in(root.path()).unwrap();
    assert_eq!(
        copy_executable_with_limit(File::open(&payload).unwrap(), &mut staged, 4096),
        Err("archive_invalid")
    );

    let payload2 = root.path().join("big-bin.tar.gz");
    {
        let file = File::create(&payload2).unwrap();
        let enc = GzEncoder::new(file, Compression::fast());
        let mut builder = tar::Builder::new(enc);
        let data = vec![b'x'; 8192];
        let mut member = tar::Header::new_gnu();
        member.set_size(data.len() as u64);
        member.set_mode(0o755);
        builder
            .append_data(&mut member, "antigravity", &data[..])
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap();
    }
    let mut staged2 = NamedTempFile::new_in(root.path()).unwrap();
    assert_eq!(
        copy_executable_with_limit(File::open(&payload2).unwrap(), &mut staged2, 4096),
        Err("archive_invalid")
    );
}

#[tokio::test]
async fn reports_download_failed_when_payload_download_exceeds_limit() {
    let root = tempfile::tempdir().unwrap();
    let (fetch, service) = fixture(vec![("/payload", "200 OK", vec![b'a'; 32])]).await;
    let dest = root.path().join("payload");
    let err = download(
        &fetch,
        PAYLOAD_URL.to_owned(),
        &dest,
        Instant::now() + Duration::from_secs(10),
        Some(16),
        "download_failed",
    )
    .await;
    service.await.unwrap();
    assert_eq!(err, Err("download_failed"));
}
