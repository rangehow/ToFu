//! Bind the native manager executable to its source generation and generate
//! compile-time validated launch settings from `contracts/resource_policy_v1.json`.
#[allow(dead_code)]
#[path = "src/source_identity.rs"]
mod source_identity;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

#[derive(Debug)]
#[allow(dead_code)]
enum JsonVal {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(BTreeMap<String, JsonVal>),
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<JsonVal, String> {
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => self.parse_string().map(JsonVal::Str),
            Some(b't') => self.parse_literal(b"true", JsonVal::Bool(true)),
            Some(b'f') => self.parse_literal(b"false", JsonVal::Bool(false)),
            Some(b'n') => self.parse_literal(b"null", JsonVal::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            other => Err(format!("unexpected byte {other:?} at offset {}", self.pos)),
        }
    }

    fn parse_literal(&mut self, lit: &[u8], val: JsonVal) -> Result<JsonVal, String> {
        self.skip_ws();
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("invalid literal at offset {}", self.pos))
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.skip_ws();
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err(format!("expected '\"' at offset {}", self.pos));
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = *self
                        .bytes
                        .get(self.pos)
                        .ok_or_else(|| "unterminated escape".to_owned())?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = std::str::from_utf8(
                                self.bytes
                                    .get(self.pos..self.pos + 4)
                                    .ok_or_else(|| "truncated unicode escape".to_owned())?,
                            )
                            .map_err(|e| e.to_string())?;
                            self.pos += 4;
                            let code = u32::from_str_radix(hex, 16).map_err(|e| e.to_string())?;
                            let ch = char::from_u32(code)
                                .ok_or_else(|| format!("invalid unicode scalar U+{code:04X}"))?;
                            out.push(ch);
                        }
                        other => return Err(format!("invalid escape \\{}", other as char)),
                    }
                }
                _ => {
                    let start = self.pos - 1;
                    while self.pos < self.bytes.len()
                        && self.bytes[self.pos] != b'"'
                        && self.bytes[self.pos] != b'\\'
                    {
                        self.pos += 1;
                    }
                    let slice = std::str::from_utf8(&self.bytes[start..self.pos])
                        .map_err(|e| e.to_string())?;
                    out.push_str(slice);
                }
            }
        }
        Err("unterminated string".to_owned())
    }

    fn parse_number(&mut self) -> Result<JsonVal, String> {
        self.skip_ws();
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        while self.bytes.get(self.pos).is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        let mut is_float = false;
        if self.bytes.get(self.pos) == Some(&b'.') {
            is_float = true;
            self.pos += 1;
            while self.bytes.get(self.pos).is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while self.bytes.get(self.pos).is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|e| e.to_string())?;
        if is_float {
            text.parse::<f64>()
                .map(JsonVal::Float)
                .map_err(|e| e.to_string())
        } else {
            text.parse::<i64>()
                .map(JsonVal::Int)
                .map_err(|e| e.to_string())
        }
    }

    fn parse_array(&mut self) -> Result<JsonVal, String> {
        self.skip_ws();
        self.pos += 1; // '['
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonVal::Arr(items));
        }
        loop {
            items.push(self.parse_value()?);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Arr(items));
                }
                other => {
                    return Err(format!(
                        "expected ',' or ']' at offset {}, got {other:?}",
                        self.pos
                    ))
                }
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsonVal, String> {
        self.skip_ws();
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonVal::Obj(map));
        }
        loop {
            let key = self.parse_string()?;
            if self.peek() != Some(b':') {
                return Err(format!("expected ':' at offset {}", self.pos));
            }
            self.pos += 1;
            let value = self.parse_value()?;
            map.insert(key, value);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Obj(map));
                }
                other => {
                    return Err(format!(
                        "expected ',' or '}}' at offset {}, got {other:?}",
                        self.pos
                    ))
                }
            }
        }
    }
}

fn generate_resource_policy(workspace_root: &Path) {
    let contract_path = workspace_root.join("contracts/resource_policy_v1.json");
    println!("cargo:rerun-if-changed={}", contract_path.display());
    let raw =
        std::fs::read_to_string(&contract_path).expect("read contracts/resource_policy_v1.json");
    let mut parser = JsonParser::new(&raw);
    let root_val = parser
        .parse_value()
        .expect("contracts/resource_policy_v1.json must be valid JSON");
    let JsonVal::Obj(root_obj) = root_val else {
        panic!("contracts/resource_policy_v1.json root must be a JSON object");
    };
    let Some(JsonVal::Obj(settings)) = root_obj.get("launch_settings") else {
        panic!("contracts/resource_policy_v1.json must define launch_settings object");
    };
    let mut code = String::from(
        "// @generated by packages/tofu-manager/build.rs from contracts/resource_policy_v1.json\n\
         const GENERATED_LAUNCH_SETTINGS: &[(&str, ResourceClass, Option<(i64, i64)>)] = &[\n",
    );
    for (name, spec_val) in settings {
        let JsonVal::Obj(spec) = spec_val else {
            panic!("launch setting {name:?} must be an object");
        };
        let Some(JsonVal::Str(class_str)) = spec.get("class") else {
            panic!("launch setting {name:?} must declare string class");
        };
        let class_expr = match class_str.as_str() {
            "unlimited" => "ResourceClass::Unlimited",
            "fixed" => "ResourceClass::Fixed",
            "retention" => "ResourceClass::Retention",
            other => panic!("unexpected launch setting class {other:?} for {name}"),
        };
        let defaults_expr = if class_str == "unlimited" {
            "None".to_owned()
        } else {
            let Some(JsonVal::Obj(defaults)) = spec.get("defaults") else {
                panic!("non-unlimited setting {name:?} must declare defaults object");
            };
            let Some(JsonVal::Int(personal)) = defaults.get("personal") else {
                panic!("personal default for {name:?} must be an integer");
            };
            let Some(JsonVal::Int(distributed)) = defaults.get("distributed") else {
                panic!("distributed default for {name:?} must be an integer");
            };
            format!("Some(({personal}_i64, {distributed}_i64))")
        };
        let _ = writeln!(code, "    ({name:?}, {class_expr}, {defaults_expr}),");
    }
    code.push_str("];\n");
    let out_dir = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    std::fs::write(out_dir.join("generated_resource_policy.rs"), code)
        .expect("write generated_resource_policy.rs");
}

fn main() {
    let crate_root = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let root = crate_root
        .parent()
        .and_then(std::path::Path::parent)
        .expect("workspace root");
    generate_resource_policy(root);
    let paths = source_identity::inputs(root).expect("enumerate manager source inputs");
    for path in &paths {
        println!("cargo:rerun-if-changed={}", root.join(path).display());
    }
    println!(
        "cargo:rerun-if-changed={}",
        crate_root.join("src").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        crate_root.join("src/manager").display()
    );
    let source =
        source_identity::fingerprint(root, &paths).expect("fingerprint manager source inputs");
    println!("cargo:rustc-env=TOFU_MANAGER_SOURCE_FINGERPRINT={source}");
}
