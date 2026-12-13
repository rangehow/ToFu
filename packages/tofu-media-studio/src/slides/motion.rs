use crate::common::py_str_or_empty;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

use super::pptd::py_repr_str;

pub const MOTION_KEYS: &[&str] = &["reveal", "emphasize", "continues"];

const PRESET_ENTRANCE_FADE: i64 = 10;
const PRESET_EMPHASIS_PULSE: i64 = 26;
const POWERPOINT_FADE_MS: i64 = 500;
const POWERPOINT_PULSE_MS: i64 = 500;

const NS_P: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
const NS_MC: &str = "http://schemas.openxmlformats.org/markup-compatibility/2006";
const NS_P159: &str = "http://schemas.microsoft.com/office/powerpoint/2015/09/main";

pub const MORPH_NAME_PREFIX: &str = "!!";

fn fade_transition_xml() -> String {
    format!("<p:transition xmlns:p=\"{NS_P}\" spd=\"fast\"><p:fade/></p:transition>")
}

fn morph_transition_xml() -> String {
    format!(
        "<mc:AlternateContent xmlns:mc=\"{NS_MC}\" xmlns:p=\"{NS_P}\">\
         <mc:Choice xmlns:p159=\"{NS_P159}\" Requires=\"p159\">\
         <p:transition spd=\"slow\"><p159:morph option=\"byObject\"/></p:transition>\
         </mc:Choice>\
         <mc:Fallback><p:transition spd=\"slow\"><p:fade/></p:transition>\
         </mc:Fallback></mc:AlternateContent>"
    )
}

fn element_ids(elements: &[Value]) -> Vec<String> {
    elements
        .iter()
        .filter(|e| e.is_object())
        .map(|e| py_str_or_empty(e.get("elementId")))
        .collect()
}

pub fn motion_targets(elements: &[Value], target: &str, emphasis: bool) -> Vec<String> {
    let ids = element_ids(elements);
    if ids.iter().any(|id| id == target) {
        return vec![target.to_string()];
    }
    let val_id = format!("{target}--value");
    if emphasis && ids.iter().any(|id| id == &val_id) {
        return vec![val_id];
    }
    let prefix = format!("{target}--");
    ids.into_iter()
        .filter(|id| id.starts_with(&prefix))
        .collect()
}

pub fn validate_page_motion(motion: &Value, elements: &[Value], where_s: &str) -> Vec<String> {
    if motion.is_null() {
        return Vec::new();
    }
    let keys_list = "['reveal', 'emphasize', 'continues']";
    let Some(obj) = motion.as_object() else {
        return vec![format!(
            "{where_s} motion: must be a mapping of {keys_list}"
        )];
    };
    let mut out: Vec<String> = obj
        .keys()
        .filter(|k| !MOTION_KEYS.contains(&k.as_str()))
        .map(|k| {
            format!(
                "{where_s} motion: unknown key {} (vocabulary: {keys_list})",
                py_repr_str(k)
            )
        })
        .collect();

    if let Some(reveal) = obj.get("reveal") {
        if !reveal.is_null() {
            let valid_list = reveal.as_array().is_some_and(|arr| {
                !arr.is_empty()
                    && arr
                        .iter()
                        .all(|t| t.as_str().is_some_and(|s| !s.is_empty()))
            });
            if !valid_list {
                out.push(format!(
                    "{where_s} motion.reveal: must be a non-empty list of elementIds/componentIds"
                ));
            } else if let Some(arr) = reveal.as_array() {
                let mut seen: HashSet<String> = HashSet::new();
                for t in arr {
                    let target = t.as_str().unwrap_or_default();
                    let hits = motion_targets(elements, target, false);
                    if hits.is_empty() {
                        out.push(format!(
                            "{where_s} motion.reveal: no element or component {} on this page",
                            py_repr_str(target)
                        ));
                    } else if hits.iter().any(|h| seen.contains(h)) {
                        out.push(format!(
                            "{where_s} motion.reveal: {} is revealed twice",
                            py_repr_str(target)
                        ));
                    }
                    seen.extend(hits);
                }
            }
        }
    }

    if let Some(emphasize) = obj.get("emphasize") {
        if !emphasize.is_null() {
            match emphasize.as_str() {
                Some(s) if !s.is_empty() => {
                    if motion_targets(elements, s, true).is_empty() {
                        out.push(format!(
                            "{where_s} motion.emphasize: no element or component {} on this page",
                            py_repr_str(s)
                        ));
                    }
                }
                _ => out.push(format!(
                    "{where_s} motion.emphasize: must be one elementId/componentId"
                )),
            }
        }
    }

    if let Some(continues) = obj.get("continues") {
        if !continues.is_null() && !continues.is_boolean() {
            out.push(format!("{where_s} motion.continues: must be boolean"));
        }
    }
    out
}

