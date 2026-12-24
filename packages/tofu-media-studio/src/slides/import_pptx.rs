//! Pure-Rust PPTX → PPTD importer & geometry inspector (`packages/tofu-media-studio/src`).
//!
//! Reads OOXML packages directly via `super::ooxml` (bounded ZIP + strict XML,
//! zero `python-pptx` / `lxml`), extracts theme palette/fonts, text boxes with
//! HTML-escaped runs and safe http(s)/mailto links, pictures (written to
//! `out_dir/media/`), native tables, autoshapes, straight connectors, and category charts.

use regex::Regex;
use serde_json::{json, Map, Value};
use std::cell::LazyCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use super::ooxml::{
    atomic_write_bytes, clark, html_escape_no_quote, html_escape_quote, local_name,
    parse_xml_strict, parse_zip_directory, posix_split, read_zip_entry, rels_part_for,
    resolve_rel_target, XmlNode, NS_A, NS_C, NS_P, NS_R, NS_REL, OOXML_FULL_SCALE,
};
use crate::common::{RpcError, RpcResult};

const EMU_PER_PT: f64 = 12700.0;
const MAX_IMPORT_PART_BYTES: u64 = 128 * 1024 * 1024;
const MAX_IMPORT_XML_BYTES: u64 = 16 * 1024 * 1024;

fn safe_link_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)^(?:https?://|mailto:)[^\s<>"]+$"#).expect("valid regex"))
}

pub fn emu_to_pt(emu: f64) -> f64 {
    ((emu / EMU_PER_PT) * 100.0).round() / 100.0
}

fn format_py_float(v: f64) -> String {
    if (v - v.trunc()).abs() < 1e-9 {
        format!("{v:.1}")
    } else {
        // Trim trailing zeros while keeping at least one decimal place
        let s = format!("{v:.2}");
        let trimmed = s.trim_end_matches('0');
        if trimmed.ends_with('.') {
            format!("{trimmed}0")
        } else {
            trimmed.to_string()
        }
    }
}

fn round4(v: f64) -> f64 {
    (v * 10000.0).round() / 10000.0
}

struct PptxPackage {
    archive_bytes: Vec<u8>,
    entries_by_name: HashMap<String, super::ooxml::ZipEntry>,
    ordered_names: Vec<String>,
}

#[derive(Default)]
struct PartRelationships {
    by_id: HashMap<String, (String, bool)>,
    slide_layout: Option<String>,
    slide_master: Option<String>,
}

type MasterBounds = HashMap<String, [f64; 4]>;
type LayoutBounds = HashMap<u32, [f64; 4]>;

impl PptxPackage {
    fn open(path: &str) -> Result<Self, String> {
        let archive_bytes = super::pptx_qa::read_package_bytes(path)
            .map_err(|e| format!("cannot read PPTX {path}: {e}"))?;
        let entries = parse_zip_directory(&archive_bytes)?;
        let mut entries_by_name = HashMap::with_capacity(entries.len());
        let mut ordered_names = Vec::with_capacity(entries.len());
        for entry in entries {
            ordered_names.push(entry.name.clone());
            entries_by_name.insert(entry.name.clone(), entry);
        }
        Ok(Self {
            archive_bytes,
            entries_by_name,
            ordered_names,
        })
    }

    fn read_bytes(&self, part: &str, cap: u64) -> Result<Vec<u8>, String> {
        let entry = self
            .entries_by_name
            .get(part)
            .ok_or_else(|| format!("missing part: {part}"))?;
        read_zip_entry(&self.archive_bytes, entry, cap)
    }

    fn read_xml(&self, part: &str) -> Result<XmlNode, String> {
        let raw = self.read_bytes(part, MAX_IMPORT_XML_BYTES)?;
        parse_xml_strict(&raw)
    }

    fn read_rels(&self, part: &str) -> PartRelationships {
        let rels_name = rels_part_for(part);
        let Ok(doc) = self.read_xml(&rels_name) else {
            return PartRelationships::default();
        };
        let (base_dir, _) = posix_split(part);
        let rel_tag = clark(NS_REL, "Relationship");
        let mut out = PartRelationships::default();
        for rel in doc.findall_direct(&rel_tag) {
            let Some(id) = rel.get_attr("Id") else {
                continue;
            };
            let Some(target) = rel.get_attr("Target") else {
                continue;
            };
            let external = rel.get_attr("TargetMode") == Some("External");
            let resolved = if external {
                target.to_string()
            } else {
                resolve_rel_target(base_dir, target)
            };
            // Layout and master links are implicit: shapes do not carry their r:id.
            if matches!(rel.get_attr("TargetMode"), None | Some("Internal")) {
                match rel.get_attr("Type").and_then(|t| t.strip_prefix(NS_R)) {
                    Some("/slideLayout") => out.slide_layout = Some(resolved.clone()),
                    Some("/slideMaster") => out.slide_master = Some(resolved.clone()),
                    _ => {}
                }
            }
            out.by_id.insert(id.to_string(), (resolved, external));
        }
        out
    }

    fn master_bounds(&self, part: &str) -> MasterBounds {
        let Ok(doc) = self.read_xml(part) else {
            return MasterBounds::new();
        };
        if doc.tag != clark(NS_P, "sldMaster") {
            return MasterBounds::new();
        }
        placeholder_shapes(&doc)
            .filter_map(|(ph, bounds)| Some((ph.get_attr("type")?.to_owned(), bounds?)))
            .collect()
    }

    fn layout_bounds(
        &self,
        part: &str,
        masters: &mut HashMap<String, MasterBounds>,
    ) -> LayoutBounds {
        let Ok(doc) = self.read_xml(part) else {
            return LayoutBounds::new();
        };
        if doc.tag != clark(NS_P, "sldLayout") {
            return LayoutBounds::new();
        }
        let master = LazyCell::new(|| {
            let target = self.read_rels(part).slide_master?;
            Some(
                masters
                    .entry(target)
                    .or_insert_with_key(|p| self.master_bounds(p)),
            )
        });
        // A slide matches its layout by idx. A layout matches the master by
        // placeholder role, even when their indices differ.
        placeholder_shapes(&doc)
            .filter_map(|(ph, bounds)| {
                let idx = placeholder_index(ph)?;
                let bounds = bounds.or_else(|| {
                    let kind = match ph.get_attr("type").unwrap_or("obj") {
                        "ctrTitle" => "title",
                        "obj" | "subTitle" => "body",
                        kind => kind,
                    };
                    master.as_ref()?.get(kind).copied()
                })?;
                (bounds.iter().all(|value| value.is_finite()) && bounds[2] > 0.0 && bounds[3] > 0.0)
                    .then_some((idx, bounds))
            })
            .collect()
    }

    fn slide_parts_and_size(&self, strict_order: bool) -> Result<(Vec<String>, [f64; 2]), String> {
        let pres = self.read_xml("ppt/presentation.xml")?;
        let pres_rels = self.read_rels("ppt/presentation.xml").by_id;
        let sld_sz_tag = clark(NS_P, "sldSz");
        let (cx, cy) = if let Some(sz) = pres.find_direct(&sld_sz_tag) {
            let w = sz
                .get_attr("cx")
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(9144000.0);
            let h = sz
                .get_attr("cy")
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(6858000.0);
            (w, h)
        } else {
            (9144000.0, 6858000.0)
        };
        let sld_id_lst_tag = clark(NS_P, "sldIdLst");
        let sld_id_tag = clark(NS_P, "sldId");
        let r_id_attr = clark(NS_R, "id");
        let mut slides = Vec::new();
        for node in pres.findall_path(&[&sld_id_lst_tag, &sld_id_tag]) {
            let part = node.get_attr(&r_id_attr).and_then(|rid| pres_rels.get(rid));
            match part {
                Some((target, false)) => slides.push(target.clone()),
                _ if strict_order => {
                    return Err("presentation has an unresolved slide relationship".into())
                }
                _ => {}
            }
        }
        Ok((slides, [emu_to_pt(cx), emu_to_pt(cy)]))
    }

