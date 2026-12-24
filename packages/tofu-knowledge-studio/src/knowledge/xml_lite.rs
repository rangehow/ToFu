//! Lightweight, iterative, pure-Rust XML DOM parser for ODF (`content.xml`)
//! and EPUB (`container.xml`, OPF package) documents.
//!
//! Strictly iterative (no recursion) so arbitrarily deep or 33+ MiB XML documents
//! parse and release in O(n) time without using the call stack for nesting.

use encoding_rs::Encoding;

#[derive(Debug, Clone)]
pub enum XmlNode {
    Element(XmlElement),
    Text(String),
}

#[derive(Debug, Clone)]
pub struct XmlElement {
    pub local_name: String,
    pub raw_name: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<XmlNode>,
}

impl Drop for XmlElement {
    fn drop(&mut self) {
        let mut pending = std::mem::take(&mut self.children);
        while let Some(node) = pending.pop() {
            if let XmlNode::Element(mut child) = node {
                // Empty the child before its own destructor runs.
                pending.append(&mut child.children);
            }
        }
    }
}

impl XmlElement {
    pub fn attr(&self, local_name: &str) -> &str {
        for (k, v) in &self.attrs {
            if k == local_name {
                return v.as_str();
            }
        }
        ""
    }

    /// Collect all descendant text iteratively in document order (matching `Element.itertext()`).
    pub fn itertext(&self) -> String {
        let mut out = String::new();
        let mut stack: Vec<&XmlNode> = self.children.iter().rev().collect();
        while let Some(node) = stack.pop() {
            match node {
                XmlNode::Text(t) => out.push_str(t),
                XmlNode::Element(el) => {
                    for child in el.children.iter().rev() {
                        stack.push(child);
                    }
                }
            }
        }
        out
    }

    /// Iterate all elements in document order (including `self`) iteratively.
    pub fn iter_elements(&self) -> Vec<&XmlElement> {
        let mut out = Vec::new();
        let mut stack = vec![self];
        while let Some(el) = stack.pop() {
            out.push(el);
            for child in el.children.iter().rev() {
                if let XmlNode::Element(child_el) = child {
                    stack.push(child_el);
                }
            }
        }
        out
    }
}

fn local_part(name: &str) -> String {
    match name.rsplit_once(':') {
        Some((_, local)) => local.to_owned(),
        None => name.to_owned(),
    }
}

