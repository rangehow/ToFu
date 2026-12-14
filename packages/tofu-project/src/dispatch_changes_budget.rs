//! Pure-Rust `lib/project_dispatch/` continuity contract expansion, scope changes,
//! request budget accounting, and publication views:
//! - `continuity_contract`
//! - `scope_changes`
//! - `request_budget`
//! - `publication`

use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::dispatch_core::{
    acct_holder_consumption, canonical_compact_json, canonical_py_default_json,
};
use crate::error::{ProjectError, ProjectResult};

use tofu_bytes_util::sha256_hex;

/// Pure-Rust RFC 3174 SHA-1 (used solely for RFC 4122 UUIDv5 determinism in `command_identity`).
pub(crate) fn sha1_bytes(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;

    let bit_len = (data.len() as u64) * 8;
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, h) in [h0, h1, h2, h3, h4].iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&h.to_be_bytes());
    }
    out
}

pub fn uuidv5_from_bytes(namespace: &[u8; 16], name: &str) -> String {
    let mut buf = Vec::with_capacity(16 + name.len());
    buf.extend_from_slice(namespace);
    buf.extend_from_slice(name.as_bytes());
    let digest = sha1_bytes(&buf);
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// RFC 4122 UUIDv5 with `uuid.NAMESPACE_URL` (`6ba7b811-9dad-11d1-80b4-00c04fd430c8`).
pub fn uuidv5_url(name: &str) -> String {
    const NAMESPACE_URL: [u8; 16] = [
        0x6b, 0xa7, 0xb8, 0x11, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30,
        0xc8,
    ];
    uuidv5_from_bytes(&NAMESPACE_URL, name)
}

pub fn parse_uuid_bytes(s: &str) -> ProjectResult<[u8; 16]> {
    let stripped = s
        .trim()
        .trim_start_matches("urn:uuid:")
        .trim_matches(|c| c == '{' || c == '}');
    let bad = || ProjectError::value("badly formed hexadecimal UUID string");
    // Validate the ASCII hex alphabet on bytes *before* slicing: a multi-byte
    // scalar of the right total length would otherwise split mid-character.
    let hex: Vec<u8> = stripped.bytes().filter(|byte| *byte != b'-').collect();
    if hex.len() != 32 || !hex.iter().all(u8::is_ascii_hexdigit) {
        return Err(bad());
    }
    let mut out = [0u8; 16];
    for (index, pair) in hex.chunks_exact(2).enumerate() {
        let text = std::str::from_utf8(pair).map_err(|_| bad())?;
        out[index] = u8::from_str_radix(text, 16).map_err(|_| bad())?;
    }
    Ok(out)
}

pub fn uuidv5_ns(ns_uuid_str: &str, name: &str) -> ProjectResult<String> {
    let ns = parse_uuid_bytes(ns_uuid_str)?;
    Ok(uuidv5_from_bytes(&ns, name))
}

fn check_identifier(value: &Value, max_len: usize) -> ProjectResult<&str> {
    let Some(s) = value.as_str() else {
        return Err(ProjectError::ProjectDispatch(
            "Invalid project dispatch identifier".into(),
        ));
    };
    if s.is_empty()
        || s.chars().count() > max_len
        || s != s.trim()
        || s.chars().any(|c| (c as u32) < 32)
    {
        return Err(ProjectError::ProjectDispatch(
            "Invalid project dispatch identifier".into(),
        ));
    }
    Ok(s)
}

fn check_positive_revision(value: &Value) -> ProjectResult<i64> {
    if value.is_boolean() {
        return Err(ProjectError::ProjectDispatch(
            "Invalid project dispatch revision".into(),
        ));
    }
    match value.as_i64() {
        Some(n) if n >= 1 => Ok(n),
        _ => Err(ProjectError::ProjectDispatch(
            "Invalid project dispatch revision".into(),
        )),
    }
}

// ═══════════════════════════════════════════════════════════════════
//  Continuity Contract (`continuity_contract`)
// ═══════════════════════════════════════════════════════════════════

pub fn contract_expand_schema(
    authorities: &HashMap<String, String>,
    docs: &HashMap<String, Value>,
    domain: &str,
    name: &str,
) -> ProjectResult<Value> {
    let doc = docs
        .get(domain)
        .ok_or_else(|| ProjectError::value("Unknown project continuity contract"))?;
    let root = doc
        .get("$defs")
        .and_then(|d| d.get(name))
        .ok_or_else(|| ProjectError::value(format!("Unknown schema $def {name}")))?;

    fn expand(
        value: &Value,
        owner: &str,
        ancestors: &[(String, String)],
        authorities: &HashMap<String, String>,
        docs: &HashMap<String, Value>,
    ) -> ProjectResult<Value> {
        match value {
            Value::Object(obj) => {
                if let Some(ref_val) = obj.get("$ref").and_then(Value::as_str) {
                    let (resource, sep, pointer) = match ref_val.split_once('#') {
                        Some((r, p)) => (r, "#", p),
                        None => (ref_val, "", ""),
                    };
                    let target = if !resource.is_empty() {
                        let matches: Vec<&String> = authorities
                            .iter()
                            .filter(|(_, path)| path.as_str() == resource)
                            .map(|(k, _)| k)
                            .collect();
                        if matches.len() != 1 {
                            return Err(ProjectError::value(
                                "Project continuity references must use a declared local authority",
                            ));
                        }
                        matches[0].as_str()
                    } else {
                        owner
                    };
                    let identity = (target.to_owned(), pointer.to_owned());
                    if sep.is_empty() || !pointer.starts_with('/') || ancestors.contains(&identity)
                    {
                        return Err(ProjectError::value(
                            "Invalid or recursive project continuity reference",
                        ));
                    }
                    let mut referred = docs.get(target).ok_or_else(|| {
                        ProjectError::value("Unknown project continuity contract")
                    })?;
                    for part in pointer[1..].split('/') {
                        let decoded = part.replace("~1", "/").replace("~0", "~");
                        referred = referred.get(&decoded).ok_or_else(|| {
                            ProjectError::value(format!("Missing JSON pointer segment {decoded}"))
                        })?;
                    }
                    let mut next_ancestors = ancestors.to_vec();
                    next_ancestors.push(identity);
                    let resolved = expand(referred, target, &next_ancestors, authorities, docs)?;
                    let mut siblings = Map::new();
                    for (k, v) in obj {
                        if k != "$ref" {
                            siblings
                                .insert(k.clone(), expand(v, owner, ancestors, authorities, docs)?);
                        }
                    }
                    if siblings.is_empty() {
                        Ok(resolved)
                    } else {
                        Ok(json!({"allOf": [resolved, Value::Object(siblings)]}))
                    }
                } else {
                    let mut out = Map::new();
                    for (k, v) in obj {
                        out.insert(k.clone(), expand(v, owner, ancestors, authorities, docs)?);
                    }
                    Ok(Value::Object(out))
                }
            }
            Value::Array(arr) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    out.push(expand(item, owner, ancestors, authorities, docs)?);
                }
                Ok(Value::Array(out))
            }
            other => Ok(other.clone()),
        }
    }

    expand(root, domain, &[], authorities, docs)
}

