//! Source coverage: figure index, headline inventory & gap assignment
//! (`packages/tofu-media-studio/src`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::common::{compact_ws, py_str_or_empty, ExactDecimal, RpcError, RpcResult};
use crate::slides::material::evidence_numbers_set;

fn caption_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^\s*(Figure|Fig\.|Table|图|表)\s*(\d+)[a-z]?\s*[:：.]")
            .expect("valid regex")
    })
}

fn reference_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(Fig(?:ure|-\s+ure|s?\.)|Table)\s*(\d+)|(图|表)\s*(\d+)")
            .expect("valid regex")
    })
}

pub fn reference_key(kind: &str, number: &str) -> String {
    let lower = kind.to_ascii_lowercase();
    let family = if lower == "table" || kind == "表" {
        "Table"
    } else {
        "Figure"
    };
    let num: i64 = number.parse().unwrap_or(0);
    format!("{family} {num}")
}

pub fn references(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for caps in reference_re().captures_iter(text) {
        let (kind, number) = if let (Some(k), Some(n)) = (caps.get(1), caps.get(2)) {
            (k.as_str(), n.as_str())
        } else if let (Some(k), Some(n)) = (caps.get(3), caps.get(4)) {
            (k.as_str(), n.as_str())
        } else {
            continue;
        };
        out.insert(reference_key(kind, number));
    }
    out
}

fn is_py_word_char(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

/// Exact scanner implementing Python `coverage._MEASURE_RE`:
/// `r'(?<![\w.§-])(\d+(?:\.\d+)?)\s?[%％]|(?<![\w.§,-])(\d+\.\d+)(?![\w.]*\d)'`
pub fn scan_measured_number_tokens(text: &str) -> Vec<&str> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut idx = 0;
    while idx < n {
        let (byte_start, ch) = chars[idx];
        if ch.is_ascii_digit() {
            let prev = if idx > 0 {
                Some(chars[idx - 1].1)
            } else {
                None
            };
            // Branch 1: (?<![\w.§-])(\d+(?:\.\d+)?)\s?[%％]
            let blocked_b1 =
                prev.is_some_and(|p| is_py_word_char(p) || matches!(p, '.' | '§' | '-'));
            if !blocked_b1 {
                let mut end = idx;
                while end < n && chars[end].1.is_ascii_digit() {
                    end += 1;
                }
                let mut has_dot = false;
                if end + 1 < n && chars[end].1 == '.' && chars[end + 1].1.is_ascii_digit() {
                    has_dot = true;
                    end += 1;
                    while end < n && chars[end].1.is_ascii_digit() {
                        end += 1;
                    }
                }
                let num_byte_end = if end < n { chars[end].0 } else { text.len() };
                // Check \s?[%％]
                let mut pct = end;
                if pct < n && chars[pct].1.is_whitespace() {
                    pct += 1;
                }
                if pct < n && matches!(chars[pct].1, '%' | '％') {
                    out.push(&text[byte_start..num_byte_end]);
                    idx = pct + 1;
                    continue;
                }
                // Branch 2: (?<![\w.§,-])(\d+\.\d+)(?![\w.]*\d)
                let blocked_b2 =
                    prev.is_some_and(|p| is_py_word_char(p) || matches!(p, '.' | '§' | ',' | '-'));
                if has_dot && !blocked_b2 {
                    // Check negative lookahead (?![\w.]*\d)
                    let mut scan = end;
                    let mut lookahead_hits_digit = false;
                    while scan < n && (is_py_word_char(chars[scan].1) || chars[scan].1 == '.') {
                        if chars[scan].1.is_ascii_digit() {
                            lookahead_hits_digit = true;
                            break;
                        }
                        scan += 1;
                    }
                    if !lookahead_hits_digit {
                        out.push(&text[byte_start..num_byte_end]);
                        idx = end;
                        continue;
                    }
                }
            }
        }
        idx += 1;
    }
    out
}

pub fn measured_numbers_set(text: &str) -> HashSet<ExactDecimal> {
    let mut out = HashSet::new();
    for tok in scan_measured_number_tokens(text) {
        if let Some(d) = ExactDecimal::parse(tok) {
            out.insert(d);
        }
    }
    out
}