/// Decode XML bytes respecting BOM and `<?xml ... encoding="..."?>` declaration.
pub fn decode_xml_bytes(raw: &[u8]) -> Result<String, String> {
    if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return std::str::from_utf8(&raw[3..])
            .map(ToOwned::to_owned)
            .map_err(|e| format!("invalid UTF-8 XML: {e}"));
    }
    if raw.starts_with(&[0xFF, 0xFE]) {
        let (cow, _, had_errors) = encoding_rs::UTF_16LE.decode(&raw[2..]);
        if had_errors {
            return Err("invalid UTF-16LE XML".into());
        }
        return Ok(cow.into_owned());
    }
    if raw.starts_with(&[0xFE, 0xFF]) {
        let (cow, _, had_errors) = encoding_rs::UTF_16BE.decode(&raw[2..]);
        if had_errors {
            return Err("invalid UTF-16BE XML".into());
        }
        return Ok(cow.into_owned());
    }

    // Check ASCII XML declaration for explicit encoding.
    let head_len = raw.len().min(256);
    let head = String::from_utf8_lossy(&raw[..head_len]);
    if let Some(decl_end) = head.find("?>") {
        let decl = &head[..decl_end];
        if decl.trim_start().starts_with("<?xml") {
            if let Some(enc_pos) = decl.to_ascii_lowercase().find("encoding") {
                let rest = decl[enc_pos + 8..].trim_start();
                if let Some(after_eq) = rest.strip_prefix('=') {
                    let after_eq = after_eq.trim_start();
                    let quote = after_eq.chars().next();
                    if let Some(q @ ('"' | '\'')) = quote {
                        if let Some(end_q) = after_eq[1..].find(q) {
                            let enc_name = after_eq[1..1 + end_q].trim();
                            if !enc_name.eq_ignore_ascii_case("utf-8")
                                && !enc_name.eq_ignore_ascii_case("utf8")
                            {
                                if let Some(enc) = Encoding::for_label(enc_name.as_bytes()) {
                                    let (cow, _, _) = enc.decode(raw);
                                    return Ok(cow.into_owned());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    std::str::from_utf8(raw)
        .map(ToOwned::to_owned)
        .map_err(|e| format!("invalid UTF-8 XML: {e}"))
}

pub fn decode_xml_entities(input: &str) -> Result<String, String> {
    if !input.contains('&') {
        return Ok(input.to_owned());
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            let semi = input[i + 1..].find(';');
            let Some(rel_semi) = semi else {
                return Err("unterminated XML entity reference".into());
            };
            let entity = &input[i + 1..i + 1 + rel_semi];
            match entity {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    let cp = u32::from_str_radix(&entity[2..], 16)
                        .map_err(|_| format!("invalid hex XML entity &{entity};"))?;
                    let ch = char::from_u32(cp)
                        .ok_or_else(|| format!("invalid Unicode codepoint in &{entity};"))?;
                    out.push(ch);
                }
                _ if entity.starts_with('#') => {
                    let cp = entity[1..]
                        .parse::<u32>()
                        .map_err(|_| format!("invalid decimal XML entity &{entity};"))?;
                    let ch = char::from_u32(cp)
                        .ok_or_else(|| format!("invalid Unicode codepoint in &{entity};"))?;
                    out.push(ch);
                }
                _ => {
                    // Unknown named entity: preserve or fail; XML 1.0 forbids undefined entities.
                    return Err(format!("undefined XML entity &{entity};"));
                }
            }
            i += rel_semi + 2;
        } else {
            let next_amp = input[i..].find('&').map_or(bytes.len(), |p| i + p);
            out.push_str(&input[i..next_amp]);
            i = next_amp;
        }
    }
    Ok(out)
}

fn is_xml_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

fn is_name_delim(b: u8) -> bool {
    is_xml_space(b) || matches!(b, b'/' | b'>' | b'=' | b'<' | b'"' | b'\'')
}

/// Parse XML bytes into a root `XmlElement`.
pub fn parse_xml_bytes(raw: &[u8]) -> Result<XmlElement, String> {
    let text = decode_xml_bytes(raw)?;
    parse_xml_str(&text)
}

/// Parse an XML string into a root `XmlElement`.
pub fn parse_xml_str(src: &str) -> Result<XmlElement, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut stack: Vec<XmlElement> = Vec::new();
    let mut root: Option<XmlElement> = None;

    while pos < len {
        if bytes[pos] == b'<' {
            if pos + 1 >= len {
                return Err("unexpected EOF after '<'".into());
            }
            // Comment <!-- ... -->
            if src[pos..].starts_with("<!--") {
                let end = src[pos + 4..]
                    .find("-->")
                    .ok_or_else(|| "unterminated XML comment".to_string())?;
                pos += 4 + end + 3;
                continue;
            }
            // CDATA <![CDATA[ ... ]]>
            if src[pos..].starts_with("<![CDATA[") {
                let end = src[pos + 9..]
                    .find("]]>")
                    .ok_or_else(|| "unterminated CDATA section".to_string())?;
                let cdata = &src[pos + 9..pos + 9 + end];
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(XmlNode::Text(cdata.to_owned()));
                }
                pos += 9 + end + 3;
                continue;
            }
            // Processing instruction <? ... ?>
            if bytes[pos + 1] == b'?' {
                let end = src[pos + 2..]
                    .find("?>")
                    .ok_or_else(|| "unterminated processing instruction".to_string())?;
                pos += 2 + end + 2;
                continue;
            }
            // DOCTYPE / declaration <! ... >
            if bytes[pos + 1] == b'!' {
                pos += 2;
                let mut depth = 1usize;
                let mut in_quote: Option<u8> = None;
                while pos < len && depth > 0 {
                    let b = bytes[pos];
                    if let Some(q) = in_quote {
                        if b == q {
                            in_quote = None;
                        }
                    } else if b == b'"' || b == b'\'' {
                        in_quote = Some(b);
                    } else if b == b'<' {
                        depth += 1;
                    } else if b == b'>' {
                        depth -= 1;
                    }
                    pos += 1;
                }
                if depth != 0 {
                    return Err("unterminated XML declaration".into());
                }
                continue;
            }
            // Closing tag </name>
            if bytes[pos + 1] == b'/' {
                pos += 2;
                let name_start = pos;
                while pos < len && !is_name_delim(bytes[pos]) {
                    pos += 1;
                }
                let close_name = &src[name_start..pos];
                while pos < len && is_xml_space(bytes[pos]) {
                    pos += 1;
                }
                if pos >= len || bytes[pos] != b'>' {
                    return Err(format!("malformed closing tag </{close_name}"));
                }
                pos += 1;
                let elem = stack
                    .pop()
                    .ok_or_else(|| format!("unexpected closing tag </{close_name}>"))?;
                if elem.raw_name != close_name {
                    return Err(format!(
                        "mismatched tag: expected </{}>, got </{close_name}>",
                        elem.raw_name
                    ));
                }
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(XmlNode::Element(elem));
                } else if root.is_none() {
                    root = Some(elem);
                } else {
                    return Err("multiple root elements in XML".into());
                }
                continue;
            }
            // Opening / self-closing tag <name attrs...>
            pos += 1;
            let name_start = pos;
            while pos < len && !is_name_delim(bytes[pos]) {
                pos += 1;
            }
            let raw_name = &src[name_start..pos];
            if raw_name.is_empty() {
                return Err("empty XML element name".into());
            }
            let mut attrs = Vec::new();
            let mut self_closing = false;
            loop {
                while pos < len && is_xml_space(bytes[pos]) {
                    pos += 1;
                }
                if pos >= len {
                    return Err(format!("unterminated start tag <{raw_name}>"));
                }
                if bytes[pos] == b'>' {
                    pos += 1;
                    break;
                }
                if bytes[pos] == b'/' {
                    if pos + 1 < len && bytes[pos + 1] == b'>' {
                        self_closing = true;
                        pos += 2;
                        break;
                    }
                    return Err(format!("unexpected '/' in tag <{raw_name}>"));
                }
                let attr_start = pos;
                while pos < len && !is_name_delim(bytes[pos]) {
                    pos += 1;
                }
                let attr_raw = &src[attr_start..pos];
                if attr_raw.is_empty() {
                    return Err(format!("invalid attribute in tag <{raw_name}>"));
                }
                while pos < len && is_xml_space(bytes[pos]) {
                    pos += 1;
                }
                if pos >= len || bytes[pos] != b'=' {
                    return Err(format!("expected '=' after attribute {attr_raw}"));
                }
                pos += 1;
                while pos < len && is_xml_space(bytes[pos]) {
                    pos += 1;
                }
                if pos >= len || (bytes[pos] != b'"' && bytes[pos] != b'\'') {
                    return Err(format!("expected quoted attribute value for {attr_raw}"));
                }
                let quote = bytes[pos];
                pos += 1;
                let val_start = pos;
                while pos < len && bytes[pos] != quote {
                    pos += 1;
                }
                if pos >= len {
                    return Err(format!("unterminated attribute value for {attr_raw}"));
                }
                let val_decoded = decode_xml_entities(&src[val_start..pos])?;
                pos += 1;
                attrs.push((local_part(attr_raw), val_decoded));
            }

            let elem = XmlElement {
                local_name: local_part(raw_name),
                raw_name: raw_name.to_owned(),
                attrs,
                children: Vec::new(),
            };
            if self_closing {
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(XmlNode::Element(elem));
                } else if root.is_none() {
                    root = Some(elem);
                } else {
                    return Err("multiple root elements in XML".into());
                }
            } else {
                stack.push(elem);
            }
        } else {
            // Text run up to next '<'
            let start = pos;
            let next_lt = memchr::memchr(b'<', &bytes[pos..]).map_or(len, |rel| pos + rel);
            pos = next_lt;
            let slice = &src[start..pos];
            if let Some(parent) = stack.last_mut() {
                if !slice.is_empty() {
                    let decoded = decode_xml_entities(slice)?;
                    parent.children.push(XmlNode::Text(decoded));
                }
            } else if slice.bytes().any(|b| !is_xml_space(b)) {
                return Err("unexpected character data outside root element".into());
            }
        }
    }

    if !stack.is_empty() {
        return Err(format!(
            "unclosed XML element <{}>",
            stack.last().map_or("", |e| e.raw_name.as_str())
        ));
    }
    root.ok_or_else(|| "empty XML document".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_deeply_nested_documents_on_a_small_thread_stack() {
        let depth = 16_384;
        let document = format!("{}text{}", "<span>".repeat(depth), "</span>".repeat(depth));
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(move || {
                let root = parse_xml_str(&document).unwrap();
                assert_eq!(root.itertext(), "text");
                drop(root);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn test_parse_odf_xml_and_entities() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <office:document-content xmlns:office="urn:o" xmlns:text="urn:t">
            <office:body><office:text>
                <text:h>Runbook &amp; Notes</text:h>
                <text:p>Failover &#x2192; Hangzhou</text:p>
            </office:text></office:body>
        </office:document-content>"#;
        let root = parse_xml_str(xml).unwrap();
        assert_eq!(root.local_name, "document-content");
        let elems = root.iter_elements();
        let h = elems.iter().find(|e| e.local_name == "h").unwrap();
        assert_eq!(h.itertext(), "Runbook & Notes");
        let p = elems.iter().find(|e| e.local_name == "p").unwrap();
        assert_eq!(p.itertext(), "Failover → Hangzhou");
    }

    #[test]
    fn test_mismatched_tag_rejected() {
        let err = parse_xml_str("<Uniquecontent>broken</uniquecontent>").unwrap_err();
        assert!(err.contains("mismatched tag"));
    }
}
