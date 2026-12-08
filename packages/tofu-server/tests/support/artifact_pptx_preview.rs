//! Presentation geometry from a real owned response-file artifact on both stores.

use super::artifact_owner_reads::managed_browser_fixture;
use super::knowledge_batch_upload::{json_response, seed_other, OTHER_KEY};
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use sha2::{Digest, Sha256};
use tofu_media_studio::slides::{
    export_pptx::write_pptx_package,
    ooxml::{parse_zip_directory, read_zip_entry, ZipWriter},
};
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

#[test]
fn native_pptx_preview_accepts_valid_xml_formatting_on_sqlite() {
    verify_presentation_geometry(true, false);
}

#[test]
fn native_pptx_preview_accepts_valid_xml_formatting_on_tofudb() {
    verify_presentation_geometry(false, false);
}

#[test]
#[ignore = "requires managed Chromium with local sandbox support"]
fn native_pptx_selected_page_on_sqlite() {
    verify_presentation_geometry(true, true);
}

#[test]
#[ignore = "requires managed Chromium with local sandbox support"]
fn native_pptx_selected_page_on_tofudb() {
    verify_presentation_geometry(false, true);
}

fn preview_deck(root: &Path) -> Vec<u8> {
    let path = root.join("preview.pptx");
    let pages = [0, 1].map(|tone| {
        let source = format!("tone-{tone}.png");
        let image =
            tofu_core_utils::vault_api_utils::qr_matrix_to_png_data_uri(&[vec![tone]], 16, 0);
        let bytes = STANDARD
            .decode(image.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        std::fs::write(root.join(&source), bytes).unwrap();
        json!({"elements":[
            {"elementId":"selected","elementType":"text","bounds":[100,80,400,80],
             "content":{"text":"<a href='https://example.org/selected'>Selected slide</a>"}},
            {"elementId":"tone","elementType":"image","bounds":[500,300,160,160],"src":source}
        ]})
    });
    write_pptx_package(&json!({
        "out_path":path,"deck":{"root":root,"width":960,"height":540,"pages":pages},
    }))
    .unwrap();
    let original = std::fs::read(path).unwrap();
    let mut package = ZipWriter::new();
    for part in parse_zip_directory(&original).unwrap() {
        let bytes = read_zip_entry(&original, &part, 8 * 1024 * 1024).unwrap();
        if part.name == "ppt/presentation.xml" {
            let xml = std::str::from_utf8(&bytes).unwrap();
            assert_eq!(xml.matches("<p:sldId ").count(), 2);
            assert!(xml.contains("<p:sldSz cx=\"12192000\" cy=\"6858000\"/>"));
            let reformatted = xml.replace("<p:sldId ", "<p:sldId\n ").replace(
                "<p:sldSz cx=\"12192000\" cy=\"6858000\"/>",
                "<p:sldSz\n cx = '12192000'\n cy = '6858000'/>",
            );
            package
                .add_file(&part.name, reformatted.as_bytes())
                .unwrap();
        } else {
            package.add_file(&part.name, &bytes).unwrap();
        }
    }
    package.finish().unwrap()
}

fn storage_at(root: &Path, owner: u64, connection: &Value) -> StorageV2Client {
    let config = root.join(format!("preview-storage-{owner}.json"));
    std::fs::write(&config, connection.to_string()).unwrap();
    let client = StorageV2Client::new(read_connection_file(&config).unwrap()).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    client
}

fn verify_presentation_geometry(sqlite: bool, selected_page: bool) {
    let root = scratch(if sqlite {
        "pptx-preview-sqlite"
    } else {
        "pptx-preview-tofudb"
    });
    let sidecar = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| {
        let database = Arc::new(Mutex::new(
            AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
        ));
        (
            authority_with_owner(Some(database.clone()), 1),
            authority_with_owner(Some(database), 2),
        )
    });
    let connection = |port, owner| {
        if sqlite {
            json!({"host":"127.0.0.1","port":port,"token":TOKEN,"ownerId":owner,"backend":"sqlite","protocol":"storage.v1"})
        } else {
            json!({"host":"127.0.0.1","port":port,"token":TOKEN,"ownerId":owner,"tenantId":1})
        }
    };
    let (owner_port, foreign_port) = match (&sidecar, &native) {
        (Some(sidecar), _) => (sidecar.authority.port, sidecar.authority.port),
        (_, Some((owner, other))) => (owner.port, other.port),
        _ => unreachable!(),
    };
    let owner = connection(owner_port, 1);
    let foreign = connection(foreign_port, 2);
    let client = storage_at(&root, 1, &owner);
    let foreign_client = storage_at(&root, 2, &foreign);
    seed_other(|operation, payload, command| {
        if let Some(sidecar) = &sidecar {
            sidecar.seed(operation, payload, command)
        } else {
            foreign_client
                .command(operation, payload.as_object(), Some(command), None)
                .unwrap()
        }
    });
    client.command("turn.append_settled", json!({
        "user_id":1,"conversation_id":"preview-conversation","command_id":"preview-source",
        "turn_id":"preview-source","actor":"assistant","projection":{"content":"A two-slide deck"},
        "conversation_defaults":{"allowCreate":true},
    }).as_object(), Some("preview-source"), None).unwrap();
    let deck = preview_deck(&root);
    let digest = format!("{:x}", Sha256::digest(&deck));
    let blob = json!({"version":1,"data":STANDARD.encode(&deck)}).to_string();
    let artifact = client.command("artifact.create", json!({
        "user_id":1,"artifact_id":"reformatted-preview","source":"response_file","format":"markdown",
        "conv_id":"preview-conversation","task_id":"preview-source","title":"Slides","content":blob,"created_at":25,
        "meta":{"responseFile":{"version":1,"kind":"presentation","filename":"preview.pptx",
            "mime":"application/vnd.openxmlformats-officedocument.presentationml.presentation",
            "sizeBytes":deck.len(),"sha256":digest,"scriptRisk":false,"ownerUserId":1}},
    }).as_object(), Some("preview-artifact"), None).unwrap();
    assert_eq!(artifact["artifact"]["id"], "reformatted-preview");

    let browser_cache = selected_page.then(|| {
        let browser = tofu_browser::pdf_print::managed_chromium(Path::new("."))
            .expect("install managed Chromium before running presentation certification");
        managed_browser_fixture(&root, Some(&browser))
    });
    let server = start_server_at_connection(root, owner, |_, command| {
        if let Some(cache) = browser_cache {
            command.env("PLAYWRIGHT_BROWSERS_PATH", cache);
        }
    });
    let uri = "/api/v4/artifacts/reformatted-preview/pages";
    let response = json_response(&get(server.address, uri), 200);
    assert_eq!(response["data"]["artifactId"], "reformatted-preview");
    assert_eq!(response["data"]["sha256"], digest);
    assert_eq!(response["data"]["pageCount"], 2);
    assert_eq!(response["data"]["width"].as_f64(), Some(960.0));
    assert_eq!(response["data"]["height"].as_f64(), Some(540.0));
    let head = request_with_token(server.address, "HEAD", uri, None);
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert!(head.split_once("\r\n\r\n").unwrap().1.is_empty(), "{head}");
    if selected_page {
        let capture = |index| {
            let response = request_with_body_bytes_timeout(
                server.address,
                "GET",
                &format!("{uri}/{index}"),
                None,
                "",
                tofu_browser::pdf_print::PRINT_TIMEOUT + HTTP_RESPONSE_TIMEOUT,
            );
            json_response(std::str::from_utf8(&response).unwrap(), 200)
        };
        let page = capture(1);
        let data = &page["data"];
        assert_eq!(data["index"], 1);
        assert_eq!(data["pageCount"], 2);
        assert_eq!(data["links"].as_array().unwrap().len(), 1);
        assert_eq!(data["links"][0]["href"], "https://example.org/selected");
        assert!(data["links"][0]["x"].as_f64().unwrap() > 0.09);
        assert!(data["links"][0]["w"].as_f64().unwrap() > 0.03);
        let png = STANDARD
            .decode(
                data["image"]
                    .as_str()
                    .unwrap()
                    .strip_prefix("data:image/png;base64,")
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 1440);
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 810);
        let first = capture(0);
        assert_eq!(first["data"]["index"], 0);
        assert_eq!(first["data"]["links"], data["links"]);
        assert!(
            first["data"]["image"] != data["image"],
            "only the embedded bitmap differs"
        );
        json_response(&get(server.address, &format!("{uri}/2")), 404);
    }
    let other =
        start_server_at_connection(scratch("pptx-preview-foreign-owner"), foreign, |_, cmd| {
            cmd.env("TOFUDB_OWNER_ID", "2")
                .env("TOFU_AUTH_MODE", "multi-user");
        });
    json_response(
        &request_with_token(other.address, "GET", uri, Some(OTHER_KEY)),
        404,
    );
    if selected_page {
        json_response(
            &request_with_token(other.address, "GET", &format!("{uri}/1"), Some(OTHER_KEY)),
            404,
        );
    }
}
