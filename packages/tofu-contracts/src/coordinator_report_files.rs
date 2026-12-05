//! Prepared response-file snapshots and immutable Coordinator attachment receipts.

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// Private execution config on the report's already-settled ingest Attempt.
pub const RECEIPT_CONFIG: &str = "_coordinatorReportAttachments";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReportAttachment {
    pub path: String,
    pub format: String,
    pub content: String,
    pub info: Map<String, Value>,
}

fn policy() -> &'static Value {
    static POLICY: OnceLock<Value> = OnceLock::new();
    &POLICY.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../contracts/response_file_v1.schema.json"
        ))
        .expect("response file contract")
    })["x-policy"]
}

impl ReportAttachment {
    pub fn valid(
        &self,
        digest: impl Fn(&[u8]) -> String,
        decode: impl Fn(&str) -> Option<Vec<u8>>,
    ) -> bool {
        let info = &self.info;
        let Some(filename) = info.get("filename").and_then(Value::as_str) else {
            return false;
        };
        let Some((_, extension)) = filename.rsplit_once('.') else {
            return false;
        };
        let extension = format!(".{}", extension.to_ascii_lowercase());
        let media = &policy()["extensions"][extension];
        let binary = self.format == "file";
        let kind = if binary { "attachment" } else { "document" };
        if self.path.trim().is_empty()
            || self.path.chars().count() > 4096
            || self.path.contains('\0')
            || filename.chars().count() > 200
            || filename.contains(['/', '\\', '"', ';'])
            || filename.chars().any(char::is_control)
            || media[0] != self.format
            || media[1].as_str() != info.get("mime").and_then(Value::as_str)
            || info.len() != 7
            || info.get("version") != Some(&json!(1))
            || info.get("kind") != Some(&json!(kind))
            || info.get("scriptRisk")
                != Some(&json!(matches!(self.format.as_str(), "html" | "svg")))
        {
            return false;
        }
        let exact = |bytes: &[u8]| {
            !bytes.is_empty()
                && info.get("sizeBytes") == Some(&json!(bytes.len()))
                && info.get("sha256").and_then(Value::as_str) == Some(digest(bytes).as_str())
        };
        if !binary {
            return exact(self.content.as_bytes());
        }
        let Ok(Value::Object(mut envelope)) = serde_json::from_str::<Value>(&self.content) else {
            return false;
        };
        let Some(Value::String(data)) = envelope.remove("data") else {
            return false;
        };
        // The artifact authority hashes the stored envelope for content dedupe.
        // Reject noncanonical alternate layouts of the same bytes.
        Value::Object(envelope) == policy()["binaryEnvelope"]
            && canonical_envelope(&data) == self.content
            && decode(&data).is_some_and(|data| exact(&data))
    }

    pub fn stored_format(&self) -> &str {
        if self.format == "file" {
            "markdown"
        } else {
            &self.format
        }
    }

    pub fn metadata(&self, owner: u64) -> Value {
        let mut info = self.info.clone();
        info.insert("ownerUserId".into(), json!(owner));
        json!({"responseFile": info})
    }

    pub fn receipt(&self, artifact: &Value, owner: u64) -> Option<Value> {
        let info = &artifact["meta"]["responseFile"];
        let id = artifact["id"].as_str().filter(|id| !id.is_empty())?;
        let filename = info["filename"].as_str().filter(|name| !name.is_empty())?;
        if artifact["source"] != "response_file"
            || info["ownerUserId"] != owner
            || artifact["format"] != self.stored_format()
            || [
                "version",
                "kind",
                "mime",
                "sizeBytes",
                "sha256",
                "scriptRisk",
            ]
            .iter()
            .any(|field| info.get(*field) != self.info.get(*field))
        {
            return None;
        }
        let kind = if filename.to_ascii_lowercase().ends_with(".pptx") {
            "deck"
        } else if self.format == "file" {
            "file"
        } else {
            "document"
        };
        Some(json!({
            "artifactId": id, "filename": filename, "kind": kind,
            "sizeBytes": info["sizeBytes"], "path": self.path,
        }))
    }
}

fn canonical_envelope(base64: &str) -> String {
    // Match response-file/v1's sorted compact field order even with
    // serde_json's preserve_order feature.
    json!({"data":base64,"encoding":"base64","kind":"response_file","version":1}).to_string()
}
