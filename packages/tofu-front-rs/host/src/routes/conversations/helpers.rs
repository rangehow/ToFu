//! Shared conversation sync/v3 response, crypto, and image-sniffing helpers.

use super::*;

// ── Wave 4 Conversation & Chat Mutations / Reads ───────────────────────

pub(super) const SCHEDULED_COMPACTION_NAMESPACE: &str = "conversation.working_view_compaction.v1";

pub(super) use tofu_bytes_util::sha256_hex as sha256_hex_bytes;

pub(super) fn delete_receipt_command_id(kind: &str, identities: &[&str]) -> String {
    let joined = identities.join("\0");
    format!("{kind}:{}", sha256_hex_bytes(joined.as_bytes()))
}

/// Apply the public Turn adapters to a stored file-history command replay.
pub(in crate::routes) fn prepare_public_point_turn(stored: &mut Value) -> bool {
    let Some(obj) = stored.as_object_mut() else {
        return false;
    };
    if !obj
        .get("presentationId")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty())
    {
        let fallback_id = obj
            .get("turnId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        obj.insert("presentationId".to_owned(), Value::String(fallback_id));
    }
    adapt_turn_read(stored);
    normalize_public_turn(stored) || snapshot_projection::normalize_legacy(stored)
}

pub(in crate::routes) fn raw_v3_ok(method: &Method, val: &Value) -> Response<BoxBody> {
    let mut owned = val.clone();
    if let Some(obj) = owned.as_object_mut() {
        obj.entry("ok".to_owned()).or_insert(Value::Bool(true));
    }
    let bytes = serde_json::to_vec(&owned).unwrap_or_else(|_| b"{\"ok\":true}".to_vec());
    json_bytes_response(
        method,
        StatusCode::OK,
        bytes,
        Some("private, no-store"),
        &[],
    )
}

pub(in crate::routes) fn native_turn_command_error(
    method: &Method,
    err: &crate::routes::RouteStorageError,
    operation: &str,
    request_id: &str,
) -> Response<BoxBody> {
    if err.code == "database_not_found" {
        return native_error_response(
            method,
            StatusCode::NOT_FOUND,
            &err.message,
            None,
            request_id,
        );
    }
    if err.code == "database_conflict" {
        let mut body = Map::new();
        body.insert(
            "error".to_owned(),
            json!({"kind": err.code, "message": err.message}),
        );
        body.insert("ok".to_owned(), Value::Bool(false));
        if !request_id.is_empty() {
            body.insert(
                "request_id".to_owned(),
                Value::String(request_id.to_owned()),
            );
        }
        let mut bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
        bytes.push(b'\n');
        return json_bytes_response(method, StatusCode::CONFLICT, bytes, None, &[]);
    }
    native_storage_error_response(method, err, operation, request_id)
}

// ── Wave 5 Batch D: Search, Config/Settings Resolve, Export, Turn Sync,
//    Tool Results/Images/Effects, Turn Mutations, Autopilot, Flow Trace ──

pub(super) const SEARCH_MAX_QUERY_CHARS: usize = 512;
pub(super) const SEARCH_MAX_QUERY_TERMS: usize = 32;
pub(super) const SEARCH_PAGE_RESULTS: usize = 50;
pub(super) const MAX_TURN_IMAGES: i64 = 20;
pub(super) const MAX_TURN_IMAGE_BYTES: usize = 8 * 1024 * 1024;
pub(super) const MAX_TURN_IMAGE_ENCODED_CHARS: usize = MAX_TURN_IMAGE_BYTES.div_ceil(3) * 4;
pub(super) const SYNC_HEARTBEAT_INTERVAL_MS: i64 = 15_000;
pub(super) const CONTEXT_EXPERIMENT_BLOCKS: [&str; 6] = [
    "cache",
    "tools",
    "responses",
    "orchestration",
    "context",
    "compaction",
];
pub(super) const LAZY_READ_TOOLS: [&str; 9] = [
    "read_files",
    "search_files",
    "grep_search",
    "find_files",
    "list_dir",
    "get_conversation",
    "read_tool_artifact",
    "search_tool_artifact",
    "repo_map",
];
pub(super) const COMMAND_TOOLS: [&str; 2] = ["run_command", "code_exec"];
pub(super) const UNSAFE_TOOL_FLAGS: [&str; 10] = [
    "timedOut",
    "interrupted",
    "notRun",
    "background",
    "backgrounded",
    "backgroundCompleted",
    "rejected",
    "_rejected",
    "rejection",
    "error",
];
pub(super) const UNSAFE_TOOL_STATUSES: [&str; 5] =
    ["error", "failed", "rejected", "interrupted", "running"];
pub(super) const RESERVED_EXECUTION_FIELDS: [&str; 14] = [
    "_turnOwnerUserId",
    "_turnPrincipalKind",
    "_turnPrincipalSubject",
    "_turnPrincipalSubjectId",
    "_turnPrincipalTenantId",
    "_turnPrincipalScopes",
    "_turnExecutionCaps",
    "_manualDetectAdmission",
    "_trustedProjectDispatch",
    "_coordinatorDispatch",
    "_dispatchAuthority",
    "_workerExecutionIdentity",
    "_workspaceTaskId",
    tofu_contracts::conversation_dispatch::USAGE_RECOVERY_CONFIRMATION_FIELD,
];