    fn extract_theme(&self, size: [f64; 2]) -> Value {
        let mut colors = Map::new();
        let mut fonts = Map::new();
        if let Some(theme_part) = self
            .ordered_names
            .iter()
            .find(|name| name.ends_with("theme1.xml"))
        {
            if let Ok(root) = self.read_xml(theme_part) {
                let clr_scheme_tag = clark(NS_A, "clrScheme");
                let srgb_tag = clark(NS_A, "srgbClr");
                let sys_tag = clark(NS_A, "sysClr");
                if let Some(scheme) = root.find_descendant(&clr_scheme_tag) {
                    for child in &scheme.children {
                        let key = local_name(&child.tag);
                        if let Some(srgb) = child.find_direct(&srgb_tag) {
                            if let Some(v) = srgb.get_attr("val") {
                                colors.insert(key.to_string(), json!(format!("#{v}")));
                            }
                        } else if let Some(sysc) = child.find_direct(&sys_tag) {
                            if let Some(v) = sysc.get_attr("lastClr") {
                                colors.insert(key.to_string(), json!(format!("#{v}")));
                            }
                        }
                    }
                }
                let font_scheme_tag = clark(NS_A, "fontScheme");
                let latin_tag = clark(NS_A, "latin");
                let ea_tag = clark(NS_A, "ea");
                if let Some(fscheme) = root.find_descendant(&font_scheme_tag) {
                    for which in ["majorFont", "minorFont"] {
                        let wtag = clark(NS_A, which);
                        if let Some(node) = fscheme.find_direct(&wtag) {
                            let latin = node
                                .find_direct(&latin_tag)
                                .and_then(|n| n.get_attr("typeface"))
                                .unwrap_or("");
                            let ea = node
                                .find_direct(&ea_tag)
                                .and_then(|n| n.get_attr("typeface"))
                                .unwrap_or("");
                            fonts.insert(which.to_string(), json!({"latin": latin, "ea": ea}));
                        }
                    }
                }
            }
        }
        json!({
            "size": [size[0], size[1]],
            "colors": Value::Object(colors),
            "fonts": Value::Object(fonts),
        })
    }
}

pub fn pptx_geometry(pptx_path: &str) -> RpcResult<Value> {
    let pkg = PptxPackage::open(pptx_path).map_err(RpcError::value_error)?;
    let (slides, size) = pkg
        .slide_parts_and_size(false)
        .map_err(RpcError::value_error)?;
    Ok(json!({
        "pageCount": slides.len(),
        "width": size[0],
        "height": size[1],
    }))
}

fn placeholder_index(ph: &XmlNode) -> Option<u32> {
    ph.get_attr("idx").unwrap_or("0").parse().ok()
}

fn placeholder_shapes(doc: &XmlNode) -> impl Iterator<Item = (&XmlNode, Option<[f64; 4]>)> {
    doc.findall_path(&[
        &clark(NS_P, "cSld"),
        &clark(NS_P, "spTree"),
        &clark(NS_P, "sp"),
    ])
    .into_iter()
    .filter_map(|sp| {
        let ph = sp.find_path(&[
            &clark(NS_P, "nvSpPr"),
            &clark(NS_P, "nvPr"),
            &clark(NS_P, "ph"),
        ])?;
        let xfrm = sp.find_path(&[&clark(NS_P, "spPr"), &clark(NS_A, "xfrm")]);
        Some((ph, xfrm.map(read_xfrm_bounds)))
    })
}

fn read_xfrm_bounds(xfrm: &XmlNode) -> [f64; 4] {
    let off_tag = clark(NS_A, "off");
    let ext_tag = clark(NS_A, "ext");
    let (x, y) = xfrm
        .find_direct(&off_tag)
        .map(|n| {
            (
                n.get_attr("x")
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap_or(0.0),
                n.get_attr("y")
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap_or(0.0),
            )
        })
        .unwrap_or((0.0, 0.0));
    let (cx, cy) = xfrm
        .find_direct(&ext_tag)
        .map(|n| {
            (
                n.get_attr("cx")
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap_or(0.0),
                n.get_attr("cy")
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap_or(0.0),
            )
        })
        .unwrap_or((0.0, 0.0));
    [emu_to_pt(x), emu_to_pt(y), emu_to_pt(cx), emu_to_pt(cy)]
}

// Keep the mapping to slide EMUs until the leaf. Child coordinates can be
// much smaller than one point, and nested groups can scale each axis differently.
#[derive(Clone, Copy)]
struct GroupTransform {
    x: f64,
    y: f64,
    sx: f64,
    sy: f64,
}

impl GroupTransform {
    const SLIDE: Self = Self {
        x: 0.0,
        y: 0.0,
        sx: 1.0,
        sy: 1.0,
    };

    fn axis_aligned(xfrm: &XmlNode) -> bool {
        matches!(xfrm.get_attr("rot"), None | Some("0"))
            && ["flipH", "flipV"]
                .iter()
                .all(|attr| matches!(xfrm.get_attr(attr), None | Some("0" | "false")))
    }

    fn rect(xfrm: &XmlNode, off: &str, ext: &str) -> Option<[f64; 4]> {
        let origin = xfrm.find_direct(&clark(NS_A, off))?;
        let size = xfrm.find_direct(&clark(NS_A, ext))?;
        Some([
            origin.get_attr("x")?.parse::<i64>().ok()? as f64,
            origin.get_attr("y")?.parse::<i64>().ok()? as f64,
            size.get_attr("cx")?.parse::<u64>().ok()? as f64,
            size.get_attr("cy")?.parse::<u64>().ok()? as f64,
        ])
    }

    fn project(self, xfrm: &XmlNode) -> Option<[f64; 4]> {
        let [x, y, w, h] = Self::rect(xfrm, "off", "ext")?;
        let bounds = [
            self.x + x * self.sx,
            self.y + y * self.sy,
            w * self.sx,
            h * self.sy,
        ];
        bounds.iter().all(|v| v.is_finite()).then_some(bounds)
    }

    fn nested(self, group: &XmlNode) -> Option<Self> {
        let xfrm = group.find_path(&[&clark(NS_P, "grpSpPr"), &clark(NS_A, "xfrm")])?;
        if !Self::axis_aligned(xfrm) {
            return None;
        }
        let [x, y, w, h] = self.project(xfrm)?;
        let [cx, cy, cw, ch] = Self::rect(xfrm, "chOff", "chExt")?;
        if w == 0.0 || h == 0.0 || cw == 0.0 || ch == 0.0 {
            return None;
        }
        // Map chOff to off and chOff + chExt to off + ext.
        let (sx, sy) = (w / cw, h / ch);
        let (x, y) = (x - cx * sx, y - cy * sy);
        (x.is_finite() && y.is_finite() && sx > 0.0 && sy > 0.0).then_some(Self { x, y, sx, sy })
    }

    fn member_bounds(self, xfrm: &XmlNode) -> Option<[f64; 4]> {
        if !Self::axis_aligned(xfrm) {
            return None;
        }
        let bounds = self.project(xfrm)?.map(emu_to_pt);
        (bounds[2] > 0.0 && bounds[3] > 0.0).then_some(bounds)
    }
}