// ═══════════════════════════════════════════════════════════════════
//  Scope Changes (`scope_changes`)
// ═══════════════════════════════════════════════════════════════════

pub fn sc_inline_schema(contract: &Value, name: &str) -> ProjectResult<Value> {
    let defs = contract
        .get("$defs")
        .and_then(Value::as_object)
        .ok_or_else(|| ProjectError::value("contract missing $defs"))?;
    let root = defs
        .get(name)
        .ok_or_else(|| ProjectError::value(format!("unknown $def {name}")))?;
    fn inline(v: &Value, defs: &Map<String, Value>) -> ProjectResult<Value> {
        match v {
            Value::Object(obj) => {
                if let Some(r) = obj.get("$ref").and_then(Value::as_str) {
                    let key = r.rsplit('/').next().unwrap_or("");
                    let target = defs
                        .get(key)
                        .ok_or_else(|| ProjectError::value(format!("missing $def {key}")))?;
                    return inline(target, defs);
                }
                let mut out = Map::new();
                for (k, val) in obj {
                    out.insert(k.clone(), inline(val, defs)?);
                }
                Ok(Value::Object(out))
            }
            Value::Array(arr) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    out.push(inline(item, defs)?);
                }
                Ok(Value::Array(out))
            }
            other => Ok(other.clone()),
        }
    }
    inline(root, defs)
}

pub fn sc_query_parameters(contract: &Value) -> ProjectResult<Vec<Value>> {
    let def = sc_inline_schema(contract, "listQuery")?;
    let required: HashSet<&str> = def
        .get("required")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let props = def
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| ProjectError::value("listQuery missing properties"))?;
    Ok(props
        .iter()
        .map(|(k, v)| {
            json!({
                "name": k,
                "in": "query",
                "required": required.contains(k.as_str()),
                "schema": v,
            })
        })
        .collect())
}

pub fn sc_command_identity(
    repo_key: &str,
    command_id: &Value,
    max_id_len: usize,
) -> ProjectResult<String> {
    let cid = check_identifier(command_id, max_id_len)?;
    Ok(uuidv5_url(&format!(
        "project-scope-change:v1:{repo_key}:{cid}"
    )))
}