fn target_xml(spid: i64, paragraph: Option<i64>) -> String {
    match paragraph {
        None => format!("<p:tgtEl><p:spTgt spid=\"{spid}\"/></p:tgtEl>"),
        Some(p) => format!(
            "<p:tgtEl><p:spTgt spid=\"{spid}\"><p:txEl>\
             <p:pRg st=\"{p}\" end=\"{p}\"/></p:txEl></p:spTgt></p:tgtEl>"
        ),
    }
}

struct ShapeInfo {
    spid: i64,
    is_sp: bool,
    paragraphs: Vec<i64>,
}

struct Timeline {
    next_id: i64,
    clicks: Vec<String>,
    builds: Vec<(i64, i64, &'static str)>,
    groups: HashMap<i64, i64>,
}

impl Timeline {
    fn new() -> Self {
        Self {
            next_id: 3,
            clicks: Vec::new(),
            builds: Vec::new(),
            groups: HashMap::new(),
        }
    }

    fn alloc_id(&mut self) -> i64 {
        let v = self.next_id;
        self.next_id += 1;
        v
    }

    fn alloc_group(&mut self, spid: i64) -> i64 {
        let g = *self.groups.get(&spid).unwrap_or(&0);
        self.groups.insert(spid, g + 1);
        g
    }

    fn effect(
        &mut self,
        preset_class: &str,
        preset_id: i64,
        group: i64,
        first: bool,
        body: &str,
    ) -> String {
        let node = if first { "clickEffect" } else { "withEffect" };
        let id = self.alloc_id();
        format!(
            "<p:par><p:cTn id=\"{id}\" presetID=\"{preset_id}\" \
             presetClass=\"{preset_class}\" presetSubtype=\"0\" fill=\"hold\" \
             grpId=\"{group}\" nodeType=\"{node}\"><p:stCondLst>\
             <p:cond delay=\"0\"/></p:stCondLst><p:childTnLst>\
             {body}</p:childTnLst></p:cTn></p:par>"
        )
    }

    fn fade_in(&mut self, target: &str) -> String {
        let id1 = self.alloc_id();
        let id2 = self.alloc_id();
        format!(
            "<p:set><p:cBhvr><p:cTn id=\"{id1}\" dur=\"1\" fill=\"hold\">\
             <p:stCondLst><p:cond delay=\"0\"/></p:stCondLst></p:cTn>{target}\
             <p:attrNameLst><p:attrName>style.visibility</p:attrName>\
             </p:attrNameLst></p:cBhvr><p:to><p:strVal val=\"visible\"/>\
             </p:to></p:set>\
             <p:animEffect transition=\"in\" filter=\"fade\"><p:cBhvr>\
             <p:cTn id=\"{id2}\" dur=\"{POWERPOINT_FADE_MS}\"/>{target}</p:cBhvr></p:animEffect>"
        )
    }

