//! Renderer for `contracts/tofusql_catalog_v1.json` (cross-checked against
//! `contracts/tofudb_ir_v1.json`). Mirrors `scripts/gen_tofusql_catalog.py`.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{json, Value};

use crate::json;

pub const CONTRACT: &str = "contracts/tofusql_catalog_v1.json";
pub const IR_CONTRACT: &str = "contracts/tofudb_ir_v1.json";
pub const RUST_OUTPUT: &str = "packages/tofu-db/src/generated_tofusql_catalog.rs";

const RESERVED_COLUMN_NAMES: &[&str] = &["version", "updated_at_ms", "body"];

fn expected_ceilings() -> Value {
    json!({
        "maximumQueryTextBytes": 16384,
        "maximumEntityReadsPerStatement": 1000,
        "maximumResultRows": 2000,
        "maximumResponseBytes": 8388608,
        "maximumBodyHydrationBytes": 67108864,
        "maximumStatementMilliseconds": 30000,
    })
}

fn expected_key_encodings() -> Value {
    json!({
        "text": "u16 big-endian byte length followed by UTF-8 bytes; equality pushdown only because encoding order is length-major",
        "restText": "remaining raw UTF-8 bytes; must be the final key part; equality and range pushdown because encoding order equals BINARY collation",
        "orderedBinary": "remaining raw key bytes that must not decode as one logical value (opaque, usually a tag, text prefix, or fixed-width big-endian integer); must be the final key part; equality pushdown only, and values are addressable through the tofusql_key() table function as a lowercase hex string",
    })
}

fn expected_value_columns() -> Value {
    json!([
        {
            "name": "version",
            "type": "INTEGER",
            "source": "document envelope version",
        },
        {
            "name": "updated_at_ms",
            "type": "INTEGER",
            "source": "document envelope update timestamp in milliseconds",
        },
        {
            "name": "body",
            "type": "TEXT",
            "source": "raw stored entity value decoded as JSON when it decodes and null otherwise; versioned document envelopes hydrate their document JSON through the bounded path charged against maximumBodyHydrationBytes",
        },
    ])
}

fn is_valid_identity_path(path: &str) -> bool {
    let Some(field) = path.strip_prefix("$.") else {
        return false;
    };
    let mut chars = field.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn constant_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 8);
    for ch in name.chars() {
        if ch.is_uppercase() && !out.is_empty() {
            out.push('_');
        }
        out.extend(ch.to_uppercase());
    }
    out
}

fn rust_variant(encoding: &str) -> Result<&'static str, String> {
    match encoding {
        "text" => Ok("Text"),
        "restText" => Ok("RestText"),
        "orderedBinary" => Ok("OrderedBinary"),
        other => Err(format!("unknown key encoding {other:?}")),
    }
}

fn ir_namespaces(ir_text: &str) -> Result<HashSet<String>, String> {
    let doc: Value =
        serde_json::from_str(ir_text).map_err(|error| format!("{IR_CONTRACT}: {error}"))?;
    let obj = json::object(&doc, IR_CONTRACT)?;
    if obj.get("format").and_then(Value::as_str) != Some("tofu.database-ir.v1") {
        return Err("tofudb_ir_v1.json has an unexpected format".into());
    }
    let mut namespaces = HashSet::new();
    if let Some(tables) = obj.get("logicalTables").and_then(Value::as_array) {
        for table in tables {
            if let Some(tmap) = table.as_object() {
                for (field, value) in tmap {
                    if field.ends_with("Namespace") {
                        if let Some(s) = value.as_str() {
                            namespaces.insert(s.to_string());
                        }
                    }
                }
            }
        }
    }
    if namespaces.is_empty() {
        return Err("tofudb_ir_v1.json declares no physical namespaces".into());
    }
    Ok(namespaces)
}

pub fn load(catalog_text: &str, ir_text: &str) -> Result<Value, String> {
    let doc: Value =
        serde_json::from_str(catalog_text).map_err(|error| format!("{CONTRACT}: {error}"))?;
    validate_document(&doc, ir_text)?;
    Ok(doc)
}

