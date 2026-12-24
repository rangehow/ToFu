//! Bounded pure-Rust PPTX package validator (`packages/tofu-media-studio/src`).
//!
//! Zero `unsafe`, bounded ZIP decompression (stored + deflate via `flate2` +
//! `crc32fast`), and a strict non-entity-expanding namespace-aware XML parser
//! that rejects DTDs / entity declarations (`<!DOCTYPE`, `<!ENTITY`).

use super::ooxml::{
    clark, parse_xml_strict, parse_zip_directory, posix_join, posix_normpath, posix_split,
    read_zip_entry, XmlNode, MAX_PARTS, NS_A, NS_C, NS_CT, NS_MC, NS_P, NS_R, NS_REL,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

pub const MAX_PACKAGE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_XML_BYTES: u64 = 8 * 1024 * 1024;
const MAX_TOTAL_XML_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_PART_BYTES: u64 = 128 * 1024 * 1024;

// ── PPTX Package QA ───────────────────────────────────────

/// Read a non-empty PPTX regular file up to [`MAX_PACKAGE_BYTES`] without
/// following a symlink at `path` (`tofu-media-studio` has no `rustix`/`libc`).
pub(super) fn read_package_bytes(path: &str) -> Result<Vec<u8>, String> {
    read_package_bytes_with_len(path).map_err(|(_, err)| err)
}

fn read_package_bytes_with_len(path: &str) -> Result<Vec<u8>, (Option<u64>, String)> {
    use std::io::Read;

    let link_meta = std::fs::symlink_metadata(path).map_err(|e| (None, e.to_string()))?;
    if link_meta.file_type().is_symlink() {
        return Err((None, "refusing to follow symbolic link".to_string()));
    }
    if !link_meta.is_file() {
        return Err((None, "package path must be a regular file".to_string()));
    }
    let file = std::fs::File::open(path).map_err(|e| (None, e.to_string()))?;
    let meta = file.metadata().map_err(|e| (None, e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (link_meta.dev(), link_meta.ino()) != (meta.dev(), meta.ino()) {
            return Err((None, "package file changed while opening".to_string()));
        }
    }
    if !meta.is_file() {
        return Err((None, "package path must be a regular file".to_string()));
    }
    let file_bytes = meta.len();
    if file_bytes == 0 || file_bytes > MAX_PACKAGE_BYTES {
        return Err((
            Some(file_bytes),
            "package byte limit exceeded or empty".to_string(),
        ));
    }
    let mut archive_bytes = Vec::new();
    file.take(MAX_PACKAGE_BYTES.saturating_add(1))
        .read_to_end(&mut archive_bytes)
        .map_err(|e| (Some(file_bytes), e.to_string()))?;
    let read_bytes = archive_bytes.len() as u64;
    if read_bytes == 0 || read_bytes > MAX_PACKAGE_BYTES {
        return Err((
            Some(read_bytes),
            "package byte limit exceeded or empty".to_string(),
        ));
    }
    Ok(archive_bytes)
}

pub fn inspect_pptx_package(path: &str, expected_pages: Option<usize>) -> Value {
    let mut result = json!({
        "ok": false,
        "bytes": 0,
        "slides": 0,
        "parts": 0,
        "editableTextBoxes": 0,
        "nativeTables": 0,
        "nativeCharts": 0,
        "animationSteps": 0,
        "findings": [],
    });

    let check = (|| -> Result<(), String> {
        let archive_bytes = match read_package_bytes_with_len(path) {
            Ok(bytes) => {
                result["bytes"] = json!(bytes.len() as u64);
                bytes
            }
            Err((bytes, err)) => {
                if let Some(file_bytes) = bytes {
                    result["bytes"] = json!(file_bytes);
                }
                return Err(err);
            }
        };
        let entries = parse_zip_directory(&archive_bytes)?;
        if entries.len() > MAX_PARTS {
            return Err("package part count exceeds limit".to_string());
        }
        let mut names: HashSet<String> = HashSet::with_capacity(entries.len());
        for entry in &entries {
            if !names.insert(entry.name.clone()) {
                return Err("package contains duplicate part names".to_string());
            }
        }
        let mut unpacked: u64 = 0;
        let mut xml_bytes: u64 = 0;
        for entry in &entries {
            let name = &entry.name;
            if name.starts_with('/')
                || name.contains('\\')
                || posix_normpath(name) != *name
                || name.starts_with("../")
            {
                return Err(format!("unsafe package part: {name}"));
            }
            let is_xml = name.ends_with(".xml") || name.ends_with(".rels");
            let cap = if is_xml {
                MAX_XML_BYTES
            } else {
                MAX_PART_BYTES
            };
            if is_xml {
                xml_bytes = xml_bytes.saturating_add(entry.uncompressed_size);
                if xml_bytes > MAX_TOTAL_XML_BYTES {
                    return Err("package XML exceeds aggregate byte limit".to_string());
                }
            }
            if entry.uncompressed_size > cap {
                return Err(format!("package part exceeds byte limit: {name}"));
            }
            unpacked = unpacked.saturating_add(entry.uncompressed_size);
            if unpacked > MAX_UNPACKED_BYTES {
                return Err("unpacked package exceeds byte limit".to_string());
            }
        }
        result["parts"] = json!(entries.len());

        for required in [
            "[Content_Types].xml",
            "_rels/.rels",
            "ppt/presentation.xml",
            "ppt/_rels/presentation.xml.rels",
        ] {
            if !names.contains(required) {
                return Err(format!("missing package part: {required}"));
            }
        }

        // Verify every part's CRC32 (archive.testzip()) and parse XML/rels.
        let mut documents: HashMap<String, XmlNode> = HashMap::new();
        for entry in &entries {
            let is_xml = entry.name.ends_with(".xml") || entry.name.ends_with(".rels");
            let cap = if is_xml {
                MAX_XML_BYTES
            } else {
                MAX_PART_BYTES
            };
            let content = read_zip_entry(&archive_bytes, entry, cap)?;
            if is_xml {
                let doc = parse_xml_strict(&content)?;
                documents.insert(entry.name.clone(), doc);
            }
        }

        let ct_doc = &documents["[Content_Types].xml"];
        let ct_default_tag = clark(NS_CT, "Default");
        let ct_override_tag = clark(NS_CT, "Override");
        let mut defaults: HashSet<String> = HashSet::new();
        let mut overrides: HashSet<String> = HashSet::new();
        for child in &ct_doc.children {
            if child.tag == ct_default_tag {
                if let Some(ext) = child.get_attr("Extension") {
                    defaults.insert(ext.to_string());
                }
            } else if child.tag == ct_override_tag {
                let pn = child
                    .get_attr("PartName")
                    .unwrap_or("")
                    .trim_start_matches('/');
                overrides.insert(pn.to_string());
            }
        }
        for name in &names {
            if name == "[Content_Types].xml" {
                continue;
            }
            let ext = name.rsplit('.').next().unwrap_or("");
            if !overrides.contains(name) && !defaults.contains(ext) {
                return Err(format!("part has no declared content type: {name}"));
            }
        }
        for name in &overrides {
            if !names.contains(name) {
                return Err(format!("content type points to missing part: {name}"));
            }
        }

        let rel_tag = clark(NS_REL, "Relationship");
        let mut relationships: HashMap<String, HashMap<String, (String, bool)>> = HashMap::new();
        for (name, doc) in &documents {
            if !name.ends_with(".rels") {
                continue;
            }
            let (base, source) = if name == "_rels/.rels" {
                (String::new(), String::new())
            } else {
                let (directory, filename) = posix_split(name);
                let (_, dir_base) = posix_split(directory);
                if dir_base != "_rels" {
                    return Err(format!("invalid relationship part: {name}"));
                }
                let (parent_dir, _) = posix_split(directory);
                let src = posix_join(parent_dir, &filename[..filename.len() - 5]);
                if !names.contains(&src) {
                    return Err(format!("relationship source missing: {src}"));
                }
                (parent_dir.to_string(), src)
            };
            let mut links: HashMap<String, (String, bool)> = HashMap::new();
            for rel in doc.findall_direct(&rel_tag) {
                let id = rel.get_attr("Id").unwrap_or("");
                let target = rel.get_attr("Target").unwrap_or("");
                if id.is_empty() || target.is_empty() || links.contains_key(id) {
                    return Err(format!("invalid or duplicate relationship: {name}"));
                }
                let external = rel.get_attr("TargetMode") == Some("External");
                let resolved = if external {
                    target.to_string()
                } else if let Some(stripped) = target.strip_prefix('/') {
                    posix_normpath(stripped)
                } else {
                    posix_normpath(&posix_join(&base, target))
                };
                if !external && !names.contains(&resolved) {
                    return Err(format!("{name}: missing relationship target {resolved}"));
                }
                links.insert(id.to_string(), (resolved, external));
            }
            relationships.insert(source, links);
        }

        let r_prefix = format!("{{{NS_R}}}");
        let empty_links: HashMap<String, (String, bool)> = HashMap::new();
        for (name, doc) in &documents {
            if name.ends_with(".rels") {
                continue;
            }
            let links = relationships.get(name).unwrap_or(&empty_links);
            let mut all_nodes = Vec::new();
            doc.iter_all(&mut all_nodes);
            for el in all_nodes {
                for (k, v) in &el.attrs {
                    if k.starts_with(&r_prefix) && !links.contains_key(v) {
                        return Err(format!("{name}: unresolved relationship {v}"));
                    }
                }
            }
        }

        let pres = &documents["ppt/presentation.xml"];
        let sld_id_lst_tag = clark(NS_P, "sldIdLst");
        let sld_id_tag = clark(NS_P, "sldId");
        let r_id_attr = clark(NS_R, "id");
        let p_sld_tag = clark(NS_P, "sld");
        let pres_links = relationships
            .get("ppt/presentation.xml")
            .ok_or_else(|| "missing presentation relationships".to_string())?;

        let slide_ids = pres.findall_path(&[&sld_id_lst_tag, &sld_id_tag]);
        let mut ordered: Vec<String> = Vec::new();
        let mut ids: HashSet<String> = HashSet::new();
        for slide in slide_ids {
            let identity = slide.get_attr("id").unwrap_or("");
            if identity.is_empty() || !ids.insert(identity.to_string()) {
                return Err("duplicate or absent presentation slide id".to_string());
            }
            let rid = slide
                .get_attr(&r_id_attr)
                .ok_or_else(|| "missing slide relationship id".to_string())?;
            let (target, external) = pres_links
                .get(rid)
                .ok_or_else(|| format!("unresolved slide relationship {rid}"))?;
            if *external
                || !documents
                    .get(target)
                    .is_some_and(|doc| doc.tag == p_sld_tag)
            {
                return Err("presentation slide relationship is not a slide".to_string());
            }
            ordered.push(target.clone());
        }
        let unique_ordered: HashSet<&String> = ordered.iter().collect();
        if ordered.is_empty() || unique_ordered.len() != ordered.len() {
            return Err("presentation has no slides or duplicate slide references".to_string());
        }
        if let Some(exp) = expected_pages {
            if ordered.len() != exp {
                return Err(format!("expected {exp} slides, found {}", ordered.len()));
            }
        }
        result["slides"] = json!(ordered.len());

        let p_cnvpr = clark(NS_P, "cNvPr");
        let p_transition = clark(NS_P, "transition");
        let mc_alt = clark(NS_MC, "AlternateContent");
        let p_sptgt = clark(NS_P, "spTgt");
        let p_bldp = clark(NS_P, "bldP");
        let p_timing = clark(NS_P, "timing");
        let p_tnlst = clark(NS_P, "tnLst");
        let p_par = clark(NS_P, "par");
        let p_ctn = clark(NS_P, "cTn");
        let p_childtnlst = clark(NS_P, "childTnLst");
        let p_seq = clark(NS_P, "seq");
        let p_csld = clark(NS_P, "cSld");
        let p_clrmapovr = clark(NS_P, "clrMapOvr");
        let p_extlst = clark(NS_P, "extLst");
        let a_norm_autofit = clark(NS_A, "normAutofit");
        let p_sp = clark(NS_P, "sp");
        let p_txbody = clark(NS_P, "txBody");
        let a_tbl = clark(NS_A, "tbl");
        let c_chart = clark(NS_C, "chart");

        let allowed_order = [&p_csld, &p_clrmapovr, &p_transition, &p_timing, &p_extlst];
        let mut editable_text_boxes = 0usize;
        let mut native_tables = 0usize;
        let mut native_charts = 0usize;
        let mut animation_steps = 0usize;

        for name in &ordered {
            let root = &documents[name];
            let mut cnvprs = Vec::new();
            root.iter_tag(&p_cnvpr, &mut cnvprs);
            let mut present: HashSet<String> = HashSet::new();
            for node in cnvprs {
                let Some(id) = node.get_attr("id") else {
                    return Err(format!("{name}: duplicate or absent shape id"));
                };
                if !present.insert(id.to_string()) {
                    return Err(format!("{name}: duplicate or absent shape id"));
                }
            }
            let order: Vec<&str> = root
                .children
                .iter()
                .map(|child| {
                    if child.tag == mc_alt && child.has_descendant_tag(&p_transition) {
                        p_transition.as_str()
                    } else {
                        child.tag.as_str()
                    }
                })
                .collect();
            if order
                .iter()
                .filter(|&&t| t == p_transition.as_str())
                .count()
                > 1
            {
                return Err(format!("{name}: more than one slide transition"));
            }
            let mut sptgts = Vec::new();
            root.iter_tag(&p_sptgt, &mut sptgts);
            for target in sptgts {
                let spid = target.get_attr("spid");
                if !spid.is_some_and(|s| present.contains(s)) {
                    return Err(format!(
                        "{name}: animation targets missing shape {}",
                        spid.unwrap_or("None")
                    ));
                }
            }
            let mut bldps = Vec::new();
            root.iter_tag(&p_bldp, &mut bldps);
            for build in bldps {
                let spid = build.get_attr("spid");
                if !spid.is_some_and(|s| present.contains(s)) {
                    return Err(format!(
                        "{name}: build list names missing shape {}",
                        spid.unwrap_or("None")
                    ));
                }
            }
            animation_steps += root
                .findall_path(&[
                    &p_timing,
                    &p_tnlst,
                    &p_par,
                    &p_ctn,
                    &p_childtnlst,
                    &p_seq,
                    &p_ctn,
                    &p_childtnlst,
                    &p_par,
                ])
                .len();

            let ranks: Vec<usize> = order
                .iter()
                .filter_map(|tag| allowed_order.iter().position(|a| a.as_str() == *tag))
                .collect();
            let mut unique_sorted_ranks: Vec<usize> = ranks
                .iter()
                .copied()
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            unique_sorted_ranks.sort_unstable();
            if order.is_empty() || order[0] != p_csld.as_str() || ranks != unique_sorted_ranks {
                return Err(format!("{name}: invalid slide child order"));
            }

            let mut fits = Vec::new();
            root.iter_tag(&a_norm_autofit, &mut fits);
            for fit in fits {
                if fit.get_attr("fontScale").is_none() {
                    return Err(format!(
                        "{name}: bare normAutofit (PowerPoint/WPS open it at 100%, LibreOffice refits it); write the fitted fontScale or noAutofit"
                    ));
                }
            }

            editable_text_boxes += root.count_parent_child(&p_sp, &p_txbody);
            let mut tbls = Vec::new();
            root.iter_tag(&a_tbl, &mut tbls);
            native_tables += tbls.len();
            let mut charts = Vec::new();
            root.iter_tag(&c_chart, &mut charts);
            native_charts += charts.len();
        }

        result["editableTextBoxes"] = json!(editable_text_boxes);
        result["nativeTables"] = json!(native_tables);
        result["nativeCharts"] = json!(native_charts);
        result["animationSteps"] = json!(animation_steps);

        let c_chart_space = clark(NS_C, "chartSpace");
        let c_plot_area = clark(NS_C, "plotArea");
        let c_ax_id = clark(NS_C, "axId");
        let c_cross_ax = clark(NS_C, "crossAx");
        let axis_tags = [
            clark(NS_C, "catAx"),
            clark(NS_C, "valAx"),
            clark(NS_C, "dateAx"),
            clark(NS_C, "serAx"),
        ];

        for (name, doc) in &documents {
            if doc.tag != c_chart_space {
                continue;
            }
            let mut plots = Vec::new();
            doc.iter_tag(&c_plot_area, &mut plots);
            for plot in plots {
                let mut axes: HashSet<String> = HashSet::new();
                for child in &plot.children {
                    if axis_tags.contains(&child.tag) {
                        if let Some(ax_node) = child.find_direct(&c_ax_id) {
                            if let Some(v) = ax_node.get_attr("val") {
                                axes.insert(v.to_string());
                            }
                        }
                    }
                }
                for child in &plot.children {
                    for axis in child.findall_direct(&c_ax_id) {
                        let val = axis.get_attr("val");
                        if !val.is_some_and(|v| axes.contains(v)) {
                            return Err(format!(
                                "{name}: chart references undeclared axis {}",
                                val.unwrap_or("None")
                            ));
                        }
                    }
                    for cross in child.findall_direct(&c_cross_ax) {
                        let val = cross.get_attr("val");
                        if !val.is_some_and(|v| axes.contains(v)) {
                            return Err(format!("{name}: chart references missing cross axis"));
                        }
                    }
                }
            }
        }
        result["ok"] = json!(true);
        Ok(())
    })();

    if let Err(err) = check {
        let msg: String = err.chars().take(1000).collect();
        result["findings"] = json!([msg]);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tofu-media-pptx-qa-{tag}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn inspect_pptx_package_rejects_oversized_sparse_directory_and_symlink() {
        let dir = temp_dir("bounds");

        let huge = dir.join("huge.pptx");
        let file = std::fs::File::create(&huge).expect("create sparse");
        file.set_len(MAX_PACKAGE_BYTES + 1).expect("set_len");
        let res = inspect_pptx_package(huge.to_str().expect("utf8"), None);
        assert_eq!(res["ok"], false);
        assert!(res["findings"][0]
            .as_str()
            .unwrap_or_default()
            .contains("byte limit"));

        let subdir = dir.join("dir.pptx");
        std::fs::create_dir(&subdir).expect("create subdir");
        let res = inspect_pptx_package(subdir.to_str().expect("utf8"), None);
        assert_eq!(res["ok"], false);
        assert!(res["findings"][0]
            .as_str()
            .unwrap_or_default()
            .contains("regular file"));

        #[cfg(unix)]
        {
            let real = dir.join("real.pptx");
            std::fs::write(&real, b"not-a-zip").expect("write real");
            let link = dir.join("link.pptx");
            std::os::unix::fs::symlink(&real, &link).expect("symlink");
            let res = inspect_pptx_package(link.to_str().expect("utf8"), None);
            assert_eq!(res["ok"], false);
            assert!(
                res["findings"][0]
                    .as_str()
                    .unwrap_or_default()
                    .contains("symbolic link"),
                "unexpected findings: {}",
                res["findings"]
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