    fn pulse(&mut self, target: &str) -> String {
        let id = self.alloc_id();
        let half = POWERPOINT_PULSE_MS / 2;
        format!(
            "<p:animScale><p:cBhvr><p:cTn id=\"{id}\" dur=\"{half}\" autoRev=\"1\" \
             fill=\"hold\"/>{target}</p:cBhvr><p:by x=\"105000\" y=\"105000\"/>\
             </p:animScale>"
        )
    }

    fn click(&mut self, effects: &[String]) {
        let id1 = self.alloc_id();
        let id2 = self.alloc_id();
        let joined = effects.join("");
        self.clicks.push(format!(
            "<p:par><p:cTn id=\"{id1}\" fill=\"hold\"><p:stCondLst>\
             <p:cond delay=\"indefinite\"/></p:stCondLst><p:childTnLst>\
             <p:par><p:cTn id=\"{id2}\" fill=\"hold\"><p:stCondLst>\
             <p:cond delay=\"0\"/></p:stCondLst><p:childTnLst>\
             {joined}</p:childTnLst></p:cTn></p:par>\
             </p:childTnLst></p:cTn></p:par>"
        ));
    }

    fn reveal(&mut self, shapes: &[ShapeInfo]) {
        if shapes.len() == 1 && shapes[0].is_sp && shapes[0].paragraphs.len() > 1 {
            let s = &shapes[0];
            let group = self.alloc_group(s.spid);
            for &para in &s.paragraphs {
                let tgt = target_xml(s.spid, Some(para));
                let body = self.fade_in(&tgt);
                let eff = self.effect("entr", PRESET_ENTRANCE_FADE, group, true, &body);
                self.click(&[eff]);
            }
            self.builds.push((s.spid, group, " build=\"p\""));
            return;
        }
        let mut effects = Vec::new();
        for s in shapes {
            let group = self.alloc_group(s.spid);
            let tgt = target_xml(s.spid, None);
            let body = self.fade_in(&tgt);
            let first = effects.is_empty();
            effects.push(self.effect("entr", PRESET_ENTRANCE_FADE, group, first, &body));
            if s.is_sp {
                self.builds.push((s.spid, group, " animBg=\"1\""));
            }
        }
        self.click(&effects);
    }

    fn emphasize(&mut self, shapes: &[ShapeInfo]) {
        let mut effects = Vec::new();
        for s in shapes {
            let group = self.alloc_group(s.spid);
            let tgt = target_xml(s.spid, None);
            let body = self.pulse(&tgt);
            let first = effects.is_empty();
            effects.push(self.effect("emph", PRESET_EMPHASIS_PULSE, group, first, &body));
            if s.is_sp {
                self.builds.push((s.spid, group, " animBg=\"1\""));
            }
        }
        self.click(&effects);
    }