fn solid_srgb(parent: &XmlNode) -> Option<&XmlNode> {
    parent.find_path(&[&clark(NS_A, "solidFill"), &clark(NS_A, "srgbClr")])
}

fn solid_srgb_hex(parent: &XmlNode) -> String {
    solid_srgb(parent)
        .and_then(|color| color.get_attr("val"))
        .map(|rgb| format!("#{rgb}"))
        .unwrap_or_default()
}

fn slide_background_color(slide: &XmlNode) -> Option<String> {
    let properties = slide.find_path(&[
        &clark(NS_P, "cSld"),
        &clark(NS_P, "bg"),
        &clark(NS_P, "bgPr"),
    ])?;
    explicit_srgb_color(properties)
}

fn explicit_srgb_color(properties: &XmlNode) -> Option<String> {
    let color = solid_srgb(properties)?;
    let rgb = color.get_attr("val")?;
    // These colors go directly into preview CSS or SVG attributes.
    if rgb.len() != 6 || !rgb.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match color.children.as_slice() {
        [] => Some(format!("#{rgb}")),
        [alpha] if alpha.tag == clark(NS_A, "alpha") => {
            let value = alpha.get_attr("val")?.parse::<i64>().ok()?;
            if !(0..=OOXML_FULL_SCALE).contains(&value) {
                return None;
            }
            let byte = (value * 255 + OOXML_FULL_SCALE / 2) / OOXML_FULL_SCALE;
            Some(format!("#{rgb}{byte:02X}"))
        }
        _ => None,
    }
}

fn parse_align(algn: Option<&str>) -> &'static str {
    match algn {
        Some("l") => "left",
        Some("ctr") => "center",
        Some("r") => "right",
        Some("just") | Some("justLow") | Some("dist") => "justify",
        _ => "",
    }
}

fn parse_v_anchor(anchor: &str) -> Option<&'static str> {
    match anchor {
        "t" => Some("top"),
        "ctr" => Some("middle"),
        "b" => Some("bottom"),
        _ => None,
    }
}

struct ParsedRun {
    text: String,
    size_pt: Option<f64>,
    color_hex: String,
    bold: bool,
    italic: bool,
    link: String,
    font_family: String,
}

struct ParsedParagraph {
    align: &'static str,
    runs: Vec<ParsedRun>,
}

fn parse_paragraphs(
    tx_body: &XmlNode,
    rels: &HashMap<String, (String, bool)>,
) -> Vec<ParsedParagraph> {
    let p_tag = clark(NS_A, "p");
    let ppr_tag = clark(NS_A, "pPr");
    let r_tag = clark(NS_A, "r");
    let br_tag = clark(NS_A, "br");
    let fld_tag = clark(NS_A, "fld");
    let rpr_tag = clark(NS_A, "rPr");
    let t_tag = clark(NS_A, "t");
    let hlink_tag = clark(NS_A, "hlinkClick");
    let latin_tag = clark(NS_A, "latin");
    let ea_tag = clark(NS_A, "ea");
    let r_id_attr = clark(NS_R, "id");

    let mut out = Vec::new();
    for p in tx_body.findall_direct(&p_tag) {
        let align = p
            .find_direct(&ppr_tag)
            .and_then(|pr| pr.get_attr("algn"))
            .map(|a| parse_align(Some(a)))
            .unwrap_or("");
        let mut runs = Vec::new();
        for child in &p.children {
            if child.tag == r_tag || child.tag == fld_tag {
                let text = child
                    .find_direct(&t_tag)
                    .map(|t| t.text.clone())
                    .unwrap_or_default();
                if text.is_empty() {
                    continue;
                }
                let rpr = child.find_direct(&rpr_tag);
                let size_pt = rpr
                    .and_then(|pr| pr.get_attr("sz"))
                    .and_then(|s| s.parse::<f64>().ok())
                    .map(|hundredths| ((hundredths / 100.0) * 100.0).round() / 100.0);
                let bold = rpr
                    .and_then(|pr| pr.get_attr("b"))
                    .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
                let italic = rpr
                    .and_then(|pr| pr.get_attr("i"))
                    .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
                let color_hex = rpr.map(solid_srgb_hex).unwrap_or_default();
                let font_family = rpr
                    .and_then(|pr| {
                        pr.find_direct(&latin_tag)
                            .and_then(|n| n.get_attr("typeface"))
                            .filter(|s| !s.is_empty())
                            .or_else(|| {
                                pr.find_direct(&ea_tag)
                                    .and_then(|n| n.get_attr("typeface"))
                                    .filter(|s| !s.is_empty())
                            })
                    })
                    .unwrap_or("")
                    .to_string();
                let link = rpr
                    .and_then(|pr| pr.find_direct(&hlink_tag))
                    .and_then(|hl| hl.get_attr(&r_id_attr))
                    .and_then(|rid| rels.get(rid))
                    .map(|(target, _)| target.trim())
                    .filter(|addr| safe_link_re().is_match(addr))
                    .unwrap_or("")
                    .to_string();
                runs.push(ParsedRun {
                    text,
                    size_pt,
                    color_hex,
                    bold,
                    italic,
                    link,
                    font_family,
                });
            } else if child.tag == br_tag {
                runs.push(ParsedRun {
                    text: "\n".to_string(),
                    size_pt: None,
                    color_hex: String::new(),
                    bold: false,
                    italic: false,
                    link: String::new(),
                    font_family: String::new(),
                });
            }
        }
        out.push(ParsedParagraph { align, runs });
    }
    out
}