pub fn measured_numbers_in<'a, I: IntoIterator<Item = &'a str>>(texts: I) -> HashSet<ExactDecimal> {
    let mut out = HashSet::new();
    for text in texts {
        out.extend(measured_numbers_set(text));
    }
    out
}

pub fn measured_number_strings(text: &str) -> Vec<String> {
    let set = measured_numbers_set(text);
    let mut vals: Vec<ExactDecimal> = set.into_iter().collect();
    vals.sort();
    vals.into_iter().map(|d| d.display).collect()
}

pub fn figure_index(cards: &[Value]) -> Value {
    let mut captions: HashMap<String, String> = HashMap::new();
    for card in cards {
        let point = py_str_or_empty(card.get("point"));
        if let Some(caps) = caption_re().captures(&point) {
            let key = reference_key(
                caps.get(1).map(|m| m.as_str()).unwrap_or(""),
                caps.get(2).map(|m| m.as_str()).unwrap_or("0"),
            );
            let id = py_str_or_empty(card.get("id"));
            captions.entry(key).or_insert(id);
        }
    }
    struct Entry {
        caption: String,
        units: Vec<String>,
        numbers: HashSet<ExactDecimal>,
    }
    let mut index: BTreeMap<String, Entry> = BTreeMap::new();
    for card in cards {
        let point = py_str_or_empty(card.get("point"));
        let values = measured_numbers_set(&point);
        if values.is_empty() {
            continue;
        }
        let id = py_str_or_empty(card.get("id"));
        for key in references(&point) {
            if let Some(cap_id) = captions.get(&key) {
                let entry = index.entry(key).or_insert_with(|| Entry {
                    caption: cap_id.clone(),
                    units: Vec::new(),
                    numbers: HashSet::new(),
                });
                entry.units.push(id.clone());
                entry.numbers.extend(values.iter().cloned());
            }
        }
    }
    let mut out = Map::new();
    for (key, entry) in index {
        let mut num_strs: Vec<String> = entry.numbers.into_iter().map(|d| d.display).collect();
        num_strs.sort();
        out.insert(
            key,
            json!({
                "caption": entry.caption,
                "units": entry.units,
                "numbers": num_strs,
            }),
        );
    }
    Value::Object(out)
}

pub fn content_page_capacity(max_pages: i64) -> i64 {
    (max_pages - 2).max(1)
}