pub fn sc_check_cancellation(
    execution: &Value,
    outcome: &Value,
    terminal_statuses: &HashSet<String>,
) -> ProjectResult<()> {
    let state = outcome.get("state").and_then(Value::as_str).unwrap_or("");
    let status = outcome.get("status").and_then(Value::as_str).unwrap_or("");
    let exec_is_none = execution.is_null();
    if (state == "unbound") != exec_is_none
        || (state == "signaled" && status != "abort_signaled")
        || (state == "terminal" && !(terminal_statuses.contains(status) || status == "cancelled"))
    {
        return Err(ProjectError::ProjectDispatch(
            "Cancellation receipt cannot prove this execution outcome".into(),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn sc_append_plan(
    value: &Value,
    request: &Value,
    owner: i64,
    tenant: &str,
    subject: &str,
    identity: &str,
    clock: &Value,
    max_changes: usize,
    max_id_len: usize,
) -> ProjectResult<Value> {
    let scope_changes = value
        .get("scopeChanges")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if let Some(old) = scope_changes
        .iter()
        .find(|r| r.get("changeId").and_then(Value::as_str) == Some(identity))
    {
        if old.get("request") != Some(request)
            || old.get("tenant").and_then(Value::as_str) != Some(tenant)
            || old.get("subject").and_then(Value::as_str) != Some(subject)
        {
            return Err(ProjectError::ProjectDispatch(
                "Scope change command reused with changed request or granter".into(),
            ));
        }
        return Ok(json!({"replay": true, "change": old, "selected_ids": [], "recipient_ids": []}));
    }
    if scope_changes.len() >= max_changes {
        return Err(ProjectError::ProjectDispatch(
            "Scope change capacity reached; no evidence evicted".into(),
        ));
    }
    let assignments = value
        .get("assignments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let source = request
        .get("authorizationSource")
        .and_then(|s| s.get("conversationId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let coordinator_id = request
        .get("coordinatorId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let source_ok = source == coordinator_id
        || assignments.iter().any(|r| {
            r.get("request")
                .and_then(|q| q.get("recipientId"))
                .and_then(Value::as_str)
                == Some(source)
                && r.get("request")
                    .and_then(|q| q.get("coordinatorId"))
                    .and_then(Value::as_str)
                    == Some(coordinator_id)
                && r.get("grant")
                    .and_then(|g| g.get("tenant"))
                    .and_then(Value::as_str)
                    == Some(tenant)
        });
    if !source_ok {
        return Err(ProjectError::ProjectDispatch(
            "Human source must be coordinator or an owned worker".into(),
        ));
    }
    let kind = request.get("kind").and_then(Value::as_str).unwrap_or("");
    let targets = request
        .get("targets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if kind == "shrink" && targets.is_empty() {
        return Err(ProjectError::ProjectDispatch(
            "Scope shrink requires at least one pinned grant".into(),
        ));
    }
    let by_id: HashMap<&str, &Value> = assignments
        .iter()
        .filter_map(|r| r.get("id").and_then(Value::as_str).map(|id| (id, r)))
        .collect();
    let mut ids: HashSet<&str> = HashSet::new();
    let mut selected: Vec<&Value> = Vec::new();
    let mut selected_ids: Vec<String> = Vec::new();
    let mut recipient_ids: Vec<String> = Vec::new();
    for pin in targets {
        let aid = check_identifier(pin.get("assignmentId").unwrap_or(&Value::Null), max_id_len)?;
        let pin_rev = check_positive_revision(pin.get("grantRevision").unwrap_or(&Value::Null))?;
        if !ids.insert(aid) {
            return Err(ProjectError::ProjectDispatch(
                "Duplicate scope change target".into(),
            ));
        }
        let Some(row) = by_id.get(aid).copied() else {
            return Err(ProjectError::ProjectDispatch(
                "Assignment not found in owned project".into(),
            ));
        };
        let grant = row.get("grant").unwrap_or(&Value::Null);
        let revoked = grant
            .get("revoked")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let g_rev = grant.get("revision").and_then(Value::as_i64).unwrap_or(-1);
        let g_tenant = grant.get("tenant").and_then(Value::as_str).unwrap_or("");
        let r_coord = row
            .get("request")
            .and_then(|q| q.get("coordinatorId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if g_tenant != tenant || revoked || g_rev != pin_rev || r_coord != coordinator_id {
            return Err(ProjectError::ProjectDispatch(
                "Target grant revision, tenant or coordinator changed".into(),
            ));
        }
        if let Some(rec) = row
            .get("request")
            .and_then(|q| q.get("recipientId"))
            .and_then(Value::as_str)
        {
            recipient_ids.push(rec.to_owned());
        }
        selected.push(row);
        selected_ids.push(aid.to_owned());
    }
    if kind == "stop_project" {
        let current: HashSet<&str> = assignments
            .iter()
            .filter(|r| {
                !r.get("grant")
                    .and_then(|g| g.get("revoked"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    && r.get("grant")
                        .and_then(|g| g.get("tenant"))
                        .and_then(Value::as_str)
                        == Some(tenant)
                    && r.get("request")
                        .and_then(|q| q.get("coordinatorId"))
                        .and_then(Value::as_str)
                        == Some(coordinator_id)
            })
            .filter_map(|r| r.get("id").and_then(Value::as_str))
            .collect();
        if ids != current {
            return Err(ProjectError::ProjectDispatch(
                "Project stop requires exact pins for all current grants".into(),
            ));
        }
    }
    let mut revocations = Vec::with_capacity(selected.len());
    let mut notif_recipients: BTreeSet<String> = BTreeSet::new();
    notif_recipients.insert(coordinator_id.to_owned());
    for row in selected {
        let rev = row["grant"]["revision"].as_i64().unwrap_or(0);
        let revoked_revision = rev.checked_add(1).ok_or_else(|| {
            ProjectError::project_dispatch("Scope change grant revision is exhausted")
        })?;
        let rec = row["request"]["recipientId"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let exec = row.get("execution").cloned().unwrap_or(Value::Null);
        let cancel_state = if exec.is_null() { "unbound" } else { "pending" };
        notif_recipients.insert(rec.clone());
        revocations.push(json!({
            "assignmentId": row["id"],
            "grantRevision": rev,
            "revokedRevision": revoked_revision,
            "recipientId": rec,
            "execution": exec,
            "cancellation": {"state": cancel_state, "status": "", "error": ""},
        }));
    }
    notif_recipients.remove(source);
    let notifications: Vec<Value> = notif_recipients
        .into_iter()
        .map(|rec| {
            json!({
                "recipientId": rec,
                "state": "pending",
                "messageId": "",
                "error": "",
            })
        })
        .collect();
    let change = json!({
        "changeId": identity,
        "request": request,
        "owner": owner,
        "tenant": tenant,
        "subject": subject,
        "createdAt": clock,
        "revocations": revocations,
        "notifications": notifications,
    });
    Ok(json!({
        "replay": false,
        "change": change,
        "selected_ids": selected_ids,
        "recipient_ids": recipient_ids,
    }))
}

pub fn sc_check_extension_rules(
    value: &Value,
    owner: i64,
    project: &str,
    terminal_statuses: &HashSet<String>,
    max_id_len: usize,
) -> ProjectResult<()> {
    let scope_changes = value
        .get("scopeChanges")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let assignments = value
        .get("assignments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let by_id: HashMap<&str, &Value> = assignments
        .iter()
        .filter_map(|r| r.get("id").and_then(Value::as_str).map(|id| (id, r)))
        .collect();

    let mut seen: HashSet<&str> = HashSet::new();
    for change in scope_changes {
        let ch_owner = change
            .get("owner")
            .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
        let ch_proj = change
            .get("request")
            .and_then(|r| r.get("projectPath"))
            .and_then(Value::as_str);
        let ch_id = change.get("changeId").and_then(Value::as_str).unwrap_or("");
        if ch_owner != Some(owner) || ch_proj != Some(project) || !seen.insert(ch_id) {
            return Err(ProjectError::ProjectDispatch(
                "Invalid scope change binding/identity".into(),
            ));
        }
        let proj_rev = change
            .get("request")
            .and_then(|r| r.get("authorizationSource"))
            .and_then(|a| a.get("projectionRevision"))
            .unwrap_or(&Value::Null);
        check_positive_revision(proj_rev)?;

        let targets = change
            .get("request")
            .and_then(|r| r.get("targets"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut pins: HashMap<&str, &Value> = HashMap::new();
        for p in targets {
            let aid = p.get("assignmentId").and_then(Value::as_str).unwrap_or("");
            pins.insert(aid, p.get("grantRevision").unwrap_or(&Value::Null));
        }
        let revocations = change
            .get("revocations")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let rev_ids: HashSet<&str> = revocations
            .iter()
            .filter_map(|r| r.get("assignmentId").and_then(Value::as_str))
            .collect();
        let pin_ids: HashSet<&str> = pins.keys().copied().collect();
        if pins.len() != targets.len() || revocations.len() != pins.len() || rev_ids != pin_ids {
            return Err(ProjectError::ProjectDispatch(
                "Scope change target evidence differs".into(),
            ));
        }
        for r in revocations {
            let revoked_rev =
                check_positive_revision(r.get("revokedRevision").unwrap_or(&Value::Null))?;
            sc_check_cancellation(
                r.get("execution").unwrap_or(&Value::Null),
                r.get("cancellation").unwrap_or(&Value::Null),
                terminal_statuses,
            )?;
            let aid = r.get("assignmentId").and_then(Value::as_str).unwrap_or("");
            let Some(assignment) = by_id.get(aid).copied() else {
                return Err(ProjectError::ProjectDispatch(
                    "Assignment not found in owned project".into(),
                ));
            };
            let g_rev_val = r.get("grantRevision").unwrap_or(&Value::Null);
            let g_rev_int = if g_rev_val.is_boolean() {
                None
            } else {
                g_rev_val.as_i64()
            };
            let ok = Some(g_rev_val) == pins.get(aid).copied()
                && g_rev_int.is_some_and(|gr| revoked_rev == gr + 1)
                && assignment
                    .get("grant")
                    .and_then(|g| g.get("revision"))
                    .and_then(Value::as_i64)
                    == Some(revoked_rev)
                && assignment
                    .get("grant")
                    .and_then(|g| g.get("revoked"))
                    .and_then(Value::as_bool)
                    == Some(true)
                && assignment.get("grant").and_then(|g| g.get("tenant")) == change.get("tenant")
                && assignment.get("request").and_then(|q| q.get("recipientId"))
                    == r.get("recipientId")
                && assignment
                    .get("request")
                    .and_then(|q| q.get("coordinatorId"))
                    == change.get("request").and_then(|q| q.get("coordinatorId"))
                && assignment.get("execution") == r.get("execution");
            if !ok {
                return Err(ProjectError::ProjectDispatch(
                    "Scope change revocation evidence differs".into(),
                ));
            }
        }
        let mut expected_recips: HashSet<&str> = HashSet::new();
        if let Some(c) = change
            .get("request")
            .and_then(|q| q.get("coordinatorId"))
            .and_then(Value::as_str)
        {
            expected_recips.insert(c);
        }
        for r in revocations {
            if let Some(rec) = r.get("recipientId").and_then(Value::as_str) {
                expected_recips.insert(rec);
            }
        }
        if let Some(src) = change
            .get("request")
            .and_then(|q| q.get("authorizationSource"))
            .and_then(|a| a.get("conversationId"))
            .and_then(Value::as_str)
        {
            expected_recips.remove(src);
        }
        let notifs = change
            .get("notifications")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let actual_recips: HashSet<&str> = notifs
            .iter()
            .filter_map(|n| n.get("recipientId").and_then(Value::as_str))
            .collect();
        if notifs.len() != expected_recips.len() || actual_recips != expected_recips {
            return Err(ProjectError::ProjectDispatch(
                "Scope change notification identities differ".into(),
            ));
        }
        for n in notifs {
            if n.get("state").and_then(Value::as_str) == Some("submitted") {
                check_identifier(n.get("messageId").unwrap_or(&Value::Null), max_id_len)?;
            }
        }
    }
    Ok(())
}

pub fn sc_record_outcome(
    mut change: Value,
    collection: &str,
    identity: &str,
    outcome: &Value,
    terminal_statuses: &HashSet<String>,
    max_id_len: usize,
) -> ProjectResult<Value> {
    if collection == "revocations" {
        let revocations = change
            .get_mut("revocations")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| {
                ProjectError::ProjectDispatch("Scope change cancellation target not found".into())
            })?;
        let row = revocations
            .iter_mut()
            .find(|r| r.get("assignmentId").and_then(Value::as_str) == Some(identity))
            .ok_or_else(|| {
                ProjectError::ProjectDispatch("Scope change cancellation target not found".into())
            })?;
        sc_check_cancellation(
            row.get("execution").unwrap_or(&Value::Null),
            outcome,
            terminal_statuses,
        )?;
        let rank = |s: &str| match s {
            "pending" | "failed" => 0,
            "signaled" => 1,
            "unbound" | "terminal" => 2,
            _ => -1,
        };
        let new_state = outcome.get("state").and_then(Value::as_str).unwrap_or("");
        let old_state = row
            .get("cancellation")
            .and_then(|c| c.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if rank(new_state) >= rank(old_state) {
            row["cancellation"] = outcome.clone();
        }
        return Ok(change);
    }
    if collection == "notifications" {
        if outcome.get("state").and_then(Value::as_str) == Some("submitted") {
            check_identifier(outcome.get("messageId").unwrap_or(&Value::Null), max_id_len)?;
        }
        let notifs = change
            .get_mut("notifications")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| {
                ProjectError::ProjectDispatch("Scope change notification target not found".into())
            })?;
        let row = notifs
            .iter_mut()
            .find(|r| r.get("recipientId").and_then(Value::as_str) == Some(identity))
            .ok_or_else(|| {
                ProjectError::ProjectDispatch("Scope change notification target not found".into())
            })?;
        if outcome.get("recipientId").and_then(Value::as_str) != Some(identity) {
            return Err(ProjectError::ProjectDispatch(
                "Scope change notification target not found".into(),
            ));
        }
        if row.get("state").and_then(Value::as_str) != Some("submitted") {
            if let (Some(dst), Some(src)) = (row.as_object_mut(), outcome.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            }
        } else if outcome.get("state").and_then(Value::as_str) == Some("submitted")
            && row.get("messageId") != outcome.get("messageId")
        {
            return Err(ProjectError::ProjectDispatch(
                "Scope change original message is immutable".into(),
            ));
        }
        return Ok(change);
    }
    Err(ProjectError::ProjectDispatch(
        "Unknown scope change receipt collection".into(),
    ))
}

// ═══════════════════════════════════════════════════════════════════
//  Request Budget (`request_budget`)
// ═══════════════════════════════════════════════════════════════════

pub fn budget_row<'a>(value: &'a Value, identity: &str) -> ProjectResult<&'a Value> {
    value
        .get("requestBudgets")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|r| r.get("id").and_then(Value::as_str) == Some(identity))
        })
        .ok_or_else(|| ProjectError::Permission("Original request account is unavailable".into()))
}

pub fn budget_validate_policy(value: &Value, request: &Value) -> ProjectResult<Value> {
    let delegation = request.get("delegation").unwrap_or(&Value::Null);
    let identity = delegation
        .get("policy")
        .and_then(|p| p.get("requestBudgetId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if identity.is_empty() {
        return Ok(Value::Null);
    }
    let row = budget_row(value, identity)?;
    let accounts = row
        .get("accounts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let has_account = accounts.iter().any(|acc| {
        acc.get("attemptId") == delegation.get("attemptId")
            && acc.get("taskId") == delegation.get("taskId")
            && acc.get("turnId") == delegation.get("turnId")
    });
    if request.get("authorizationSource") != row.get("authorizationSource")
        || request.get("coordinatorId") != row.get("coordinatorId")
        || !has_account
    {
        return Err(ProjectError::Permission(
            "Worker policy differs from its original request account".into(),
        ));
    }
    Ok(row.clone())
}

pub fn budget_account_identity(binding_revision: &Value, source: &Value) -> String {
    let serialized = canonical_py_default_json(&json!([binding_revision, source]));
    sha256_hex(serialized.as_bytes())
}

pub fn budget_usage(
    source: &Value,
    assignments: &[Value],
    identity: &str,
    attempt_statuses: &HashMap<String, Value>,
) -> Value {
    let (mut tokens, mut requests, mut complete) = acct_holder_consumption(source);
    let mut tools: i64 = source
        .get("accounts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|a| a.get("toolCalls").and_then(Value::as_i64))
                .sum()
        })
        .unwrap_or(0);
    let mut active = 0i64;
    for row in assignments {
        let rbid = row
            .get("request")
            .and_then(|r| r.get("delegation"))
            .and_then(|d| d.get("policy"))
            .and_then(|p| p.get("requestBudgetId"))
            .and_then(Value::as_str);
        if rbid != Some(identity) {
            continue;
        }
        let (amount, count, known) = acct_holder_consumption(row);
        tokens += amount;
        requests += count;
        let row_tools = if let Some(cnt) = row
            .get("toolReservations")
            .and_then(|tr| tr.get("count"))
            .and_then(Value::as_i64)
        {
            cnt
        } else {
            let ta_len = row
                .get("toolAttempts")
                .and_then(Value::as_array)
                .map(|a| a.len() as i64)
                .unwrap_or(0);
            let folded = row
                .get("settledToolUsage")
                .and_then(|s| s.get("calls"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            ta_len + folded
        };
        tools += row_tools;
        complete = complete && known;

        let terminal = if let Some(exec_aid) = row
            .get("execution")
            .and_then(|e| e.get("attemptId"))
            .and_then(Value::as_str)
        {
            attempt_statuses.get(exec_aid).is_some_and(|att| {
                att.get("attemptId").and_then(Value::as_str) == Some(exec_aid)
                    && matches!(
                        att.get("status").and_then(Value::as_str),
                        Some("completed" | "failed" | "interrupted" | "truncated" | "superseded")
                    )
            })
        } else {
            false
        };
        let revoked = row
            .get("grant")
            .and_then(|g| g.get("revoked"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mode = row
            .get("request")
            .and_then(|r| r.get("profile"))
            .and_then(|p| p.get("mode"))
            .and_then(Value::as_str);
        if !terminal && !revoked && mode != Some("coordinator") {
            active += 1;
        }
    }
    json!({
        "tokens": tokens,
        "modelRequests": requests,
        "toolCalls": tools,
        "usageComplete": complete,
        "activeWorkers": active,
    })
}

pub fn budget_request_view(source: &Value, usage_val: &Value) -> Value {
    let mut view = json!({
        "id": source.get("id").cloned().unwrap_or(Value::Null),
        "sourceConversationId": source.get("coordinatorId").cloned().unwrap_or(Value::Null),
        "sourceTurnId": source
            .get("authorizationSource")
            .and_then(|s| s.get("turnId"))
            .cloned()
            .unwrap_or(Value::Null),
        "createdAt": source.get("createdAt").cloned().unwrap_or(Value::Null),
        "usage": usage_val,
    });
    if let Some(pd) = source.get("pendingDecision") {
        if !pd.is_null() && pd.as_object().is_none_or(|m| !m.is_empty()) {
            view["pendingDecision"] = pd.clone();
        }
    }
    view
}

// ═══════════════════════════════════════════════════════════════════
//  Publication (`publication`)
// ═══════════════════════════════════════════════════════════════════

const UNSETTLED_RECOVERY: &str =
    "The completed attempt never settled this delivery. Follow the Worker up \
     (control_conversation action=follow_up) or regenerate its Turn, so a new attempt reopens \
     the delivery in the same checkout, or delegate a carry assignment.";

pub fn pub_fingerprint(row: &Value) -> String {
    let fields = json!([
        row.get("id").cloned().unwrap_or(Value::Null),
        row.get("state").cloned().unwrap_or(Value::Null),
        row.get("managed").cloned().unwrap_or(Value::Null),
        row.get("checkpoint_sha").cloned().unwrap_or(Value::Null),
        row.get("workspace_path").cloned().unwrap_or(Value::Null),
        row.get("origin").cloned().unwrap_or(Value::Null),
    ]);
    // Python uses json.dumps(..., sort_keys=True, separators=(',', ':'), default=str) with default ensure_ascii=True
    // Wait: canonical_compact_json uses ensure_ascii=False; let's just hash canonical_compact_json consistently
    // since _fingerprint is an internal in-process equality token (never persisted!).
    sha256_hex(canonical_compact_json(&fields).as_bytes())
}

pub fn pub_require_publishable(workspace: &Value, executor_task_id: &str) -> ProjectResult<()> {
    let receipt = workspace
        .get("origin")
        .and_then(|o| o.get("delivery"))
        .and_then(Value::as_object);
    let state = receipt
        .and_then(|r| r.get("state"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("absent");
    let reason = receipt
        .and_then(|r| r.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let described = if reason.is_empty() {
        state.to_owned()
    } else {
        format!("{state} ({reason})")
    };
    if let Some(r) = receipt {
        if !r.is_empty() {
            if let Some(gen) = r.get("executorTaskId").and_then(Value::as_str) {
                if !gen.is_empty() && gen != executor_task_id {
                    return Err(ProjectError::PublicationRefused {
                        reason: format!(
                            "the delivery is {described} for attempt {gen}, not for the completed attempt {executor_task_id}"
                        ),
                        recovery: UNSETTLED_RECOVERY.into(),
                    });
                }
            }
        }
    }
    let outcome = receipt
        .and_then(|r| r.get("taskOutcome"))
        .and_then(Value::as_str);
    if outcome != Some("completed") {
        if state == "working" {
            return Err(ProjectError::PublicationRefused {
                reason: "the delivery has not settled the completed result yet (working)".into(),
                recovery: "Retry once poll on its assignment_id reports its checkpoint.".into(),
            });
        }
        return Err(ProjectError::PublicationRefused {
            reason: format!(
                "the delivery is {described}: it records an attempt that did not complete"
            ),
            recovery: UNSETTLED_RECOVERY.into(),
        });
    }
    let retry_cond = receipt
        .and_then(|r| r.get("retry"))
        .and_then(|rt| rt.get("condition"))
        .and_then(Value::as_str);
    let publishable = matches!(state, "pending" | "blocked" | "delivered")
        || (state == "failed" && retry_cond == Some("validation_inputs_changed"));
    if !publishable {
        return Err(ProjectError::PublicationRefused {
            reason: format!("the delivery is {described}"),
            recovery: "Report the delivery failure; this checkpoint cannot publish.".into(),
        });
    }
    Ok(())
}

pub fn pub_uncommitted_delivery(acknowledgement: &Value) -> (String, String) {
    let Some(ack) = acknowledgement.as_object() else {
        return (
            "pending".to_owned(),
            "delivered_uncommitted: published to the working tree; its commit is pending"
                .to_owned(),
        );
    };
    if ack.is_empty() {
        return (
            "pending".to_owned(),
            "delivered_uncommitted: published to the working tree; its commit is pending"
                .to_owned(),
        );
    }
    let detail = ack
        .get("reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if ack.contains_key("schema") {
                "a whole-workspace checkpoint does not commit one delta"
            } else {
                ""
            }
        });
    let status = ack
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let suffix = if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    };
    (
        "blocked".to_owned(),
        format!(
            "delivered_uncommitted: published to the working tree but never committed ({status}{suffix}); its delta must be committed on the branch"
        ),
    )
}

pub fn pub_final_assignment_cause(assignment: &Value) -> String {
    if assignment
        .get("grant")
        .and_then(|g| g.get("revoked"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return "cancelled".to_owned();
    }
    match assignment
        .get("review")
        .and_then(|r| r.get("decision"))
        .and_then(Value::as_str)
    {
        Some("reject") => "rejected".to_owned(),
        Some("rework") => "reworked".to_owned(),
        _ => String::new(),
    }
}

pub fn pub_held_conflict(
    task_id: &str,
    status: &str,
    checkpoint: &str,
    receipt: &Value,
) -> Option<Value> {
    let retry = receipt.get("retry")?.as_object()?;
    let paths: Vec<String> = retry
        .get("conflictPaths")
        .and_then(Value::as_array)?
        .iter()
        .map(|v| match v.as_str() {
            Some(s) => s.to_owned(),
            None => v.to_string(),
        })
        .collect();
    if status != "blocked"
        || retry.get("condition").and_then(Value::as_str) != Some("conflict_inputs_changed")
        || paths.is_empty()
    {
        return None;
    }
    let count = retry
        .get("conflictPathCount")
        .and_then(Value::as_i64)
        .filter(|&c| c > 0)
        .unwrap_or(paths.len() as i64) as usize;
    let extra = if count > paths.len() {
        format!(" and {} more", count - paths.len())
    } else {
        String::new()
    };
    let listed = format!("{}{extra}", paths.join(", "));
    let rework = format!(
        "Resolve held delivery {task_id}: its checkpoint {checkpoint} conflicts with the \
         shared branch at {listed}. In your worktree on the current shared branch, merge \
         commit {checkpoint}, resolve each conflicted file keeping both sides' intent \
         (regenerate generated outputs from the merged sources, never hand-merge them), \
         rerun the checks covering those files, commit and save a checkpoint. Once your \
         work lands, the held delivery settles as delivered by itself."
    );
    let canonical_sha: String = retry
        .get("sourceSha")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(256)
        .collect();
    let rework_trunc: String = rework.chars().take(8192).collect();
    Some(json!({
        "paths": paths.into_iter().take(64).collect::<Vec<_>>(),
        "pathCount": count,
        "canonicalSha": canonical_sha,
        "rework": rework_trunc,
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn pub_project_delivery_view(
    task_id: &str,
    row: &Value,
    receipt: &Value,
    assignment: &Value,
    diagnostic: bool,
    canonical_delivered: bool,
    clear_auth_hold: bool,
) -> Value {
    let origin = row.get("origin").unwrap_or(&Value::Null);
    let mut status = receipt
        .get("state")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_owned();
    let mut reason = receipt
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    if status == "delivered" {
        if !canonical_delivered {
            let (st, rs) =
                pub_uncommitted_delivery(origin.get("deliveryCheckpoint").unwrap_or(&Value::Null));
            status = st;
            reason = rs;
        }
    } else if status == "blocked" && reason == "project_publication_check_unavailable" {
        status = "pending".to_owned();
    } else if clear_auth_hold {
        status = "pending".to_owned();
        reason.clear();
    } else if matches!(status.as_str(), "blocked" | "failed" | "preserved") {
        let cause = pub_final_assignment_cause(assignment);
        if !cause.is_empty() {
            reason = format!(
                "project_publication_closed: assignment {cause}; the {status} receipt is final"
            );
            status = "closed".to_owned();
        }
    }

    let checkpoint_str = if diagnostic {
        match receipt.get("checkpointSha").and_then(Value::as_str) {
            Some(s) if s.chars().count() <= 256 => s.to_owned(),
            _ => String::new(),
        }
    } else {
        receipt
            .get("checkpointSha")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                row.get("checkpoint_sha")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("")
            .chars()
            .take(256)
            .collect()
    };
    let target_sha: String = receipt
        .get("targetSha")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(256)
        .collect();
    let status_trunc: String = status.chars().take(64).collect();
    let reason_trunc: String = reason.chars().take(1024).collect();
    let mut view = json!({
        "taskId": task_id,
        "status": status_trunc,
        "reason": reason_trunc,
        "checkpointSha": checkpoint_str,
        "targetSha": target_sha,
    });
    if let Some(conflict) = pub_held_conflict(task_id, &status_trunc, &checkpoint_str, receipt) {
        view["conflict"] = conflict;
    }
    view
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_uuidv5_url_matches_rfc() {
        // Known python uuid.uuid5(uuid.NAMESPACE_URL, 'https://example.com')
        assert_eq!(
            uuidv5_url("https://example.com"),
            "4fd35a71-71ef-5a55-a9d9-aa75c889a6d0"
        );
    }

    #[test]
    fn test_pub_require_publishable() {
        let ws = json!({
            "origin": {
                "delivery": {
                    "state": "pending",
                    "taskOutcome": "completed",
                    "executorTaskId": "t-1",
                }
            }
        });
        pub_require_publishable(&ws, "t-1").expect("matching completed delivery is publishable");
        let err = pub_require_publishable(&ws, "t-2")
            .expect_err("mismatched executor task id must be refused");
        assert!(
            matches!(
                err,
                ProjectError::PublicationRefused { ref reason, .. }
                    if reason.contains("t-1") && reason.contains("t-2")
            ),
            "unexpected error: {err:?}"
        );
    }
}