fn paragraphs_html(paragraphs: &[ParsedParagraph], inherited_align: Option<&str>) -> Vec<String> {
    let mut paras = Vec::new();
    for p in paragraphs {
        let mut runs_html = Vec::new();
        for r in &p.runs {
            if r.text.is_empty() {
                continue;
            }
            let mut style_bits = Vec::new();
            if let Some(sz) = r.size_pt {
                if sz > 0.0 {
                    style_bits.push(format!("font-size:{}px", format_py_float(sz)));
                }
            }
            if super::pptd::hex_re().is_match(&r.color_hex) {
                style_bits.push(format!("color:{}", r.color_hex));
            }
            let mut text = html_escape_no_quote(&r.text).replace('\n', "<br/>");
            if !style_bits.is_empty() {
                text = format!(r#"<span style="{}">{}</span>"#, style_bits.join(";"), text);
            }
            if r.bold {
                text = format!("<strong>{text}</strong>");
            }
            if r.italic {
                text = format!("<em>{text}</em>");
            }
            if !r.link.is_empty() {
                text = format!(r#"<a href="{}">{}</a>"#, html_escape_quote(&r.link), text);
            }
            runs_html.push(text);
        }
        let style = if !p.align.is_empty() && Some(p.align) != inherited_align {
            format!(r#" style="text-align:{}""#, p.align)
        } else {
            String::new()
        };
        paras.push(format!("<p{}>{}</p>", style, runs_html.join("")));
    }
    paras
}

fn plain_text_from_paragraphs(paragraphs: &[ParsedParagraph]) -> String {
    let mut parts = Vec::with_capacity(paragraphs.len());
    for p in paragraphs {
        let mut line = String::new();
        for r in &p.runs {
            line.push_str(&r.text);
        }
        parts.push(line);
    }
    parts.join("\n")
}

fn max_run_size(paragraphs: &[ParsedParagraph]) -> f64 {
    let mut best = 0.0f64;
    for p in paragraphs {
        for r in &p.runs {
            if let Some(sz) = r.size_pt {
                if sz > best {
                    best = sz;
                }
            }
        }
    }
    best
}

fn text_element_from_sp(
    sp: &XmlNode,
    name: &str,
    bounds: [f64; 4],
    rels: &HashMap<String, (String, bool)>,
) -> Option<Value> {
    let tx_body = sp.find_direct(&clark(NS_P, "txBody"))?;
    let paragraphs = parse_paragraphs(tx_body, rels);
    // Shapes often have an empty text body. Only keep blank paragraphs alongside content.
    if paragraphs.iter().all(|p| p.runs.is_empty()) {
        return None;
    }
    // A uniform inline alignment would override later edits to the text box.
    // Keep mixed alignments on their paragraphs, with left as the default.
    let halign = paragraphs
        .first()
        .map(|p| p.align)
        .filter(|&align| !align.is_empty() && paragraphs.iter().all(|p| p.align == align));
    let paras = paragraphs_html(&paragraphs, halign);
    let fs = max_run_size(&paragraphs);
    let mut fam = String::new();
    'outer: for p in &paragraphs {
        for r in &p.runs {
            if !r.font_family.is_empty() {
                fam = r.font_family.clone();
                break 'outer;
            }
        }
    }
    let mut content = Map::new();
    content.insert("text".to_string(), json!(paras.join("\n")));
    let body_pr = tx_body.find_direct(&clark(NS_A, "bodyPr"));
    let valign = body_pr
        .and_then(|pr| pr.get_attr("anchor"))
        .and_then(parse_v_anchor)
        .unwrap_or("top");
    content.insert(
        "align".to_string(),
        json!([halign.unwrap_or("left"), valign]),
    );
    if let Some(pr) = body_pr {
        if let Some(wrap @ ("none" | "square")) = pr.get_attr("wrap") {
            content.insert("wrap".to_string(), json!(wrap == "square"));
        }
        if pr.find_direct(&clark(NS_A, "normAutofit")).is_some() {
            content.insert("fit".to_string(), json!("shrink"));
        } else if pr.find_direct(&clark(NS_A, "spAutoFit")).is_some() {
            content.insert("fit".to_string(), json!("resize"));
        } else if pr.find_direct(&clark(NS_A, "noAutofit")).is_some() {
            content.insert("fit".to_string(), json!("none"));
        }
    }
    if fs > 0.0 {
        content.insert("fontSize".to_string(), json!(fs));
    }
    if !fam.is_empty() {
        content.insert("fontFamily".to_string(), json!(fam));
    }
    Some(json!({
        "elementId": if name.is_empty() { "text" } else { name },
        "elementType": "text",
        "bounds": bounds,
        "content": Value::Object(content),
    }))
}

fn remap_prst_shape(prst: &str) -> &'static str {
    match prst {
        "rect" => "rect",
        "roundRect" => "roundRect",
        "ellipse" => "ellipse",
        "triangle" => "triangle",
        "diamond" => "diamond",
        "chevron" => "chevron",
        "homePlate" => "homePlate",
        "donut" => "donut",
        "star5" => "star5",
        "rightArrow" => "rightArrow",
        "leftArrow" => "leftArrow",
        "upArrow" => "upArrow",
        "downArrow" => "downArrow",
        "heart" => "heart",
        "cloud" => "cloud",
        "lightningBolt" => "lightningBolt",
        _ => "rect",
    }
}

fn shape_element_from_sp(sp: &XmlNode, name: &str, bounds: [f64; 4]) -> Value {
    let sp_pr = sp.find_direct(&clark(NS_P, "spPr"));
    let shape_name = sp_pr
        .and_then(|pr| pr.find_direct(&clark(NS_A, "prstGeom")))
        .and_then(|g| g.get_attr("prst"))
        .map(remap_prst_shape)
        .unwrap_or("rect");
    let mut el = Map::new();
    el.insert(
        "elementId".to_string(),
        json!(if name.is_empty() { "shape" } else { name }),
    );
    el.insert("elementType".to_string(), json!("shape"));
    el.insert("bounds".to_string(), json!(bounds));
    el.insert("shapeName".to_string(), json!(shape_name));
    if let Some(pr) = sp_pr {
        let fill_color = solid_srgb_hex(pr);
        if !fill_color.is_empty() {
            el.insert(
                "fill".to_string(),
                json!({"type": "solid", "color": fill_color}),
            );
        }
        if let Some(ln) = pr.find_direct(&clark(NS_A, "ln")) {
            let line_color = solid_srgb_hex(ln);
            if !line_color.is_empty() {
                let w_emu = ln
                    .get_attr("w")
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(EMU_PER_PT);
                el.insert(
                    "border".to_string(),
                    json!({
                        "style": "solid",
                        "width": emu_to_pt(w_emu),
                        "color": line_color,
                    }),
                );
            }
        }
    }
    Value::Object(el)
}

// A stretch with an empty destination inset fills the frame with exactly
// the source rectangle. Applying "cover" again would crop it a second time.
fn stretched_picture_crop(fill: &XmlNode) -> Option<[f64; 4]> {
    let stretch = fill.find_direct(&clark(NS_A, "stretch"))?;
    let insets = |rect: Option<&XmlNode>| {
        let side = |key| {
            rect.and_then(|r| r.get_attr(key))
                .unwrap_or("0")
                .parse::<u32>()
                .ok()
        };
        Some([side("l")?, side("t")?, side("r")?, side("b")?])
    };
    if insets(stretch.find_direct(&clark(NS_A, "fillRect")))? != [0; 4] {
        return None;
    }
    let crop = insets(fill.find_direct(&clark(NS_A, "srcRect")))?;
    let [l, t, r, b] = crop;
    if i64::from(l) + i64::from(r) >= OOXML_FULL_SCALE
        || i64::from(t) + i64::from(b) >= OOXML_FULL_SCALE
    {
        return None;
    }
    Some(crop.map(|v| f64::from(v) / OOXML_FULL_SCALE as f64))
}

fn picture_element(
    name: &str,
    bounds: [f64; 4],
    media_name: &str,
    fill: Option<&XmlNode>,
) -> Value {
    let crop = fill.and_then(stretched_picture_crop);
    let mut picture = json!({
        "elementId": if name.is_empty() { "image" } else { name },
        "elementType": "image",
        "bounds": bounds,
        "src": format!("media/{media_name}"),
        "fit": {"mode": if crop.is_some() { "fill" } else { "cover" }},
    });
    if let Some([left, top, right, bottom]) = crop.filter(|rect| *rect != [0.0; 4]) {
        picture["crop"] = json!({"left": left, "top": top, "right": right, "bottom": bottom});
    }
    picture
}

fn straight_connector(connector: &XmlNode, name: &str, transform: GroupTransform) -> Option<Value> {
    let props = connector.find_direct(&clark(NS_P, "spPr"))?;
    let geom = props.find_direct(&clark(NS_A, "prstGeom"))?;
    if !matches!(geom.get_attr("prst"), Some("line" | "straightConnector1")) {
        return None;
    }
    let line = props.find_direct(&clark(NS_A, "ln"))?;
    if line.find_direct(&clark(NS_A, "custDash")).is_some() {
        return None;
    }
    let color = explicit_srgb_color(line)?;
    let width = match line.get_attr("w") {
        Some(w) => f64::from(w.parse::<u32>().ok()?) / EMU_PER_PT,
        None => 1.0,
    };
    let line_attr = |tag, attr| {
        line.find_direct(&clark(NS_A, tag))
            .and_then(|n| n.get_attr(attr))
    };
    let style = match line_attr("prstDash", "val") {
        None | Some("solid") => "solid",
        Some("dash" | "sysDash") => "dash",
        Some("dot" | "sysDot") => "dot",
        _ => return None,
    };
    let arrow = |end| match line_attr(end, "type") {
        None | Some("none") => Some(false),
        Some("triangle") => Some(true),
        _ => None,
    };
    let xfrm = props.find_direct(&clark(NS_A, "xfrm"))?;
    if width == 0.0 || !matches!(xfrm.get_attr("rot"), None | Some("0")) {
        return None;
    }
    let [x, y, w, h] = transform.project(xfrm)?.map(|v| v / EMU_PER_PT);
    // A horizontal or vertical connector has one zero extent. Give that axis
    // a stroke-wide viewport centered on the line so SVG and PPTD keep both endpoints.
    let axis = |origin, span, flip| {
        let flipped = match xfrm.get_attr(flip) {
            None | Some("0" | "false") => false,
            Some("1" | "true") => true,
            _ => return None,
        };
        Some(if span == 0.0 {
            let half = width / 2.0;
            (origin - half, width, half, half)
        } else if flipped {
            (origin, span, span, 0.0)
        } else {
            (origin, span, 0.0, span)
        })
    };
    let (x, w, x1, x2) = axis(x, w, "flipH")?;
    let (y, h, y1, y2) = axis(y, h, "flipV")?;
    if x1 == x2 && y1 == y2 {
        return None;
    }
    Some(json!({
        "elementId": name, "elementType": "line",
        "bounds": [x, y, w, h], "viewBox": [w, h],
        "points": format!("{x1},{y1} {x2},{y2}"),
        "border": {"width": width, "style": style, "color": color},
        "arrow": [arrow("headEnd")?, arrow("tailEnd")?],
    }))
}

fn table_element_from_tbl(
    tbl: &XmlNode,
    name: &str,
    bounds: [f64; 4],
    rels: &HashMap<String, (String, bool)>,
) -> Value {
    let grid_tag = clark(NS_A, "tblGrid");
    let col_tag = clark(NS_A, "gridCol");
    let tr_tag = clark(NS_A, "tr");
    let tc_tag = clark(NS_A, "tc");
    let tx_body_tag = clark(NS_A, "txBody");
    let tc_pr_tag = clark(NS_A, "tcPr");

    let widths: Vec<f64> = tbl
        .find_direct(&grid_tag)
        .map(|g| {
            g.findall_direct(&col_tag)
                .into_iter()
                .map(|c| {
                    c.get_attr("w")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(0.0)
                })
                .collect()
        })
        .unwrap_or_default();
    let tr_nodes = tbl.findall_direct(&tr_tag);
    let heights: Vec<f64> = tr_nodes
        .iter()
        .map(|r| {
            r.get_attr("h")
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0)
        })
        .collect();
    let total_w: f64 = widths.iter().sum();
    let total_h: f64 = heights.iter().sum();

    let mut rows = Vec::with_capacity(tr_nodes.len());
    for tr in tr_nodes {
        let mut cells = Vec::new();
        for tc in tr.findall_direct(&tc_tag) {
            let paragraphs = tc
                .find_direct(&tx_body_tag)
                .map(|tb| parse_paragraphs(tb, rels))
                .unwrap_or_default();
            let plain = plain_text_from_paragraphs(&paragraphs);
            let all_runs: Vec<&ParsedRun> = paragraphs
                .iter()
                .flat_map(|p| p.runs.iter())
                .filter(|r| !r.text.is_empty())
                .collect();
            // Plain text uses newlines for paragraph boundaries, so soft breaks need <br/>.
            let needs_markup = all_runs
                .iter()
                .any(|r| !r.link.is_empty() || r.text.contains('\n'));
            let mut cell = Map::new();
            if needs_markup || plain.contains('<') {
                cell.insert(
                    "text".to_string(),
                    json!(paragraphs_html(&paragraphs, None).join("\n")),
                );
            } else {
                cell.insert("text".to_string(), json!(plain));
                if let Some(first) = all_runs.first() {
                    if !first.color_hex.is_empty() && !first.color_hex.starts_with("$theme_") {
                        cell.insert("color".to_string(), json!(first.color_hex));
                    }
                    if first.bold {
                        cell.insert("bold".to_string(), json!(true));
                    }
                }
            }
            let sz = max_run_size(&paragraphs);
            if sz > 0.0 {
                cell.insert("fontSize".to_string(), json!(sz));
            }
            let halign = paragraphs
                .first()
                .map(|p| p.align)
                .filter(|s| !s.is_empty())
                .unwrap_or("left");
            let tc_pr = tc.find_direct(&tc_pr_tag);
            let valign = tc_pr
                .and_then(|pr| pr.get_attr("anchor"))
                .and_then(parse_v_anchor)
                .unwrap_or("middle");
            cell.insert("align".to_string(), json!([halign, valign]));
            if let Some(pr) = tc_pr {
                let fill_color = solid_srgb_hex(pr);
                if !fill_color.is_empty() {
                    cell.insert(
                        "fill".to_string(),
                        json!({"type": "solid", "color": fill_color}),
                    );
                }
            }
            cells.push(Value::Object(cell));
        }
        rows.push(Value::Array(cells));
    }

    let n_cols = widths.len().max(1);
    let n_rows = heights.len().max(1);
    let col_widths: Vec<f64> = if total_w > 0.0 {
        widths.iter().map(|w| round4(w / total_w)).collect()
    } else {
        vec![round4(1.0 / (n_cols as f64)); n_cols]
    };
    let row_heights: Vec<f64> = if total_h > 0.0 {
        heights.iter().map(|h| round4(h / total_h)).collect()
    } else {
        vec![round4(1.0 / (n_rows as f64)); n_rows]
    };

    json!({
        "elementId": if name.is_empty() { "table" } else { name },
        "elementType": "table",
        "bounds": bounds,
        "columnWidths": col_widths,
        "rowHeights": row_heights,
        "rows": rows,
    })
}