/// Canonical union of `contracts/conversation_execution_identity_v1.json`'s
/// `reservedConfigFields` and legacy runtime execution authority keys.
pub(super) fn canonical_reserved_execution_fields() -> &'static std::collections::BTreeSet<String> {
    static FIELDS: std::sync::OnceLock<std::collections::BTreeSet<String>> =
        std::sync::OnceLock::new();
    FIELDS.get_or_init(|| {
        let mut set = std::collections::BTreeSet::new();
        if let Ok(doc) = serde_json::from_str::<Value>(include_str!(
            "../../../../../../contracts/conversation_execution_identity_v1.json"
        )) {
            if let Ok(contract) =
                tofu_conversation_sync::execution_identity::IdentityContract::from_value(&doc)
            {
                set.extend(contract.reserved_fields);
            }
        }
        for key in RESERVED_EXECUTION_FIELDS {
            set.insert(key.to_owned());
        }
        set
    })
}

pub(super) fn server_boot_id() -> &'static str {
    crate::process_boot_id()
}

pub(super) fn json_val_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub(super) fn value_to_py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub(super) fn const_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Pure-Rust RFC 7693 BLAKE2s with personalization (`#forbid(unsafe_code)`).
fn blake2s_personalized(input: &[u8], out_len: usize, person: &[u8]) -> Vec<u8> {
    const IV: [u32; 8] = [
        0x6A09_E667,
        0xBB67_AE85,
        0x3C6E_F372,
        0xA54F_F53A,
        0x510E_527F,
        0x9B05_688C,
        0x1F83_D9AB,
        0x5BE0_CD19,
    ];
    const SIGMA: [[usize; 16]; 10] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
        [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
        [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
        [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
        [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
        [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
        [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
        [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
        [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
        [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
    ];
    let mut param = [0u8; 32];
    param[0] = out_len as u8;
    param[2] = 1;
    param[3] = 1;
    let plen = person.len().min(8);
    param[24..24 + plen].copy_from_slice(&person[..plen]);

    let mut h = IV;
    for (i, slot) in h.iter_mut().enumerate() {
        *slot ^= u32::from_le_bytes([
            param[4 * i],
            param[4 * i + 1],
            param[4 * i + 2],
            param[4 * i + 3],
        ]);
    }
    let compress = |h: &mut [u32; 8], block: &[u8; 64], t: u64, last: bool| {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            *word = u32::from_le_bytes([
                block[4 * i],
                block[4 * i + 1],
                block[4 * i + 2],
                block[4 * i + 3],
            ]);
        }
        let mut v = [0u32; 16];
        v[..8].copy_from_slice(h);
        v[8..].copy_from_slice(&IV);
        v[12] ^= t as u32;
        v[13] ^= (t >> 32) as u32;
        if last {
            v[14] = !v[14];
        }
        #[inline]
        fn g(v: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, x: u32, y: u32) {
            v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
            v[d] = (v[d] ^ v[a]).rotate_right(16);
            v[c] = v[c].wrapping_add(v[d]);
            v[b] = (v[b] ^ v[c]).rotate_right(12);
            v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
            v[d] = (v[d] ^ v[a]).rotate_right(8);
            v[c] = v[c].wrapping_add(v[d]);
            v[b] = (v[b] ^ v[c]).rotate_right(7);
        }
        for s in &SIGMA {
            g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
            g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
            g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
            g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
            g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
            g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
            g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
            g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
        }
        for i in 0..8 {
            h[i] ^= v[i] ^ v[i + 8];
        }
    };

    if input.is_empty() {
        compress(&mut h, &[0u8; 64], 0, true);
    } else {
        let mut offset = 0usize;
        let mut t = 0u64;
        while input.len() - offset > 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&input[offset..offset + 64]);
            t += 64;
            compress(&mut h, &block, t, false);
            offset += 64;
        }
        let rem = input.len() - offset;
        let mut block = [0u8; 64];
        block[..rem].copy_from_slice(&input[offset..]);
        t += rem as u64;
        compress(&mut h, &block, t, true);
    }
    let mut out = Vec::with_capacity(32);
    for word in h {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.truncate(out_len);
    out
}

pub(super) fn turn_image_owner_scope(user_id: i64, conv_id: &str) -> String {
    let mut material = Vec::with_capacity(32 + conv_id.len());
    material.extend_from_slice(user_id.to_string().as_bytes());
    material.push(0);
    material.extend_from_slice(conv_id.as_bytes());
    let digest = blake2s_personalized(&material, 12, b"tofuimg");
    hex::encode(digest)
}

pub(super) fn is_lower_hex_of_len(s: &str, expected: usize) -> bool {
    s.len() == expected && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn decode_standard_base64(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return None;
    }
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' || (b & 0x0f) != 0 {
                return None;
            }
            out.push((a << 2) | (b >> 4));
        } else if chunk[3] == b'=' {
            if !is_last {
                return None;
            }
            let c = val(chunk[2])?;
            if (c & 0x03) != 0 {
                return None;
            }
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        } else {
            let c = val(chunk[2])?;
            let d = val(chunk[3])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            out.push((c << 6) | d);
        }
    }
    Some(out)
}

pub(super) use tofu_conversation_sync::turn_image::sniff_image_mime;

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn raw_v3_ok_sets_private_no_store_cache_control() {
        for method in [Method::GET, Method::POST, Method::HEAD] {
            let resp = raw_v3_ok(&method, &json!({"state": "ready"}));
            assert_eq!(resp.status(), StatusCode::OK, "method={method}");
            assert_eq!(
                resp.headers()
                    .get(CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("private, no-store"),
                "method={method}"
            );
            assert!(resp.headers().get(ETAG).is_none(), "method={method}");
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            if method == Method::HEAD {
                assert!(bytes.is_empty());
            } else {
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body, json!({"ok": true, "state": "ready"}));
            }
        }
    }
}