    fn xml(&self) -> String {
        let builds: String = self
            .builds
            .iter()
            .map(|(spid, grp, attrs)| format!("<p:bldP spid=\"{spid}\" grpId=\"{grp}\"{attrs}/>"))
            .collect();
        let bld_lst = if builds.is_empty() {
            String::new()
        } else {
            format!("<p:bldLst>{builds}</p:bldLst>")
        };
        let clicks = self.clicks.join("");
        format!(
            "<p:timing xmlns:p=\"{NS_P}\"><p:tnLst><p:par>\
             <p:cTn id=\"1\" dur=\"indefinite\" restart=\"never\" nodeType=\"tmRoot\">\
             <p:childTnLst><p:seq concurrent=\"1\" nextAc=\"seek\">\
             <p:cTn id=\"2\" dur=\"indefinite\" nodeType=\"mainSeq\"><p:childTnLst>\
             {clicks}\
             </p:childTnLst></p:cTn>\
             <p:prevCondLst><p:cond evt=\"onPrev\" delay=\"0\"><p:tgtEl><p:sldTgt/>\
             </p:tgtEl></p:cond></p:prevCondLst>\
             <p:nextCondLst><p:cond evt=\"onNext\" delay=\"0\"><p:tgtEl><p:sldTgt/>\
             </p:tgtEl></p:cond></p:nextCondLst>\
             </p:seq></p:childTnLst></p:cTn></p:par></p:tnLst>{bld_lst}</p:timing>"
        )
    }
}

/// Build the full presentation motion XML + Morph rename instructions + summary.
///
/// Each item in `slides` has:
/// - `motion`: optional page motion dict
/// - `elements`: page elements list (only `elementId` needed)
/// - `shapes_by_id`: `{ elementId: [ { spid: int, is_sp: bool, paragraphs: [int...] } ] }`
pub fn build_deck_motion_plan(slides: &[Value], transitions: bool) -> Value {
    let mut fade_transitions = 0i64;
    let mut morph_transitions = 0i64;
    let mut build_steps = 0i64;
    let mut animated_slides = 0i64;
    let mut per_slide: Vec<Value> = Vec::with_capacity(slides.len());

    for (index, slide) in slides.iter().enumerate() {
        let motion = slide.get("motion").and_then(Value::as_object);
        let elements = slide
            .get("elements")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let shapes_by_id = slide.get("shapes_by_id").and_then(Value::as_object);
        let continues = motion
            .and_then(|m| m.get("continues"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && index > 0;

        let mut morph_shared_ids: Vec<String> = Vec::new();
        if continues {
            if let (Some(cur_map), Some(prev_map)) = (
                shapes_by_id,
                slides[index - 1]
                    .get("shapes_by_id")
                    .and_then(Value::as_object),
            ) {
                for eid in cur_map.keys() {
                    if prev_map.contains_key(eid) {
                        morph_shared_ids.push(eid.clone());
                    }
                }
            }
        }

        let transition_xml = if transitions {
            if continues {
                morph_transitions += 1;
                Some(morph_transition_xml())
            } else {
                fade_transitions += 1;
                Some(fade_transition_xml())
            }
        } else {
            None
        };

        let parse_shapes = |eids: Vec<String>| -> Vec<ShapeInfo> {
            let mut out = Vec::new();
            let Some(map) = shapes_by_id else {
                return out;
            };
            for eid in eids {
                if let Some(arr) = map.get(&eid).and_then(Value::as_array) {
                    for s in arr {
                        let spid = s.get("spid").and_then(Value::as_i64).unwrap_or(0);
                        let is_sp = s.get("is_sp").and_then(Value::as_bool).unwrap_or(false);
                        let paragraphs = s
                            .get("paragraphs")
                            .and_then(Value::as_array)
                            .map(|pa| pa.iter().filter_map(Value::as_i64).collect())
                            .unwrap_or_default();
                        out.push(ShapeInfo {
                            spid,
                            is_sp,
                            paragraphs,
                        });
                    }
                }
            }
            out
        };

        let mut timeline = Timeline::new();
        if let Some(rev) = motion
            .and_then(|m| m.get("reveal"))
            .and_then(Value::as_array)
        {
            for target in rev {
                if let Some(t) = target.as_str() {
                    let eids = motion_targets(elements, t, false);
                    let shapes = parse_shapes(eids);
                    timeline.reveal(&shapes);
                }
            }
        }
        if let Some(emph) = motion
            .and_then(|m| m.get("emphasize"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let eids = motion_targets(elements, emph, true);
            let shapes = parse_shapes(eids);
            timeline.emphasize(&shapes);
        }

        let timing_xml = if !timeline.clicks.is_empty() {
            build_steps += timeline.clicks.len() as i64;
            animated_slides += 1;
            Some(timeline.xml())
        } else {
            None
        };

        per_slide.push(json!({
            "continues": continues,
            "morph_shared_ids": morph_shared_ids,
            "transition_xml": transition_xml,
            "timing_xml": timing_xml,
        }));
    }

    json!({
        "slides": per_slide,
        "summary": {
            "fadeTransitions": fade_transitions,
            "morphTransitions": morph_transitions,
            "buildSteps": build_steps,
            "animatedSlides": animated_slides,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn motion_targets_and_validate_page_motion_enforce_schema_and_detect_duplicates() {
        let elements = vec![
            json!({"elementId": "title"}),
            json!({"elementId": "kpi--value"}),
            json!({"elementId": "kpi--label"}),
            json!({"elementId": "bullets"}),
        ];

        assert_eq!(motion_targets(&elements, "title", false), vec!["title"]);
        // Emphasis on a component focuses its `--value` element; reveal targets all parts.
        assert_eq!(motion_targets(&elements, "kpi", true), vec!["kpi--value"]);
        assert_eq!(
            motion_targets(&elements, "kpi", false),
            vec!["kpi--value", "kpi--label"]
        );

        assert!(validate_page_motion(
            &json!({"reveal": ["kpi", "bullets"], "emphasize": "kpi", "continues": true}),
            &elements,
            "page 1"
        )
        .is_empty());

        let errs = validate_page_motion(
            &json!({
                "bogus": 1,
                "reveal": ["kpi", "kpi--value", "ghost"],
                "emphasize": "missing",
                "continues": "yes"
            }),
            &elements,
            "page 2",
        );
        let joined = errs.join("\n");
        assert!(joined.contains("unknown key 'bogus'"), "{joined}");
        assert!(
            joined.contains("'kpi--value' is revealed twice"),
            "{joined}"
        );
        assert!(
            joined.contains("no element or component 'ghost'"),
            "{joined}"
        );
        assert!(
            joined.contains("no element or component 'missing'"),
            "{joined}"
        );
        assert!(joined.contains("continues: must be boolean"), "{joined}");
    }

    #[test]
    fn build_deck_motion_plan_generates_valid_ooxml_transitions_morph_and_paragraph_timing() {
        let slides = vec![
            json!({
                "elements": [{"elementId": "hero"}, {"elementId": "bullets"}],
                "shapes_by_id": {
                    "hero": [{"spid": 2, "is_sp": true, "paragraphs": [0]}],
                    "bullets": [{"spid": 3, "is_sp": true, "paragraphs": [0, 1]}]
                },
                "motion": {"reveal": ["bullets"], "emphasize": "hero"}
            }),
            json!({
                "elements": [{"elementId": "hero"}],
                "shapes_by_id": {
                    "hero": [{"spid": 4, "is_sp": true, "paragraphs": [0]}]
                },
                "motion": {"continues": true}
            }),
        ];

        let plan = build_deck_motion_plan(&slides, true);
        assert_eq!(plan["summary"]["fadeTransitions"], json!(1));
        assert_eq!(plan["summary"]["morphTransitions"], json!(1));
        assert_eq!(plan["summary"]["animatedSlides"], json!(1));
        // 2 bullet paragraphs + 1 emphasize click = 3 build steps.
        assert_eq!(plan["summary"]["buildSteps"], json!(3));
        assert_eq!(plan["slides"][1]["continues"], json!(true));
        assert_eq!(plan["slides"][1]["morph_shared_ids"], json!(["hero"]));

        // Generated transition and timing XML fragments parse cleanly under strict XML parser.
        let t0 = plan["slides"][0]["transition_xml"]
            .as_str()
            .expect("fade xml");
        let t1 = plan["slides"][1]["transition_xml"]
            .as_str()
            .expect("morph xml");
        let timing0 = plan["slides"][0]["timing_xml"]
            .as_str()
            .expect("timing xml");
        super::super::ooxml::parse_xml_strict(t0.as_bytes()).expect("valid fade xml");
        super::super::ooxml::parse_xml_strict(t1.as_bytes()).expect("valid morph xml");
        super::super::ooxml::parse_xml_strict(timing0.as_bytes()).expect("valid timing xml");
        assert!(t1.contains("morph option=\"byObject\""), "{t1}");
        assert!(timing0.contains("build=\"p\""), "{timing0}");
    }
}
