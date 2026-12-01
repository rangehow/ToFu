// The node reports the checkout's product version (the Home compares it with
// its own to flag an outdated node), embeds the wire contracts it speaks, and
// embeds the tray's strings from the shared bilingual UI strings contract
// (contracts/desktop_ui_strings_v1.json, `desktop.*` keys, en + zh).
const STRINGS_SOURCE: &str = "../../contracts/desktop_ui_strings_v1.json";

fn main() {
    for path in [
        "../../VERSION",
        "../../contracts/desktop_node_v1.schema.json",
        "../../contracts/desktop_bridge_v3.schema.json",
        "../../contracts/device_routing_v1.schema.json",
        STRINGS_SOURCE,
        "../../contracts/paper_build_v1.schema.json",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    let version = std::fs::read_to_string("../../VERSION").unwrap_or_default();
    println!("cargo:rustc-env=TOFU_PRODUCT_VERSION={}", version.trim());

    let source =
        std::fs::read_to_string(STRINGS_SOURCE).expect("contracts/desktop_ui_strings_v1.json");
    let entries = strings_table(&source);
    assert!(
        entries.iter().any(|(key, _, _)| key == "desktop.tray.quit"),
        "no desktop.tray.* strings parsed from {STRINGS_SOURCE}"
    );
    let mut out = String::from("pub static STRINGS: &[(&str, &str, &str)] = &[\n");
    for (key, en, zh) in &entries {
        out.push_str(&format!("    ({key:?}, {en:?}, {zh:?}),\n"));
    }
    out.push_str("];\n");
    let dest = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("tray_strings.rs");
    std::fs::write(dest, out).expect("write tray_strings.rs");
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
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn expect(&mut self, expected: u8) {
        self.skip_ws();
        let got = self.bytes.get(self.pos).copied();
        assert_eq!(
            got,
            Some(expected),
            "expected '{}' at byte {} in {STRINGS_SOURCE}",
            expected as char,
            self.pos
        );
        self.pos += 1;
    }

    fn parse_hex4(&mut self) -> u16 {
        let end = self.pos + 4;
        let hex = std::str::from_utf8(self.bytes.get(self.pos..end).expect("truncated \\u escape"))
            .expect("invalid utf8 in \\u escape");
        self.pos = end;
        u16::from_str_radix(hex, 16).expect("invalid hex in \\u escape")
    }

    fn parse_string(&mut self) -> String {
        self.expect(b'"');
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return out;
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos).expect("unterminated escape");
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
                        let code = self.parse_hex4();
                        if (0xD800..=0xDBFF).contains(&code) {
                            assert_eq!(self.bytes.get(self.pos..self.pos + 2), Some(&b"\\u"[..]));
                            self.pos += 2;
                            let low = self.parse_hex4();
                            assert!((0xDC00..=0xDFFF).contains(&low), "invalid surrogate pair");
                            let cp =
                                0x10000 + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            out.push(char::from_u32(cp).expect("invalid codepoint"));
                        } else {
                            out.push(char::from_u32(code as u32).expect("invalid codepoint"));
                        }
                    }
                    other => panic!("unsupported JSON escape \\{}", other as char),
                }
                continue;
            }
            let ch = std::str::from_utf8(&self.bytes[self.pos..])
                .expect("valid UTF-8")
                .chars()
                .next()
                .expect("char");
            out.push(ch);
            self.pos += ch.len_utf8();
        }
        panic!("unterminated JSON string in {STRINGS_SOURCE}");
    }

    fn skip_value(&mut self) {
        match self.peek().expect("unexpected EOF") {
            b'"' => {
                let _ = self.parse_string();
            }
            b'{' => {
                self.expect(b'{');
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return;
                }
                loop {
                    let _ = self.parse_string();
                    self.expect(b':');
                    self.skip_value();
                    if self.peek() == Some(b',') {
                        self.pos += 1;
                    } else {
                        self.expect(b'}');
                        return;
                    }
                }
            }
            b'[' => {
                self.expect(b'[');
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return;
                }
                loop {
                    self.skip_value();
                    if self.peek() == Some(b',') {
                        self.pos += 1;
                    } else {
                        self.expect(b']');
                        return;
                    }
                }
            }
            _ => {
                while let Some(&b) = self.bytes.get(self.pos) {
                    if matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                        break;
                    }
                    self.pos += 1;
                }
            }
        }
    }

    fn parse_strings_object(&mut self) -> Vec<(String, String, String)> {
        self.expect(b'{');
        let mut entries = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return entries;
        }
        loop {
            let key = self.parse_string();
            self.expect(b':');
            self.expect(b'{');
            let (mut en, mut zh) = (String::new(), String::new());
            if self.peek() != Some(b'}') {
                loop {
                    let lang = self.parse_string();
                    self.expect(b':');
                    let value = self.parse_string();
                    match lang.as_str() {
                        "en" => en = value,
                        "zh" => zh = value,
                        _ => {}
                    }
                    if self.peek() == Some(b',') {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
            }
            self.expect(b'}');
            if key.starts_with("desktop.") {
                entries.push((key, en, zh));
            }
            if self.peek() == Some(b',') {
                self.pos += 1;
            } else {
                self.expect(b'}');
                return entries;
            }
        }
    }
}

fn strings_table(source: &str) -> Vec<(String, String, String)> {
    let mut parser = JsonParser::new(source);
    parser.expect(b'{');
    let mut entries = None;
    if parser.peek() != Some(b'}') {
        loop {
            let field = parser.parse_string();
            parser.expect(b':');
            if field == "strings" {
                entries = Some(parser.parse_strings_object());
            } else {
                parser.skip_value();
            }
            if parser.peek() == Some(b',') {
                parser.pos += 1;
            } else {
                break;
            }
        }
    }
    parser.expect(b'}');
    entries.expect("missing 'strings' object in desktop_ui_strings_v1.json")
}