pub fn validate_document(doc: &Value, ir_text: &str) -> Result<(), String> {
    let obj = json::object(doc, CONTRACT)?;
    if obj.get("format").and_then(Value::as_str) != Some("tofu.tofusql-catalog.v1") {
        return Err("tofusql_catalog_v1.json has an unexpected format".into());
    }
    match obj.get("catalogVersion") {
        Some(v) if v.as_i64().is_some_and(|n| n >= 1) => {}
        _ => return Err("tofusql catalog needs a positive integer catalogVersion".into()),
    }
    if obj.get("statementCeilings") != Some(&expected_ceilings()) {
        return Err("tofusql statement ceilings contract is incomplete".into());
    }
    let expected_enc = expected_key_encodings();
    if obj.get("keyEncodings") != Some(&expected_enc) {
        return Err("tofusql key-encoding contract is incomplete".into());
    }
    let enc_keys = expected_enc.as_object().expect("object");
    let codec = obj.get("valueCodec").and_then(Value::as_object);
    let codec_ok = codec.is_some_and(|c| {
        c.get("name").and_then(Value::as_str) == Some("value")
            && c.get("columns") == Some(&expected_value_columns())
    });
    if !codec_ok {
        return Err("tofusql value codec contract is incomplete".into());
    }
    let tables = match obj.get("tables").and_then(Value::as_array) {
        Some(list) if !list.is_empty() => list,
        _ => return Err("tofusql catalog needs at least one table".into()),
    };
    let mut table_names: Vec<String> = Vec::with_capacity(tables.len());
    for table in tables {
        let tname = table
            .as_object()
            .and_then(|t| t.get("table"))
            .and_then(Value::as_str)
            .ok_or_else(|| "tofusql table must have a string table name".to_string())?;
        table_names.push(tname.to_string());
    }
    let mut sorted_names = table_names.clone();
    sorted_names.sort();
    let unique_names: HashSet<&String> = table_names.iter().collect();
    if table_names != sorted_names || table_names.len() != unique_names.len() {
        return Err("tofusql tables must be sorted and unique".into());
    }

    let namespaces = ir_namespaces(ir_text)?;
    let mut by_name: HashMap<String, &serde_json::Map<String, Value>> = HashMap::new();
    for table in tables {
        let tmap = json::object(table, "tofusql table")?;
        let tname = json::string(json::field(tmap, "table", "tofusql table")?, "table")?;
        let namespace = tmap.get("namespace").and_then(Value::as_str);
        if !namespace.is_some_and(|ns| namespaces.contains(ns)) {
            return Err(format!(
                "tofusql table {tname} references namespace {namespace:?} that the IR contract does not declare"
            ));
        }
        let key_parts = match tmap.get("keyParts").and_then(Value::as_array) {
            Some(parts) if !parts.is_empty() => parts,
            _ => return Err(format!("tofusql table {tname} needs key parts")),
        };
        let mut part_names: Vec<&str> = Vec::with_capacity(key_parts.len());
        let mut part_set: HashSet<&str> = HashSet::new();
        for part in key_parts {
            let pmap = json::object(part, "keyPart")?;
            let pname = pmap.get("name").and_then(Value::as_str).unwrap_or("");
            if pname.is_empty() || !part_set.insert(pname) {
                return Err(format!(
                    "tofusql table {tname} key parts must be named and unique"
                ));
            }
            part_names.push(pname);
        }
        for (index, part) in key_parts.iter().enumerate() {
            let pmap = part.as_object().expect("validated");
            let pname = pmap.get("name").and_then(Value::as_str).unwrap_or("");
            let encoding = pmap.get("encoding").and_then(Value::as_str).unwrap_or("");
            if !enc_keys.contains_key(encoding) {
                return Err(format!(
                    "tofusql table {tname} key part {pname} has an unknown encoding"
                ));
            }
            if matches!(encoding, "restText" | "orderedBinary") && index + 1 != key_parts.len() {
                return Err(format!(
                    "tofusql table {tname} trailing key part {pname} with encoding {encoding} must be the final key part"
                ));
            }
        }
        let identity_columns = match tmap.get("identityColumns") {
            None => Vec::new(),
            Some(Value::Array(cols)) => cols.clone(),
            Some(_) => {
                return Err(format!(
                    "tofusql table {tname} identityColumns must be a list"
                ))
            }
        };
        let mut id_set: HashSet<String> = HashSet::new();
        for col in &identity_columns {
            let cmap = json::object(col, "identity column")?;
            let cname = cmap.get("name").and_then(Value::as_str).unwrap_or("");
            if cname.is_empty() || !id_set.insert(cname.to_string()) {
                return Err(format!(
                    "tofusql table {tname} identity columns must be named and unique"
                ));
            }
        }
        for col in &identity_columns {
            let cmap = col.as_object().expect("validated");
            let cname = cmap.get("name").and_then(Value::as_str).expect("validated");
            if part_names.contains(&cname) || RESERVED_COLUMN_NAMES.contains(&cname) {
                return Err(format!(
                    "tofusql table {tname} identity column {cname:?} collides with a key-part or value column"
                ));
            }
            let path = cmap.get("path").and_then(Value::as_str);
            if !path.is_some_and(is_valid_identity_path) {
                return Err(format!(
                    "tofusql table {tname} identity column {cname:?} needs a single-field JSON path of the form $.field"
                ));
            }
            let keys: BTreeSet<&str> = cmap.keys().map(String::as_str).collect();
            let expected_keys: BTreeSet<&str> = ["name", "path"].into_iter().collect();
            if keys != expected_keys {
                return Err(format!(
                    "tofusql table {tname} identity column {cname:?} has unknown fields"
                ));
            }
        }
        by_name.insert(tname.to_string(), tmap);
    }

    let edges = match obj.get("joinEdges") {
        None => Vec::new(),
        Some(Value::Array(list)) => list.clone(),
        Some(_) => return Err("tofusql joinEdges must be a list".into()),
    };
    let mut seen_edges: HashSet<((String, String), (String, String))> = HashSet::new();
    let mut canonical: Vec<((String, String), (String, String))> = Vec::with_capacity(edges.len());
    for edge in &edges {
        let emap = json::object(edge, "join edge")?;
        let keys: BTreeSet<&str> = emap.keys().map(String::as_str).collect();
        let expected_keys: BTreeSet<&str> = ["left", "right"].into_iter().collect();
        if keys != expected_keys {
            return Err("tofusql join edge needs exactly left and right endpoints".into());
        }
        let mut endpoints: Vec<(String, String)> = Vec::with_capacity(2);
        for side in ["left", "right"] {
            let ep = json::object(emap.get(side).expect("checked"), "join endpoint")?;
            let ep_keys: BTreeSet<&str> = ep.keys().map(String::as_str).collect();
            let expected_ep_keys: BTreeSet<&str> = ["table", "column"].into_iter().collect();
            if ep_keys != expected_ep_keys {
                return Err("tofusql join edge endpoint needs exactly table and column".into());
            }
            let etable = json::string(ep.get("table").expect("checked"), "endpoint table")?;
            let ecol = json::string(ep.get("column").expect("checked"), "endpoint column")?;
            let Some(tmap) = by_name.get(etable) else {
                return Err(format!(
                    "tofusql join edge references unknown table {etable:?}"
                ));
            };
            let mut cols: HashSet<&str> = tmap["keyParts"]
                .as_array()
                .expect("validated")
                .iter()
                .filter_map(|p| p.get("name").and_then(Value::as_str))
                .collect();
            if let Some(id_cols) = tmap.get("identityColumns").and_then(Value::as_array) {
                for c in id_cols {
                    if let Some(name) = c.get("name").and_then(Value::as_str) {
                        cols.insert(name);
                    }
                }
            }
            if !cols.contains(ecol) {
                return Err(format!(
                    "tofusql join edge column {etable}.{ecol} is not a key part or declared identity column"
                ));
            }
            endpoints.push((etable.to_string(), ecol.to_string()));
        }
        if endpoints[0].0 == endpoints[1].0 {
            return Err("tofusql join edges must connect two distinct tables".into());
        }
        endpoints.sort();
        let pair = (endpoints[0].clone(), endpoints[1].clone());
        if !seen_edges.insert(pair.clone()) {
            return Err(format!("tofusql duplicate join edge {pair:?}"));
        }
        canonical.push(pair);
    }
    let mut sorted_canonical = canonical.clone();
    sorted_canonical.sort();
    if canonical != sorted_canonical {
        return Err("tofusql joinEdges must be sorted by (left, right) endpoint".into());
    }
    Ok(())
}