fn extract_chart_points(container: &XmlNode) -> Vec<String> {
    let pt_tag = clark(NS_C, "pt");
    let v_tag = clark(NS_C, "v");
    let mut pts = Vec::new();
    container.iter_tag(&pt_tag, &mut pts);
    let mut indexed: Vec<(usize, String)> = Vec::new();
    for (pos, pt) in pts.iter().enumerate() {
        let idx = pt
            .get_attr("idx")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(pos);
        let val = pt
            .find_direct(&v_tag)
            .map(|v| v.text.clone())
            .unwrap_or_default();
        indexed.push((idx, val));
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    indexed.into_iter().map(|(_, v)| v).collect()
}

fn chart_element_from_xml(doc: &XmlNode, name: &str, bounds: [f64; 4]) -> Option<Value> {
    let chart_node = doc.find_direct(&clark(NS_C, "chart"))?;
    let plot_area = chart_node.find_direct(&clark(NS_C, "plotArea"))?;
    let mut chart_type = "";
    let mut plot_node: Option<&XmlNode> = None;
    for child in &plot_area.children {
        let lname = local_name(&child.tag);
        let mapped = match lname {
            "barChart" | "bar3DChart" => {
                let dir = child
                    .find_direct(&clark(NS_C, "barDir"))
                    .and_then(|d| d.get_attr("val"))
                    .unwrap_or("col");
                if dir == "bar" {
                    "bar"
                } else {
                    "column"
                }
            }
            "lineChart" | "line3DChart" => "line",
            "pieChart" | "pie3DChart" => "pie",
            "areaChart" | "area3DChart" => "area",
            "doughnutChart" => "doughnut",
            "radarChart" => "radar",
            _ => "",
        };
        if !mapped.is_empty() {
            chart_type = mapped;
            plot_node = Some(child);
            break;
        }
    }
    let plot = plot_node?;
    let ser_tag = clark(NS_C, "ser");
    let cat_tag = clark(NS_C, "cat");
    let val_tag = clark(NS_C, "val");
    let tx_tag = clark(NS_C, "tx");
    let v_tag = clark(NS_C, "v");

    let ser_nodes = plot.findall_direct(&ser_tag);
    if ser_nodes.is_empty() {
        return None;
    }
    let categories = ser_nodes
        .iter()
        .find_map(|ser| ser.find_direct(&cat_tag).map(extract_chart_points))
        .unwrap_or_default();
    if categories.is_empty() {
        return None;
    }

    let mut series = Vec::new();
    for ser in ser_nodes {
        let sname = ser
            .find_direct(&tx_tag)
            .map(|tx| {
                if let Some(v) = tx.find_direct(&v_tag) {
                    v.text.clone()
                } else {
                    let mut vs = Vec::new();
                    tx.iter_tag(&v_tag, &mut vs);
                    vs.first().map(|v| v.text.clone()).unwrap_or_default()
                }
            })
            .unwrap_or_default();
        let val_node = ser.find_direct(&val_tag)?;
        let raw_vals = extract_chart_points(val_node);
        if raw_vals.len() != categories.len() {
            return None;
        }
        let mut nums = Vec::with_capacity(raw_vals.len());
        for rv in raw_vals {
            let f = rv.trim().parse::<f64>().unwrap_or(0.0);
            nums.push(json!(f));
        }
        series.push(json!({"name": sname, "values": nums}));
    }
    if series.is_empty() {
        return None;
    }
    let has_legend = chart_node.find_direct(&clark(NS_C, "legend")).is_some();
    Some(json!({
        "elementId": if name.is_empty() { "chart" } else { name },
        "elementType": "chart",
        "bounds": bounds,
        "chartType": chart_type,
        "data": {"categories": categories, "series": series},
        "options": {"legend": has_legend},
    }))
}

pub fn import_pptx(
    pptx_path: &str,
    out_dir: &str,
    title: &str,
    slide_numbers: Option<&[usize]>,
) -> RpcResult<Value> {
    import_pptx_into(pptx_path, out_dir, title, slide_numbers, false)
}

/// Import the exact one-based page from the manifest of an uploaded deck.
pub fn import_pptx_preview(pptx_path: &str, out_dir: &str, page_number: usize) -> RpcResult<Value> {
    import_pptx_into(pptx_path, out_dir, "", Some(&[page_number]), true)
}

/// Read a template's complete slide list and theme without extracting its media.
pub fn pptx_template_metadata(pptx_path: &str) -> RpcResult<Value> {
    let pkg = PptxPackage::open(pptx_path).map_err(RpcError::value_error)?;
    let (slides, size) = pkg
        .slide_parts_and_size(true)
        .map_err(RpcError::value_error)?;
    if slides.is_empty() || size.iter().any(|value| !value.is_finite() || *value < 1.0) {
        return Err(RpcError::value_error(
            "presentation has no usable slides or dimensions",
        ));
    }
    let mut visited = HashSet::new();
    let slide_tag = clark(NS_P, "sld");
    for part in &slides {
        if visited.insert(part)
            && pkg.read_xml(part).map_err(RpcError::value_error)?.tag != slide_tag
        {
            return Err(RpcError::value_error("invalid presentation slide root"));
        }
    }
    Ok(json!({
        "source_pages": slides.len(),
        "size": [size[0] as i64, size[1] as i64],
        "theme": pptd_theme(&pkg.extract_theme(size)),
    }))
}

fn import_pptx_into(
    pptx_path: &str,
    out_dir: &str,
    title: &str,
    slide_numbers: Option<&[usize]>,
    preview: bool,
) -> RpcResult<Value> {
    let pkg = PptxPackage::open(pptx_path).map_err(RpcError::value_error)?;
    let (slide_parts, size) = pkg
        .slide_parts_and_size(preview)
        .map_err(RpcError::value_error)?;
    let theme = pkg.extract_theme(size);

    let out_root = Path::new(out_dir);
    let pages_dir = out_root.join("pages");
    let media_dir = out_root.join("media");
    std::fs::create_dir_all(&pages_dir).map_err(|e| RpcError::value_error(e.to_string()))?;
    std::fs::create_dir_all(&media_dir).map_err(|e| RpcError::value_error(e.to_string()))?;

    let wanted: Option<HashSet<usize>> = slide_numbers.map(|nums| nums.iter().copied().collect());

    let c_sld_tag = clark(NS_P, "cSld");
    let sp_tree_tag = clark(NS_P, "spTree");
    let pic_tag = clark(NS_P, "pic");
    let gf_tag = clark(NS_P, "graphicFrame");
    let grp_tag = clark(NS_P, "grpSp");
    let connector_tag = clark(NS_P, "cxnSp");
    let nv_connector_pr = clark(NS_P, "nvCxnSpPr");
    let sp_tag = clark(NS_P, "sp");
    let nv_pic_pr = clark(NS_P, "nvPicPr");
    let nv_gf_pr = clark(NS_P, "nvGraphicFramePr");
    let nv_grp_pr = clark(NS_P, "nvGrpSpPr");
    let nv_sp_pr = clark(NS_P, "nvSpPr");
    let c_nv_pr = clark(NS_P, "cNvPr");
    let c_nv_sp_pr = clark(NS_P, "cNvSpPr");
    let nv_pr = clark(NS_P, "nvPr");
    let p_sp_pr = clark(NS_P, "spPr");
    let p_xfrm = clark(NS_P, "xfrm");
    let a_xfrm = clark(NS_A, "xfrm");
    let cust_geom = clark(NS_A, "custGeom");
    let blip_fill = clark(NS_P, "blipFill");
    let a_blip = clark(NS_A, "blip");
    let r_embed = clark(NS_R, "embed");
    let r_id = clark(NS_R, "id");
    let a_tbl = clark(NS_A, "tbl");
    let c_chart = clark(NS_C, "chart");
    let a_audio = clark(NS_A, "audioFile");
    let a_video = clark(NS_A, "videoFile");

    let mut skipped: Vec<Value> = Vec::new();
    let mut pages_out: Vec<Value> = Vec::new();
    let mut page_files: Vec<String> = Vec::new();
    let mut preview_media_remaining = MAX_IMPORT_PART_BYTES;
    // Cache only geometry for this import. Many slides can share one layout and master.
    let mut layouts = HashMap::new();
    let mut masters = HashMap::new();

    for (idx0, slide_part) in slide_parts.iter().enumerate() {
        let si = idx0 + 1;
        if let Some(ref set) = wanted {
            if !set.contains(&si) {
                continue;
            }
        }
        let slide_doc = pkg.read_xml(slide_part).map_err(RpcError::value_error)?;
        let PartRelationships {
            by_id: slide_rels,
            slide_layout,
            ..
        } = pkg.read_rels(slide_part);
        let layout = LazyCell::new(|| {
            let target = slide_layout?;
            Some(
                layouts
                    .entry(target)
                    .or_insert_with_key(|p| pkg.layout_bounds(p, &mut masters)),
            )
        });
        let mut elements: Vec<Value> = Vec::new();
        let mut dropped: Vec<String> = Vec::new();

        if let Some(sp_tree) = slide_doc
            .find_direct(&c_sld_tag)
            .and_then(|cs| cs.find_direct(&sp_tree_tag))
        {
            // Resume each parent's iterator after its group so the flat PPTD
            // elements keep their paint order without recursing on input XML.
            let mut stack = vec![(sp_tree.children.iter(), None::<GroupTransform>)];
            while let Some((children, group)) = stack.last_mut() {
                let Some(child) = children.next() else {
                    stack.pop();
                    continue;
                };
                let (nv_tag, fallback) = if child.tag == pic_tag {
                    (&nv_pic_pr, "image")
                } else if child.tag == gf_tag {
                    (&nv_gf_pr, "")
                } else if child.tag == connector_tag {
                    (&nv_connector_pr, "line")
                } else if child.tag == grp_tag {
                    (&nv_grp_pr, "group")
                } else if child.tag == sp_tag {
                    (&nv_sp_pr, "")
                } else {
                    continue;
                };
                let nv = child.find_direct(nv_tag);
                let props = nv.and_then(|n| n.find_direct(&c_nv_pr));
                if (group.is_some() || child.tag == grp_tag || child.tag == connector_tag)
                    && matches!(props.and_then(|p| p.get_attr("hidden")), Some("1" | "true"))
                {
                    continue;
                }
                let name = props.and_then(|p| p.get_attr("name")).unwrap_or(fallback);
                let transform = group.unwrap_or(GroupTransform::SLIDE);
                if child.tag == grp_tag {
                    if let Some(nested) = transform.nested(child) {
                        stack.push((child.children.iter(), Some(nested)));
                    } else {
                        dropped.push(format!("{name}(GROUP)"));
                    }
                    continue;
                }
                if child.tag == connector_tag {
                    let name = if name.is_empty() { "line" } else { name };
                    if let Some(el) = straight_connector(child, name, transform) {
                        elements.push(el);
                    } else {
                        dropped.push(format!("{name}(unsupported connector)"));
                    }
                    continue;
                }
                let xfrm = if child.tag == gf_tag {
                    child.find_direct(&p_xfrm)
                } else {
                    child.find_path(&[&p_sp_pr, &a_xfrm])
                };
                let bounds = if let Some(group) = group {
                    let Some(bounds) = xfrm.and_then(|t| group.member_bounds(t)) else {
                        dropped.push(format!("{name}(unsupported group transform)"));
                        continue;
                    };
                    Some(bounds)
                } else {
                    xfrm.map(read_xfrm_bounds)
                };
                if child.tag == pic_tag {
                    let is_media = nv.and_then(|nv| nv.find_direct(&nv_pr)).is_some_and(|n| {
                        n.find_direct(&a_audio).is_some() || n.find_direct(&a_video).is_some()
                    });
                    if is_media {
                        dropped.push(format!("{name}(MEDIA)"));
                        continue;
                    }
                    let bounds = bounds.unwrap_or_default();
                    let fill = child.find_direct(&blip_fill);
                    let embed_rid = fill
                        .and_then(|bf| bf.find_direct(&a_blip))
                        .and_then(|b| b.get_attr(&r_embed));
                    if let Some(rid) = embed_rid {
                        if let Some((target, external)) = slide_rels.get(rid) {
                            if !*external {
                                let media = pkg.read_bytes(
                                    target,
                                    if preview {
                                        preview_media_remaining
                                    } else {
                                        MAX_IMPORT_PART_BYTES
                                    },
                                );
                                if preview && media.is_err() {
                                    return Err(RpcError::value_error(
                                        "cannot read selected page media",
                                    ));
                                }
                                if let Ok(blob) = media {
                                    if preview {
                                        preview_media_remaining -= blob.len() as u64;
                                    }
                                    let ext = Path::new(target)
                                        .extension()
                                        .and_then(|e| e.to_str())
                                        .map(|e| format!(".{e}"))
                                        .unwrap_or_else(|| ".png".to_string());
                                    let media_name =
                                        format!("slide{si:02}_{:02}{ext}", elements.len());
                                    let dest = media_dir.join(&media_name);
                                    if atomic_write_bytes(&dest, &blob).is_ok() {
                                        elements.push(picture_element(
                                            name,
                                            bounds,
                                            &media_name,
                                            fill,
                                        ));
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    dropped.push(name.to_string());
                } else if child.tag == gf_tag {
                    let bounds = bounds.unwrap_or_default();
                    if let Some(tbl) = child.find_descendant(&a_tbl) {
                        elements.push(table_element_from_tbl(tbl, name, bounds, &slide_rels));
                    } else if let Some(ch_ref) = child.find_descendant(&c_chart) {
                        let chart_el = ch_ref
                            .get_attr(&r_id)
                            .and_then(|rid| slide_rels.get(rid))
                            .filter(|(_, ext)| !*ext)
                            .and_then(|(target, _)| pkg.read_xml(target).ok())
                            .and_then(|doc| chart_element_from_xml(&doc, name, bounds));
                        if let Some(el) = chart_el {
                            elements.push(el);
                        } else {
                            dropped.push(format!("{name}(unsupported chart)"));
                        }
                    }
                } else if child.tag == sp_tag {
                    let is_txbox = nv
                        .and_then(|n| n.find_direct(&c_nv_sp_pr))
                        .and_then(|c| c.get_attr("txBox"))
                        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
                    let placeholder = nv
                        .and_then(|n| n.find_direct(&nv_pr))
                        .and_then(|n| n.find_direct(&clark(NS_P, "ph")));
                    let bounds = bounds
                        .or_else(|| {
                            let idx = placeholder_index(placeholder?)?;
                            layout.as_ref()?.get(&idx).copied()
                        })
                        .unwrap_or_default();
                    // Use parsed runs for visibility. Stripping <p> markup can erase a label like "p".
                    if let Some(el) = text_element_from_sp(child, name, bounds, &slide_rels) {
                        elements.push(el);
                    } else if !is_txbox && placeholder.is_none() {
                        // A group of freeform paths must not become a pile of rectangles.
                        if group.is_some() && child.find_path(&[&p_sp_pr, &cust_geom]).is_some() {
                            dropped.push(format!("{name}(custom geometry)"));
                        } else {
                            elements.push(shape_element_from_sp(child, name, bounds));
                        }
                    }
                }
            }
        }

        if !dropped.is_empty() {
            skipped.push(json!({"slide": si, "shapes": dropped}));
        }
        let mut page = Map::new();
        page.insert("pageType".to_string(), json!("content"));
        let background = slide_background_color(&slide_doc).unwrap_or_else(|| "#FFFFFF".into());
        page.insert(
            "background".to_string(),
            json!({"type": "solid", "color": background}),
        );
        // OOXML shape names are display labels and need not be unique.
        super::deck_composer::ensure_unique_element_ids(&mut elements, si);
        page.insert("elements".to_string(), Value::Array(elements));
        if !dropped.is_empty() {
            page.insert(
                "notes".to_string(),
                json!(format!("未导入元素: {}", dropped.join(", "))),
            );
        }
        let page_name = format!("pages/{si:02}.page");
        page_files.push(page_name.clone());
        pages_out.push(json!({"name": page_name, "data": Value::Object(page)}));
    }

    let resolved_title = if !title.is_empty() {
        title.to_string()
    } else {
        Path::new(pptx_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("deck")
            .to_string()
    };
    let manifest = json!({
        "version": "v2",
        "title": resolved_title,
        "size": [size[0] as i64, size[1] as i64],
        "theme": pptd_theme(&theme),
        "pages": page_files,
    });

    Ok(json!({
        "deck_dir": out_dir,
        "manifest": manifest,
        "pages": pages_out,
        "theme": manifest["theme"],
        "skipped": skipped,
    }))
}

fn pptd_theme(theme: &Value) -> Value {
    let colors = theme.get("colors").and_then(Value::as_object);
    let color_or = |key: &str, def: &str| -> String {
        colors
            .and_then(|m| m.get(key))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(def)
            .to_string()
    };
    let dk1 = color_or("dk1", "#1A1A1A");
    let lt1 = color_or("lt1", "#FFFFFF");
    let accent1 = color_or("accent1", "#16283C");
    let accent2 = color_or("accent2", "#C0652B");

    let fonts = theme.get("fonts").and_then(Value::as_object);
    let font_pick = |which: &str| -> Option<String> {
        let obj = fonts?.get(which)?.as_object()?;
        obj.get("ea")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                obj.get("latin")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .map(ToString::to_string)
    };
    let body_fam = font_pick("minorFont").unwrap_or_else(|| "MiSans".to_string());
    let display_fam = font_pick("majorFont").unwrap_or_else(|| body_fam.clone());

    json!({
        "colors": {
            "bg": lt1,
            "ink": dk1,
            "primary": accent1,
            "accent": accent2,
            "muted": "#8A93A3",
            "hairline": "#D8D5CE",
        },
        "textStyles": {
            "title": {
                "fontSize": 36,
                "color": "$primary",
                "bold": true,
                "fontFamily": display_fam,
            },
            "body": {
                "fontSize": 18,
                "color": "$ink",
                "fontFamily": body_fam,
                "lineHeight": 1.5,
            },
            "caption": {
                "fontSize": 12,
                "color": "$muted",
            },
            "bignum": {
                "fontSize": 80,
                "color": "$accent",
                "bold": true,
            },
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picture_crops_require_a_visible_region_and_full_frame_stretch() {
        let parse = |body: &str| {
            let xml =
                format!(r#"<p:blipFill xmlns:p="{NS_P}" xmlns:a="{NS_A}">{body}</p:blipFill>"#);
            let fill = parse_xml_strict(xml.as_bytes()).unwrap();
            picture_element("detail", [0.0; 4], "detail.png", Some(&fill))
        };
        let partial = parse(r#"<a:srcRect l="99999"/><a:stretch/>"#);
        assert_eq!(
            partial["crop"],
            json!({"left": 0.99999, "top": 0.0, "right": 0.0, "bottom": 0.0})
        );
        for unsupported in [
            r#"<a:srcRect l="30000"/><a:tile/>"#,
            r#"<a:srcRect l="30000"/><a:stretch><a:fillRect r="1000"/></a:stretch>"#,
            r#"<a:srcRect l="30000" r="70000"/><a:stretch/>"#,
            r#"<a:srcRect b="4294967295" t="1"/><a:stretch/>"#,
            r#"<a:srcRect l="-10"/><a:stretch/>"#,
            r#"<a:srcRect t="NaN"/><a:stretch/>"#,
        ] {
            let picture = parse(unsupported);
            assert_eq!(picture["fit"]["mode"], "cover", "{unsupported}");
            assert!(picture.get("crop").is_none(), "{unsupported}");
        }
    }

    #[test]
    fn text_box_layout_ignores_unsupported_or_missing_body_properties() {
        for body in [
            "",
            r#"<a:bodyPr anchor="dist" wrap="invalid"><a:extLst><a:spAutoFit/></a:extLst></a:bodyPr>"#,
        ] {
            let xml = format!(
                r#"<p:sp xmlns:p="{NS_P}" xmlns:a="{NS_A}"><p:txBody>{body}
                <a:p><a:r><a:t>Label</a:t></a:r></a:p></p:txBody></p:sp>"#
            );
            let shape = parse_xml_strict(xml.as_bytes()).unwrap();
            let el = text_element_from_sp(&shape, "label", [0.0; 4], &HashMap::new()).unwrap();
            assert_eq!(el["content"]["align"], json!(["left", "top"]));
            assert!(el["content"].get("wrap").is_none());
            assert!(el["content"].get("fit").is_none());
        }
    }

    #[test]
    fn straight_connector_rejects_unsupported_geometry_or_strokes() {
        let xml = format!(
            r#"<p:cxnSp xmlns:p="{NS_P}" xmlns:a="{NS_A}"><p:spPr>
            <a:xfrm flipV="true"><a:off x="-12700" y="0"/><a:ext cx="25400" cy="12700"/></a:xfrm>
            <a:prstGeom prst="straightConnector1"/>
            <a:ln><a:solidFill><a:srgbClr val="112233"><a:alpha val="50000"/></a:srgbClr></a:solidFill></a:ln>
            </p:spPr></p:cxnSp>"#
        );
        let parse = |raw: &str| {
            straight_connector(
                &parse_xml_strict(raw.as_bytes()).unwrap(),
                "link",
                GroupTransform::SLIDE,
            )
        };
        let line = parse(&xml).unwrap();
        assert_eq!(line["points"], "0,1 2,0");
        assert_eq!(line["border"]["color"], "#11223380");
        for invalid in [
            xml.replace("straightConnector1", "bentConnector3"),
            xml.replace("112233", "112233;display:none"),
            xml.replace("25400", "-25400"),
            xml.replace("flipV=\"true\"", "rot=\"5400000\""),
            xml.replace("</a:ln>", "<a:custDash/></a:ln>"),
        ] {
            assert!(parse(&invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn background_ignores_shape_fills_and_invalid_or_unsupported_colors() {
        for fill in [
            "",
            r#"<a:schemeClr val="bg1"/>"#,
            r#"<a:srgbClr val="112233;display:none"/>"#,
            r#"<a:srgbClr val="112233"><a:alpha val="100001"/></a:srgbClr>"#,
            r#"<a:srgbClr val="112233"><a:tint val="50000"/></a:srgbClr>"#,
        ] {
            let xml = format!(
                r#"<p:sld xmlns:p="{NS_P}" xmlns:a="{NS_A}"><p:cSld>
                <p:bg><p:bgPr><a:solidFill>{fill}</a:solidFill></p:bgPr></p:bg>
                <p:spTree><p:sp><p:spPr><a:solidFill><a:srgbClr val="123456"/></a:solidFill>
                </p:spPr></p:sp></p:spTree></p:cSld></p:sld>"#
            );
            let slide = parse_xml_strict(xml.as_bytes()).unwrap();
            assert_eq!(slide_background_color(&slide), None, "{fill}");
        }
    }

    #[test]
    fn open_pptx_package_rejects_oversized_sparse_directory_and_symlink() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tofu-media-import-pptx-bounds-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let huge = dir.join("huge.pptx");
        let file = std::fs::File::create(&huge).expect("create sparse");
        file.set_len(super::super::pptx_qa::MAX_PACKAGE_BYTES + 1)
            .expect("set_len");
        let err = PptxPackage::open(huge.to_str().expect("utf8"))
            .err()
            .expect("oversized pptx rejected");
        assert!(err.contains("byte limit"), "unexpected error: {err}");

        let subdir = dir.join("dir.pptx");
        std::fs::create_dir(&subdir).expect("create subdir");
        let err = PptxPackage::open(subdir.to_str().expect("utf8"))
            .err()
            .expect("directory pptx rejected");
        assert!(err.contains("regular file"), "unexpected error: {err}");

        #[cfg(unix)]
        {
            let real = dir.join("real.pptx");
            std::fs::write(&real, b"not-a-zip").expect("write real");
            let link = dir.join("link.pptx");
            std::os::unix::fs::symlink(&real, &link).expect("symlink");
            let err = PptxPackage::open(link.to_str().expect("utf8"))
                .err()
                .expect("symlink pptx rejected");
            assert!(err.contains("symbolic link"), "unexpected error: {err}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
