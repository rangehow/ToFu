//! Valid browser-shaped multipart PPTX import through the configured Rust host.
use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_media_studio::slides::{
    export_pptx::write_pptx_package,
    ooxml::{parse_zip_directory, read_zip_entry, ZipWriter},
};

const IMPORT: &str = "/api/v4/slides/import-template";

fn branded_pptx(root: &Path) -> Vec<u8> {
    let path = root.join("brand.pptx");
    write_pptx_package(&json!({
        "out_path":path,
        "deck":{"width":960,"height":540,"pages":[{"elements":[
            {"elementId":"body","elementType":"text","bounds":[90,90,600,100],
             "content":{"text":"Brand example"}}
        ]}]},
    }))
    .unwrap();
    let source = std::fs::read(path).unwrap();
    let mut output = ZipWriter::new();
    for part in parse_zip_directory(&source).unwrap() {
        let bytes = read_zip_entry(&source, &part, 8 * 1024 * 1024).unwrap();
        if part.name == "ppt/theme/theme1.xml" {
            let theme = std::str::from_utf8(&bytes).unwrap();
            assert!(theme.contains("4F81BD"));
            let modified = theme
                .replace("4F81BD", "13579B")
                .replace(
                    "<a:majorFont><a:latin typeface=\"MiSans\"/>",
                    "<a:majorFont><a:latin typeface=\"Brand Serif\"/>",
                )
                .replace(
                    "<a:minorFont><a:latin typeface=\"MiSans\"/>",
                    "<a:minorFont><a:latin typeface=\"Brand Text\"/>",
                );
            output.add_file(&part.name, modified.as_bytes()).unwrap();
        } else {
            output.add_file(&part.name, &bytes).unwrap();
        }
    }
    output.finish().unwrap()
}

fn upload(address: SocketAddr, bytes: &[u8], title: &str, key: Option<&str>) -> String {
    let mut body = format!(
        "--slide-template-fixture\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\n{title}\r\n\
         --slide-template-fixture\r\nContent-Disposition: form-data; name=\"file\"; filename=\"brand.pptx\"\r\n\r\n"
    ).into_bytes();
    body.extend_from_slice(bytes);
    body.extend_from_slice(b"\r\n--slide-template-fixture--\r\n");
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
        .unwrap();
    let auth = key
        .map(|k| format!("Authorization: Bearer {k}\r\n"))
        .unwrap_or_default();
    write!(stream,
        "POST {IMPORT} HTTP/1.1\r\nHost: test\r\n{auth}Content-Type: multipart/form-data; boundary=slide-template-fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len(),
    ).unwrap();
    stream.write_all(&body).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

#[test]
fn native_slide_template_import_persists_normalized_theme_on_sqlite() {
    let root = scratch("slide-template-sqlite");
    let authority = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({
        "host":"127.0.0.1","port":authority.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let source = branded_pptx(&root);
    let server = start_server_at_connection(root, connection, |_, _| {});
    let result = json_response(&upload(server.address, &source, "Fixture Brand", None), 200);
    assert_eq!(result["data"]["title"], "Fixture Brand");
    assert_eq!(result["data"]["theme"]["colors"]["primary"], "#13579B");
    assert_eq!(result["data"]["size"], json!([960, 540]));
    assert_eq!(result["data"]["source_pages"], 1);
    assert_eq!(result["data"]["font_substitutions"]["Brand Text"], "MiSans");
    assert_eq!(
        result["data"]["font_substitutions"]["Brand Serif"],
        "Noto Serif SC"
    );
}