pub fn inventory_prompt(
    material_listing: &str,
    figures: &Map<String, Value>,
    lang: &str,
    capacity: i64,
) -> String {
    let figure_doc = if figures.is_empty() {
        "- (none captioned)".to_owned()
    } else {
        figures
            .iter()
            .map(|(key, entry)| {
                let cap = py_str_or_empty(entry.get("caption"));
                let units = entry
                    .get("units")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|u| format!("[{}]", py_str_or_empty(Some(u))))
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                format!("- {key}: caption [{cap}], values in {units}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let language = if lang == "zh" { "Chinese" } else { "English" };
    format!(
        "You are preparing a talk from the source below; it has {capacity} content pages, one claim each. List the source's headline results, at most {capacity}, most important first: the findings the source itself presents as its main results or contributions (abstract, introduction, results, conclusion), covering each main experiment or task it reports, so that a deck missing any of them would misrepresent the source. Merge related findings into one result rather than listing details separately. Do not list background, related work or setup details.\n\
        For each result give: \"claim\" (one sentence in {language}), \"units\" (the [M#] ids whose text states its numbers), \"figures\" (the figure/table names it is shown in, e.g. \"Figure 7\", \"Table 1\", or []), and \"numbers\" (its decisive values copied exactly as written in those units, without units of measure; [] for a purely qualitative result).\n\
        Output ONLY JSON: {{\"results\": [{{\"claim\": \"...\", \"units\": [\"M3\"], \"figures\": [\"Figure 5\"], \"numbers\": [\"56.1\"]}}]}}\n\n\
        ## Figures and tables with stated values\n{figure_doc}\n\n\
        ## Source, as evidence units\n{material_listing}\n"
    )
}

pub fn parse_inventory(
    content: &str,
    cards: &[Value],
    figures: &Map<String, Value>,
    capacity: usize,
) -> RpcResult<Vec<Value>> {
    let start = content.find('{');
    let end = content.rfind('}');
    let slice = match (start, end) {
        (Some(s), Some(e)) if s <= e => &content[s..=e],
        _ => {
            return Err(RpcError::value_error(
                "coverage inventory reply has no JSON object",
            ))
        }
    };
    let parsed: Value = serde_json::from_str(slice)
        .map_err(|e| RpcError::value_error(format!("invalid coverage inventory JSON: {e}")))?;
    let raw = parsed
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("coverage inventory reply has no results list"))?;

    let mut by_id: HashMap<String, String> = HashMap::new();
    for card in cards {
        let id = py_str_or_empty(card.get("id"));
        let point = py_str_or_empty(card.get("point"));
        by_id.insert(id, point);
    }

    let mut entries = Vec::new();
    for item in raw {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let claim = compact_ws(&py_str_or_empty(obj.get("claim")), usize::MAX);
        let fig_blob = obj
            .get("figures")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|f| py_str_or_empty(Some(f)))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        let mut named = references(&fig_blob);
        named.extend(references(&claim));
        let figure_keys: Vec<String> = named
            .into_iter()
            .filter(|k| figures.contains_key(k))
            .collect();

        let mut units: Vec<String> = Vec::new();
        let mut seen_units: HashSet<String> = HashSet::new();
        if let Some(arr) = obj.get("units").and_then(Value::as_array) {
            for u in arr {
                let us = py_str_or_empty(Some(u));
                if by_id.contains_key(&us) && seen_units.insert(us.clone()) {
                    units.push(us);
                }
            }
        }
        for key in &figure_keys {
            if let Some(f_units) = figures
                .get(key)
                .and_then(|v| v.get("units"))
                .and_then(Value::as_array)
            {
                for u in f_units {
                    let us = py_str_or_empty(Some(u));
                    if seen_units.insert(us.clone()) {
                        units.push(us);
                    }
                }
            }
        }
        if claim.is_empty() || units.is_empty() {
            continue;
        }
        let unit_points: Vec<&str> = units
            .iter()
            .filter_map(|u| by_id.get(u).map(String::as_str))
            .collect();
        let stated = evidence_numbers_set(unit_points);
        let mut numbers: Vec<String> = Vec::new();
        let mut seen_nums: HashSet<String> = HashSet::new();
        if let Some(arr) = obj.get("numbers").and_then(Value::as_array) {
            for val in arr {
                let vs = crate::common::py_str(val);
                let found = evidence_numbers_set([vs.as_str()]);
                if found.len() == 1 {
                    if let Some(only) = found.into_iter().next() {
                        if stated.contains(&only) && seen_nums.insert(only.display.clone()) {
                            numbers.push(only.display);
                        }
                    }
                }
            }
        }
        entries.push(json!({
            "id": format!("H{}", entries.len() + 1),
            "claim": claim,
            "units": units,
            "figures": figure_keys,
            "numbers": numbers,
        }));
        if entries.len() == capacity {
            break;
        }
    }
    Ok(entries)
}

fn extract_for_kind<'a, I: IntoIterator<Item = &'a str>>(
    kind: &str,
    texts: I,
) -> HashSet<ExactDecimal> {
    if kind == "figure" {
        measured_numbers_in(texts)
    } else {
        evidence_numbers_set(texts)
    }
}

pub fn shows_entry(entry: &Value, texts: &[String]) -> bool {
    let mut wanted = HashSet::new();
    if let Some(arr) = entry.get("numbers").and_then(Value::as_array) {
        for n in arr {
            if let Some(d) = ExactDecimal::parse(&crate::common::py_str(n)) {
                wanted.insert(d);
            }
        }
    }
    if wanted.is_empty() {
        return true;
    }
    let kind = py_str_or_empty(entry.get("kind"));
    let found = extract_for_kind(&kind, texts.iter().map(String::as_str));
    wanted.iter().any(|w| found.contains(w))
}

fn carries(page: &Value, units: &[String], numbers: &[String], kind: &str) -> bool {
    let unit_set: HashSet<&str> = units.iter().map(String::as_str).collect();
    let sources = page
        .get("sources")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let own: Vec<&Value> = sources
        .iter()
        .filter(|s| {
            s.is_object()
                && py_str_or_empty(s.get("kind")) == "material"
                && unit_set.contains(py_str_or_empty(s.get("id")).as_str())
        })
        .collect();
    if own.is_empty() {
        return false;
    }
    if numbers.is_empty() {
        return true;
    }
    let km = py_str_or_empty(page.get("key_message"));
    let cn = py_str_or_empty(page.get("content_notes"));
    let stated = extract_for_kind(kind, [km.as_str(), cn.as_str()]);
    let own_points: Vec<String> = own
        .iter()
        .map(|s| py_str_or_empty(s.get("point")))
        .collect();
    let cited = extract_for_kind(kind, own_points.iter().map(String::as_str));
    for n in numbers {
        if let Some(d) = ExactDecimal::parse(n) {
            if stated.contains(&d) && cited.contains(&d) {
                return true;
            }
        }
    }
    false
}

pub fn assign_coverage(
    coverage: Option<&Value>,
    pages: &[Value],
) -> (Vec<Vec<Value>>, Vec<String>) {
    let empty_map = Map::new();
    let cov_obj = coverage.and_then(Value::as_object).unwrap_or(&empty_map);
    let figures = cov_obj
        .get("figures")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let inventory = cov_obj
        .get("inventory")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut assigned: Vec<Vec<Value>> = vec![Vec::new(); pages.len()];
    let mut gaps: Vec<String> = Vec::new();

    for entry in inventory {
        let units: Vec<String> = entry
            .get("units")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|u| py_str_or_empty(Some(u))).collect())
            .unwrap_or_default();
        let numbers: Vec<String> = entry
            .get("numbers")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(crate::common::py_str).collect())
            .unwrap_or_default();
        let carriers: Vec<usize> = pages
            .iter()
            .enumerate()
            .filter(|(_, p)| carries(p, &units, &numbers, "result"))
            .map(|(i, _)| i)
            .collect();
        let primary = if carriers.is_empty() {
            None
        } else {
            let wanted: HashSet<ExactDecimal> = numbers
                .iter()
                .filter_map(|n| ExactDecimal::parse(n))
                .collect();
            carriers.into_iter().max_by_key(|&idx| {
                let p = &pages[idx];
                let pt = p
                    .get("pageType")
                    .and_then(Value::as_str)
                    .unwrap_or("content");
                let is_content = pt == "content";
                let km = py_str_or_empty(p.get("key_message"));
                let cn = py_str_or_empty(p.get("content_notes"));
                let ev = evidence_numbers_set([km.as_str(), cn.as_str()]);
                let matches = wanted.iter().filter(|w| ev.contains(*w)).count();
                (is_content, matches, -(idx as isize))
            })
        };
        if let Some(primary) = primary {
            assigned[primary].push(json!({
                "kind": "result",
                "label": py_str_or_empty(entry.get("claim")),
                "numbers": numbers,
            }));
        } else {
            let units_s = units
                .iter()
                .map(|u| format!("[{u}]"))
                .collect::<Vec<_>>()
                .join(", ");
            let values_s = if numbers.is_empty() {
                String::new()
            } else {
                format!(" with its numbers ({})", numbers.join(", "))
            };
            let eid = py_str_or_empty(entry.get("id"));
            let claim = py_str_or_empty(entry.get("claim"));
            gaps.push(format!(
                "headline result [{eid}] is on no page: \"{claim}\". Put it on a page{values_s}: cite {units_s} and write the values in that page's content_notes."
            ));
        }
    }

    for (index, page) in pages.iter().enumerate() {
        let text = ["purpose", "key_message", "content_notes"]
            .iter()
            .map(|f| py_str_or_empty(page.get(*f)))
            .collect::<Vec<_>>()
            .join(" ");
        let mut refs: Vec<String> = references(&text)
            .into_iter()
            .filter(|k| figures.contains_key(k))
            .collect();
        refs.sort();
        for key in refs {
            let Some(entry) = figures.get(&key) else {
                continue;
            };
            let units: Vec<String> = entry
                .get("units")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|u| py_str_or_empty(Some(u))).collect())
                .unwrap_or_default();
            let numbers: Vec<String> = entry
                .get("numbers")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(crate::common::py_str).collect())
                .unwrap_or_default();
            if carries(page, &units, &numbers, "figure") {
                assigned[index].push(json!({
                    "kind": "figure",
                    "label": key,
                    "numbers": numbers,
                }));
                continue;
            }
            let units_s = units
                .iter()
                .map(|u| format!("[{u}]"))
                .collect::<Vec<_>>()
                .join(", ");
            gaps.push(format!(
                "page {} presents {key} without its values: cite {units_s} and write the values it shows (as written there) in content_notes, so the page can plot or tabulate them instead of describing the figure in words.",
                index + 1
            ));
        }
    }

    (assigned, gaps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_measured_numbers_skip_versions() {
        let s = "GPT-3.5 scores 95.4% and 2.8 vs Claude-1.3 on 10 tasks in v1.2.3 §4.2.";
        let got = measured_number_strings(s);
        assert_eq!(got, vec!["2.8", "95.4"]);
    }

    #[test]
    fn references_figure_index_parse_inventory_and_assign_coverage_track_evidence_gaps() {
        let refs = references("See Fig. 3, Figure 10, Table 2, 图 3 and 表 2.");
        assert_eq!(
            refs,
            BTreeSet::from([
                "Figure 3".to_string(),
                "Figure 10".to_string(),
                "Table 2".to_string(),
            ])
        );

        let cards = vec![
            json!({"id": "M1", "kind": "material", "point": "Figure 1: Throughput scaling across batch sizes."}),
            json!({"id": "M2", "kind": "material", "point": "In Figure 1, throughput rises from 12.5 to 48.0 tok/s (+284%)."}),
            json!({"id": "M3", "kind": "material", "point": "Memory footprint stays 4.2 GB."}),
        ];
        let figs = figure_index(&cards);
        let fig_map = figs.as_object().expect("figures object");
        assert_eq!(fig_map["Figure 1"]["caption"], json!("M1"));
        assert_eq!(fig_map["Figure 1"]["units"], json!(["M2"]));
        assert_eq!(
            fig_map["Figure 1"]["numbers"],
            json!(["12.5", "284", "48.0"])
        );

        // parse_inventory keeps grounded numbers from cited units and drops hallucinated ones.
        let reply = r#"{"results": [
            {"claim": "Throughput reaches 48.0 tok/s in Figure 1", "units": ["M2"], "figures": ["Figure 1"], "numbers": ["48.0", "999"]},
            {"claim": "Memory stays 4.2 GB", "units": ["M3"], "figures": [], "numbers": ["4.2"]}
        ]}"#;
        let inv = parse_inventory(reply, &cards, fig_map, 5).expect("parse inventory");
        assert_eq!(inv.len(), 2);
        assert_eq!(inv[0]["numbers"], json!(["48.0"]));
        assert_eq!(inv[1]["numbers"], json!(["4.2"]));

        // Malformed inventory reply fails closed with ValueError.
        let no_json = parse_inventory("no json here", &cards, fig_map, 5).unwrap_err();
        assert_eq!(no_json.error_type, "ValueError");
        assert_eq!(
            no_json.message,
            "coverage inventory reply has no JSON object"
        );

        // assign_coverage assigns carried claims and flags uncarried headline + unvalued figure.
        let pages = vec![
            json!({
                "pageType": "content",
                "key_message": "Throughput reaches 48.0 tok/s",
                "content_notes": "Figure 1 shows 48.0 tok/s",
                "sources": [cards[1].clone()]
            }),
            json!({
                "pageType": "content",
                "key_message": "See Figure 1 trend",
                "content_notes": "Upward curve without numbers",
                "sources": []
            }),
        ];
        let coverage = json!({"inventory": inv, "figures": figs});
        let (assigned, gaps) = assign_coverage(Some(&coverage), &pages);
        assert_eq!(assigned[0].len(), 2); // result H1 + Figure 1
        assert_eq!(gaps.len(), 2);
        assert!(
            gaps[0].contains("[H2]") && gaps[0].contains("4.2"),
            "{gaps:?}"
        );
        assert!(
            gaps[1].contains("page 2 presents Figure 1 without its values"),
            "{gaps:?}"
        );

        assert!(shows_entry(
            &json!({"kind": "figure", "numbers": ["48.0"]}),
            &["Hit 48.0 tok/s".to_string()]
        ));
        assert!(!shows_entry(
            &json!({"kind": "figure", "numbers": ["48.0"]}),
            &["Hit v48.0.1".to_string()]
        ));
    }
}