pub fn render_rust(document: &Value) -> Result<String, String> {
    let obj = json::object(document, CONTRACT)?;
    let catalog_version = json::integer(
        json::field(obj, "catalogVersion", CONTRACT)?,
        "catalogVersion",
    )?;
    let ceilings = json::object(
        json::field(obj, "statementCeilings", CONTRACT)?,
        "statementCeilings",
    )?;
    let mut lines = vec![
        "// Generated by scripts/gen_tofusql_catalog.py; do not edit.".to_string(),
        String::new(),
        format!("pub const TOFUSQL_CATALOG_VERSION: u32 = {catalog_version};"),
    ];
    for (field, value) in ceilings {
        let name = constant_name(field);
        let int_val = json::integer(value, field)?;
        lines.push(format!("pub const TOFUSQL_{name}: usize = {int_val};"));
    }
    lines.extend(
        [
            "",
            "#[derive(Clone, Copy, Debug, Eq, PartialEq)]",
            "pub enum TofuSqlKeyEncoding {",
            "    Text,",
            "    RestText,",
            "    OrderedBinary,",
            "}",
            "",
            "impl TofuSqlKeyEncoding {",
            "    /// Range predicates may only push down when the encoded byte order",
            "    /// matches SQLite BINARY collation for the decoded value.",
            "    pub const fn supports_range_pushdown(self) -> bool {",
            "        matches!(self, TofuSqlKeyEncoding::RestText)",
            "    }",
            "}",
            "",
            "#[derive(Clone, Copy, Debug)]",
            "pub struct TofuSqlKeyPart {",
            "    pub name: &'static str,",
            "    pub encoding: TofuSqlKeyEncoding,",
            "}",
            "",
            "/// A documented single-field JSON path out of the decoded body, surfaced as a",
            "/// nullable TEXT column so joins can correlate identities that live inside",
            "/// documents rather than keys. `path` is the field name (the `$.field`",
            "/// contract path with the prefix stripped).",
            "#[derive(Clone, Copy, Debug)]",
            "pub struct TofuSqlIdentityColumn {",
            "    pub name: &'static str,",
            "    pub path: &'static str,",
            "}",
            "",
            "#[derive(Clone, Copy, Debug)]",
            "pub struct TofuSqlTable {",
            "    pub name: &'static str,",
            "    pub namespace: &'static str,",
            "    pub key_parts: &'static [TofuSqlKeyPart],",
            "    pub identity_columns: &'static [TofuSqlIdentityColumn],",
            "}",
            "",
            "impl TofuSqlTable {",
            "    /// A join-visible column: a key part or a declared identity column.",
            "    pub fn has_join_column(&self, name: &str) -> bool {",
            "        self.key_parts.iter().any(|part| part.name == name)",
            "            || self",
            "                .identity_columns",
            "                .iter()",
            "                .any(|column| column.name == name)",
            "    }",
            "}",
            "",
            "/// A declared identity correlation between two catalog tables. P2 joins may",
            "/// equate exactly these column pairs in their ON clause; both endpoints are",
            "/// key parts or declared identity columns, sorted canonically.",
            "#[derive(Clone, Copy, Debug)]",
            "pub struct TofuSqlJoinEdge {",
            "    pub left_table: &'static str,",
            "    pub left_column: &'static str,",
            "    pub right_table: &'static str,",
            "    pub right_column: &'static str,",
            "}",
            "",
            "pub static TOFUSQL_TABLES: &[TofuSqlTable] = &[",
        ]
        .into_iter()
        .map(String::from),
    );
    let tables = json::array(json::field(obj, "tables", CONTRACT)?, "tables")?;
    for table in tables {
        let tmap = json::object(table, "table")?;
        let tname = json::string(json::field(tmap, "table", "table")?, "table")?;
        let namespace = json::string(json::field(tmap, "namespace", "table")?, "namespace")?;
        lines.push("    TofuSqlTable {".into());
        lines.push(format!("        name: \"{tname}\","));
        lines.push(format!("        namespace: \"{namespace}\","));

        let key_parts = json::array(json::field(tmap, "keyParts", "table")?, "keyParts")?;
        let mut key_rows: Vec<Vec<String>> = Vec::with_capacity(key_parts.len());
        for part in key_parts {
            let pmap = json::object(part, "keyPart")?;
            let pname = json::string(json::field(pmap, "name", "keyPart")?, "name")?;
            let encoding = json::string(json::field(pmap, "encoding", "keyPart")?, "encoding")?;
            key_rows.push(vec![
                format!("name: \"{pname}\","),
                format!("encoding: TofuSqlKeyEncoding::{},", rust_variant(encoding)?),
            ]);
        }
        let mut id_rows: Vec<Vec<String>> = Vec::new();
        if let Some(cols) = tmap.get("identityColumns").and_then(Value::as_array) {
            for col in cols {
                let cmap = json::object(col, "identityColumn")?;
                let cname = json::string(json::field(cmap, "name", "identityColumn")?, "name")?;
                let path = json::string(json::field(cmap, "path", "identityColumn")?, "path")?;
                let stripped = path.strip_prefix("$.").unwrap_or(path);
                id_rows.push(vec![
                    format!("name: \"{cname}\","),
                    format!("path: \"{stripped}\","),
                ]);
            }
        }
        for (field, kind, rows) in [
            ("key_parts", "TofuSqlKeyPart", key_rows),
            ("identity_columns", "TofuSqlIdentityColumn", id_rows),
        ] {
            if rows.is_empty() {
                lines.push(format!("        {field}: &[],"));
            } else if rows.len() == 1 {
                lines.push(format!("        {field}: &[{kind} {{"));
                for val in &rows[0] {
                    lines.push(format!("            {val}"));
                }
                lines.push("        }],".into());
            } else {
                lines.push(format!("        {field}: &["));
                for row in &rows {
                    lines.push(format!("            {kind} {{"));
                    for val in row {
                        lines.push(format!("                {val}"));
                    }
                    lines.push("            },".into());
                }
                lines.push("        ],".into());
            }
        }
        lines.push("    },".into());
    }
    lines.extend(
        [
            "];",
            "",
            "pub fn tofusql_table(name: &str) -> Option<&'static TofuSqlTable> {",
            "    TOFUSQL_TABLES.iter().find(|table| table.name == name)",
            "}",
            "",
            "pub fn tofusql_table_for_namespace(namespace: &str) -> Option<&'static TofuSqlTable> {",
            "    TOFUSQL_TABLES",
            "        .iter()",
            "        .find(|table| table.namespace == namespace)",
            "}",
            "",
            "pub static TOFUSQL_JOIN_EDGES: &[TofuSqlJoinEdge] = &[",
        ]
        .into_iter()
        .map(String::from),
    );
    if let Some(edges) = obj.get("joinEdges").and_then(Value::as_array) {
        for edge in edges {
            let emap = json::object(edge, "joinEdge")?;
            let mut endpoints: Vec<(&str, &str)> = Vec::with_capacity(2);
            for side in ["left", "right"] {
                let ep = json::object(json::field(emap, side, "joinEdge")?, side)?;
                endpoints.push((
                    json::string(json::field(ep, "table", side)?, "table")?,
                    json::string(json::field(ep, "column", side)?, "column")?,
                ));
            }
            endpoints.sort();
            let ((left_table, left_column), (right_table, right_column)) =
                (endpoints[0], endpoints[1]);
            lines.push("    TofuSqlJoinEdge {".into());
            lines.push(format!("        left_table: \"{left_table}\","));
            lines.push(format!("        left_column: \"{left_column}\","));
            lines.push(format!("        right_table: \"{right_table}\","));
            lines.push(format!("        right_column: \"{right_column}\","));
            lines.push("    },".into());
        }
    }
    lines.extend(
        [
            "];",
            "",
            "/// Every declared join edge between one unordered pair of catalog tables.",
            "pub fn tofusql_join_edges_between<'a>(",
            "    table_a: &'a str,",
            "    table_b: &'a str,",
            ") -> impl Iterator<Item = &'static TofuSqlJoinEdge> + use<'a> {",
            "    TOFUSQL_JOIN_EDGES.iter().filter(move |edge| {",
            "        (edge.left_table == table_a && edge.right_table == table_b)",
            "            || (edge.left_table == table_b && edge.right_table == table_a)",
            "    })",
            "}",
            "",
        ]
        .into_iter()
        .map(String::from),
    );
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    fn repo_root() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("repo root")
            .to_path_buf()
    }

    #[test]
    fn renders_committed_tofusql_catalog_byte_for_byte() {
        let root = repo_root();
        let catalog = fs::read_to_string(root.join(CONTRACT)).unwrap();
        let ir = fs::read_to_string(root.join(IR_CONTRACT)).unwrap();
        let loaded = load(&catalog, &ir).unwrap();
        let rendered = render_rust(&loaded).unwrap();
        let committed = fs::read_to_string(root.join(RUST_OUTPUT)).unwrap();
        assert_eq!(rendered, committed);
    }

    #[test]
    fn rejects_unknown_namespace() {
        let root = repo_root();
        let mut catalog: Value =
            serde_json::from_str(&fs::read_to_string(root.join(CONTRACT)).unwrap()).unwrap();
        let ir = fs::read_to_string(root.join(IR_CONTRACT)).unwrap();
        catalog["tables"][0]["namespace"] = Value::String("nonexistent.ns".into());
        let err = validate_document(&catalog, &ir).unwrap_err();
        assert!(err.contains("IR contract does not declare"), "got: {err}");
    }
}
