use crate::common::{py_round, py_str_or_empty};
use crate::slides::pptd::py_repr_str;
use serde_json::{json, Value};
use std::collections::HashSet;

pub const SHOT_CONTRACT_VERSION: &str = "motion-shot-v1";

pub struct ShotRecipe {
    pub id: &'static str,
    pub role: &'static str,
    pub craft_role: &'static str,
    pub motion_family: &'static str,
    pub energy: i64,
    pub duration_s: [f64; 2],
    pub phases: i64,
    pub qa_progresses: &'static [f64],
    pub hold_s: f64,
    pub rule: &'static str,
    pub triggers: &'static [&'static str],
    pub constraints: &'static [&'static str],
}

pub const SHOT_RECIPES: &[ShotRecipe] = &[
    ShotRecipe {
        id: "hook-counter-burst",
        role: "hook",
        craft_role: "opening-hook",
        motion_family: "metric-impact",
        energy: 5,
        duration_s: [3.0, 5.0],
        phases: 4,
        qa_progresses: &[0.05, 0.46, 0.78, 0.94],
        hold_s: 0.6,
        rule: "Open on one oversized proof point, then burst supporting evidence around it; establish value before explanation.",
        triggers: &["数据", "数字", "价格", "性能", "增长", "下降", "%", "metric", "number", "price", "faster"],
        constraints: &[
            "one dominant truthful number",
            "supporting evidence must not invent data",
            "resolved number remains readable during the hold",
        ],
    },
    ShotRecipe {
        id: "takeover-ticker-displace",
        role: "hook",
        craft_role: "takeover",
        motion_family: "kinetic-type",
        energy: 5,
        duration_s: [5.0, 8.0],
        phases: 4,
        qa_progresses: &[0.06, 0.48, 0.79, 0.94],
        hold_s: 0.7,
        rule: "Build a controlled phrase ticker, then let one subject displace it and own the frame; the takeover must advance the story.",
        triggers: &["口号", "宣言", "一句话", "品牌", "tagline", "phrase", "takeover", "reveal"],
        constraints: &[
            "few short phrases only",
            "takeover subject visibly displaces the setup",
            "do not repeat the same tagline later",
        ],
    },
    ShotRecipe {
        id: "problem-mockup-overwhelm",
        role: "problem",
        craft_role: "problem",
        motion_family: "card-accumulation",
        energy: 3,
        duration_s: [4.0, 6.0],
        phases: 4,
        qa_progresses: &[0.08, 0.52, 0.8, 0.94],
        hold_s: 0.55,
        rule: "Show the concrete pain first, using controlled accumulation and one overwhelmed focal object instead of generic text.",
        triggers: &["问题", "痛点", "复杂", "繁琐", "拥堵", "overwhelm", "problem", "too many", "fragmented"],
        constraints: &[
            "accumulation stays legible at its peak",
            "one focal victim anchors the problem",
            "the scene resolves instead of ending in clutter",
        ],
    },
    ShotRecipe {
        id: "concept-demo-decode-pan",
        role: "mechanism",
        craft_role: "concept-demo",
        motion_family: "causal-camera",
        energy: 3,
        duration_s: [6.0, 10.0],
        phases: 4,
        qa_progresses: &[0.07, 0.5, 0.79, 0.94],
        hold_s: 0.65,
        rule: "Reveal a mechanism in spatial stages: input, transformation, output. Camera movement must follow the causal chain.",
        triggers: &["原理", "机制", "如何", "输入", "输出", "decode", "mechanism", "how", "pipeline"],
        constraints: &[
            "input, transformation and output are all visible",
            "camera follows causality rather than wandering",
            "final state explains the claim without narration",
        ],
    },
    ShotRecipe {
        id: "demo-page-scroll-spotlight",
        role: "mechanism",
        craft_role: "demo",
        motion_family: "product-demo",
        energy: 3,
        duration_s: [5.0, 9.0],
        phases: 4,
        qa_progresses: &[0.06, 0.5, 0.8, 0.95],
        hold_s: 0.7,
        rule: "Use a real product or page view, travel to the claimed feature and hold on the exact visible evidence.",
        triggers: &["界面", "页面", "功能", "操作", "产品演示", "page", "screen", "feature", "demo", "scroll"],
        constraints: &[
            "real interface evidence is preferred",
            "camera lands on the exact feature being discussed",
            "text remains sharp at the closest camera position",
        ],
    },
    ShotRecipe {
        id: "metric-video-text-pivot",
        role: "evidence",
        craft_role: "metric",
        motion_family: "evidence-pivot",
        energy: 4,
        duration_s: [5.0, 8.0],
        phases: 4,
        qa_progresses: &[0.07, 0.53, 0.8, 0.94],
        hold_s: 0.65,
        rule: "Let one truthful metric dominate, then pivot to the visual evidence that explains it. Never decorate invented data.",
        triggers: &["数据", "结果", "实验", "提升", "下降", "%", "metric", "benchmark", "result", "accuracy"],
        constraints: &[
            "metric is cited and truthful",
            "visual evidence supports the same metric",
            "number and unit remain readable together",
        ],
    },
    ShotRecipe {
        id: "proof-logo-chain",
        role: "evidence",
        craft_role: "social-proof",
        motion_family: "social-proof-chain",
        energy: 4,
        duration_s: [6.0, 10.0],
        phases: 5,
        qa_progresses: &[0.06, 0.5, 0.8, 0.95],
        hold_s: 0.7,
        rule: "Thread one proof claim through a small chain of recognisable sources or adopters, then resolve on the supported conclusion.",
        triggers: &["用户", "伙伴", "客户", "生态", "排名", "采用", "users", "trusted", "partner", "social proof"],
        constraints: &[
            "every logo or source is authentic",
            "the chain has one readable direction",
            "proof resolves into a claim, not a logo wall",
        ],
    },
    ShotRecipe {
        id: "comparison-split-cards",
        role: "comparison",
        craft_role: "comparison",
        motion_family: "split-comparison",
        energy: 4,
        duration_s: [4.0, 6.0],
        phases: 3,
        qa_progresses: &[0.06, 0.5, 0.79, 0.94],
        hold_s: 0.65,
        rule: "Use one shared baseline and a legible before/after split; animate the delta, not two unrelated card entrances.",
        triggers: &["对比", "相比", "之前", "之后", "差异", "versus", " vs ", "before", "after", "compare"],
        constraints: &[
            "both sides share a baseline and scale",
            "the meaningful delta is visually explicit",
            "labels cannot swap sides during motion",
        ],
    },
    ShotRecipe {
        id: "workflow-approve-press",
        role: "implication",
        craft_role: "workflow",
        motion_family: "tactile-workflow",
        energy: 3,
        duration_s: [4.0, 6.0],
        phases: 4,
        qa_progresses: &[0.08, 0.5, 0.8, 0.94],
        hold_s: 0.65,
        rule: "Stage a real workflow state change and make the consequence visible; avoid a generic dashboard with decorative widgets.",
        triggers: &["流程", "审批", "确认", "完成", "交付", "workflow", "approve", "press", "step"],
        constraints: &[
            "the interaction causes a visible state change",
            "cursor and target make physical contact",
            "resolved state is held long enough to verify",
        ],
    },
    ShotRecipe {
        id: "messaging-multi-phrase",
        role: "implication",
        craft_role: "messaging",
        motion_family: "kinetic-type",
        energy: 3,
        duration_s: [7.0, 8.0],
        phases: 3,
        qa_progresses: &[0.06, 0.46, 0.8, 0.95],
        hold_s: 0.8,
        rule: "Sequence a small number of short phrases around one visual anchor; narration and on-screen copy must not duplicate.",
        triggers: &["意味着", "带来", "让", "从此", "价值", "message", "phrase", "statement", "benefit"],
        constraints: &[
            "phrases are short and non-duplicative",
            "one visual anchor persists across phrase changes",
            "last phrase receives a clean reading hold",
        ],
    },
    ShotRecipe {
        id: "brand-reveal-assemble-zoom",
        role: "cta",
        craft_role: "brand-reveal",
        motion_family: "brand-resolve",
        energy: 4,
        duration_s: [4.0, 6.0],
        phases: 5,
        qa_progresses: &[0.06, 0.52, 0.76, 0.95],
        hold_s: 1.0,
        rule: "Resolve the film by assembling its established motif into one clear takeaway or mark, then hold long enough to read.",
        triggers: &["品牌", "标识", "名称", "发布", "brand", "logo", "reveal", "launch"],
        constraints: &[
            "reuse a motif established earlier in the film",
            "brand or takeaway lands only once",
            "final lockup is completely still for the hold",
        ],
    },
    ShotRecipe {
        id: "cta-orbit-collapse",
        role: "cta",
        craft_role: "cta",
        motion_family: "orbit-cta",
        energy: 5,
        duration_s: [5.0, 8.0],
        phases: 5,
        qa_progresses: &[0.05, 0.5, 0.79, 0.95],
        hold_s: 0.85,
        rule: "Orbit a deliberately small set of possibilities, then collapse them into one action or product truth.",
        triggers: &["全部", "多种", "选择", "生态", "探索", "categories", "versatile", "orbit", "generate"],
        constraints: &[
            "orbiting items remain individually recognisable",
            "collapse target is the single CTA",
            "ambient orbit uses deterministic finite motion",
        ],
    },
    ShotRecipe {
        id: "cta-morph-press",
        role: "cta",
        craft_role: "cta",
        motion_family: "tactile-cta",
        energy: 4,
        duration_s: [4.0, 6.0],
        phases: 4,
        qa_progresses: &[0.07, 0.5, 0.78, 0.95],
        hold_s: 0.9,
        rule: "Morph the established subject into one action target, then make one tactile press resolve the film.",
        triggers: &["立即", "现在", "开始", "预约", "了解", "cta", "click", "start", "try", "book"],
        constraints: &[
            "morph preserves a visible shared anchor",
            "only one final action competes for attention",
            "press completes before the final hold",
        ],
    },
];

pub fn find_recipe(id: &str) -> Option<&'static ShotRecipe> {
    SHOT_RECIPES.iter().find(|r| r.id == id)
}

fn scene_blob(scene: &Value) -> String {
    ["text", "on_screen", "visual"]
        .iter()
        .map(|k| py_str_or_empty(scene.get(*k)))
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub fn choose_shot_recipe(
    scene: &Value,
    role: &str,
    index: i64,
    previous_recipe: &str,
    previous_family: &str,
) -> String {
    let explicit_raw = py_str_or_empty(scene.get("shot_recipe"));
    let explicit = if explicit_raw.trim().is_empty() {
        py_str_or_empty(scene.get("blueprint"))
    } else {
        explicit_raw
    }
    .trim()
    .to_ascii_lowercase();
    if let Some(spec) = find_recipe(&explicit) {
        if spec.role == role {
            return explicit;
        }
    }
    let candidates: Vec<&ShotRecipe> = SHOT_RECIPES.iter().filter(|r| r.role == role).collect();
    if candidates.is_empty() {
        return String::new();
    }
    let blob = scene_blob(scene);
    let n = candidates.len() as i64;
    let idx_shift = (index - 1).max(0);
    let mut best: Option<(i64, i64, &str)> = None;
    for (order, candidate) in candidates.iter().enumerate() {
        let trigger_hits = candidate
            .triggers
            .iter()
            .filter(|t| !t.is_empty() && blob.contains(*t))
            .count() as i64;
        let mut score = trigger_hits * 6;
        if !previous_family.is_empty() {
            score += if candidate.motion_family != previous_family {
                4
            } else {
                -10
            };
        }
        if candidate.id == previous_recipe {
            score -= 3;
        }
        let tie = -((order as i64) - idx_shift).rem_euclid(n.max(1));
        let key = (score, tie, candidate.id);
        if best.is_none_or(|b| key > b) {
            best = Some(key);
        }
    }
    best.map(|(_, _, id)| id.to_string()).unwrap_or_default()
}

fn progresses_valid(points: &[f64]) -> bool {
    if points.len() != 3 && points.len() != 4 {
        return false;
    }
    if points.iter().any(|p| !p.is_finite()) {
        return false;
    }
    let mut sorted = points.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    if sorted != points || points[0] <= 0.0 || points[points.len() - 1] >= 1.0 {
        return false;
    }
    let mut uniq: HashSet<u64> = HashSet::new();
    points.iter().all(|p| uniq.insert(p.to_bits()))
}

fn parse_progresses(v: Option<&Value>) -> Option<Vec<f64>> {
    let arr = v?.as_array()?;
    if arr.len() != 3 && arr.len() != 4 {
        return None;
    }
    let mut pts = Vec::with_capacity(arr.len());
    for item in arr {
        let f = match item {
            Value::Number(n) => n.as_f64()?,
            Value::String(s) => s.trim().parse::<f64>().ok()?,
            Value::Bool(true) => 1.0,
            Value::Bool(false) => 0.0,
            _ => return None,
        };
        pts.push(f);
    }
    Some(pts)
}

fn normalise_progresses(v: Option<&Value>, fallback: &[f64]) -> Vec<f64> {
    if let Some(pts) = parse_progresses(v) {
        let rounded: Vec<f64> = pts.into_iter().map(|p| py_round(p, 4)).collect();
        if progresses_valid(&rounded) {
            return rounded;
        }
    }
    fallback.to_vec()
}

fn positive_float(v: Option<&Value>, fallback: f64) -> f64 {
    let parsed = match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(Value::Bool(true)) => Some(1.0),
        Some(Value::Bool(false)) => Some(0.0),
        _ => None,
    };
    match parsed {
        Some(x) if x > 0.0 && x.is_finite() => x,
        _ => fallback,
    }
}

pub fn normalise_shot_contract(
    scene_in: &Value,
    role: &str,
    index: i64,
    previous_recipe: &str,
    previous_family: &str,
) -> Value {
    let mut scene = scene_in.clone();
    if role == "credits" {
        let qa = normalise_progresses(scene.get("qa_progresses"), &[0.1, 0.55, 0.8, 0.95]);
        let hold = positive_float(scene.get("hold_s"), 0.8).max(0.8);
        if let Some(obj) = scene.as_object_mut() {
            obj.insert(
                "shot_contract_version".to_string(),
                json!(SHOT_CONTRACT_VERSION),
            );
            obj.insert("shot_recipe".to_string(), json!(""));
            obj.insert("blueprint".to_string(), json!(""));
            obj.insert("motion_family".to_string(), json!("credits"));
            obj.insert("shot_energy".to_string(), json!(1));
            obj.insert("recommended_duration_s".to_string(), json!([2.5, 5.0]));
            obj.insert("recipe_phases".to_string(), json!(1));
            obj.insert("qa_progresses".to_string(), json!(qa));
            obj.insert("hold_s".to_string(), json!(hold));
            obj.insert(
                "recipe_constraints".to_string(),
                json!([
                    "source text remains readable and silent",
                    "credits do not compete with the final brand resolve",
                ]),
            );
        }
        return scene;
    }

    let name = choose_shot_recipe(&scene, role, index, previous_recipe, previous_family);
    let Some(spec) = find_recipe(&name) else {
        return scene;
    };
    let parsed_energy = match scene.get("shot_energy") {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        Some(Value::Bool(true)) => Some(1),
        Some(Value::Bool(false)) => Some(0),
        _ => None,
    };
    let energy = match parsed_energy {
        Some(e) if (1..=5).contains(&e) => e,
        _ => spec.energy,
    };
    let qa = normalise_progresses(scene.get("qa_progresses"), spec.qa_progresses);
    let hold = positive_float(scene.get("hold_s"), spec.hold_s).max(spec.hold_s);
    if let Some(obj) = scene.as_object_mut() {
        obj.insert(
            "shot_contract_version".to_string(),
            json!(SHOT_CONTRACT_VERSION),
        );
        obj.insert("shot_recipe".to_string(), json!(name));
        obj.insert("blueprint".to_string(), json!(name));
        obj.insert("motion_family".to_string(), json!(spec.motion_family));
        obj.insert("shot_energy".to_string(), json!(energy));
        obj.insert(
            "recommended_duration_s".to_string(),
            json!([spec.duration_s[0], spec.duration_s[1]]),
        );
        obj.insert("recipe_phases".to_string(), json!(spec.phases));
        obj.insert("qa_progresses".to_string(), json!(qa));
        obj.insert("hold_s".to_string(), json!(hold));
        obj.insert("recipe_constraints".to_string(), json!(spec.constraints));
    }
    scene
}

pub fn shot_contract_errors(scenes: &Value) -> Vec<String> {
    let Some(arr) = scenes.as_array().filter(|a| !a.is_empty()) else {
        return vec!["shot plan must be a non-empty list".to_string()];
    };
    let mut errors = Vec::new();
    for (idx_zero, scene) in arr.iter().enumerate() {
        let index = idx_zero + 1;
        if !scene.is_object() {
            errors.push(format!("shot #{index}: not an object"));
            continue;
        }
        let raw_id = py_str_or_empty(scene.get("id"));
        let label = if raw_id.is_empty() {
            format!("#{index}")
        } else {
            raw_id
        };
        if scene.get("shot_contract_version").and_then(Value::as_str) != Some(SHOT_CONTRACT_VERSION)
        {
            errors.push(format!(
                "shot {label}: missing current shot contract version"
            ));
        }
        let role = py_str_or_empty(scene.get("narrative_role"));
        let name = py_str_or_empty(scene.get("shot_recipe"));
        if role == "credits" {
            if !name.is_empty() {
                errors.push(format!("shot {label}: credits must not claim a recipe"));
            }
            continue;
        }
        let Some(spec) = find_recipe(&name) else {
            errors.push(format!(
                "shot {label}: unknown shot_recipe {}",
                py_repr_str(&name)
            ));
            continue;
        };
        if spec.role != role {
            let role_label = if role.is_empty() {
                "an unspecified role"
            } else {
                &role
            };
            errors.push(format!(
                "shot {label}: recipe {} is for {}, not {role_label}",
                py_repr_str(&name),
                spec.role
            ));
        }
        if scene.get("blueprint").and_then(Value::as_str) != Some(name.as_str()) {
            errors.push(format!("shot {label}: blueprint/shot_recipe drift"));
        }
        if scene.get("motion_family").and_then(Value::as_str) != Some(spec.motion_family) {
            errors.push(format!("shot {label}: motion_family drift"));
        }
        if !parse_progresses(scene.get("qa_progresses")).is_some_and(|p| progresses_valid(&p)) {
            errors.push(format!("shot {label}: invalid qa_progresses"));
        }
    }
    errors
}

pub fn shot_plan_findings(scenes: &[Value]) -> Vec<Value> {
    let mut findings = Vec::new();
    let mut previous: Option<&Value> = None;
    let mut energy_run: Vec<i64> = Vec::new();
    for scene in scenes {
        if !scene.is_object()
            || scene.get("narrative_role").and_then(Value::as_str) == Some("credits")
        {
            continue;
        }
        if let Some(prev) = previous {
            if scene.get("motion_family") == prev.get("motion_family") {
                let fam = scene.get("motion_family").unwrap_or(&Value::Null);
                let fam_repr = match fam {
                    Value::String(s) => py_repr_str(s),
                    _ => crate::slides::pptd::py_repr(fam),
                };
                findings.push(json!({
                    "scene_id": scene.get("id").cloned().unwrap_or(Value::Null),
                    "issue": format!("adjacent shots repeat motion family {fam_repr}"),
                    "fix": "choose a semantically valid recipe from another motion family or document why repetition is intentional",
                }));
            }
        }
        let energy = scene
            .get("shot_energy")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if energy_run.last().is_some_and(|&prev_e| prev_e != energy) {
            energy_run.clear();
        }
        energy_run.push(energy);
        if energy_run.len() == 3 {
            findings.push(json!({
                "scene_id": scene.get("id").cloned().unwrap_or(Value::Null),
                "issue": format!("three consecutive shots hold energy {energy}/5"),
                "fix": "introduce a breath or escalation so the film has an energy curve instead of a flat montage",
            }));
        }
        previous = Some(scene);
    }
    findings
}

pub fn shot_recipe_catalog() -> Vec<Value> {
    SHOT_RECIPES
        .iter()
        .map(|spec| {
            json!({
                "id": spec.id,
                "contract_version": SHOT_CONTRACT_VERSION,
                "role": spec.role,
                "craft_role": spec.craft_role,
                "motion_family": spec.motion_family,
                "energy": spec.energy,
                "duration_s": [spec.duration_s[0], spec.duration_s[1]],
                "phases": spec.phases,
                "qa_progresses": spec.qa_progresses,
                "hold_s": spec.hold_s,
                "rule": spec.rule,
                "constraints": spec.constraints,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choose_normalise_and_validate_shot_contracts_enforce_role_and_pacing_invariants() {
        let hook = normalise_shot_contract(
            &json!({"id": "s1", "narrative_role": "hook", "text": "性能提升 42%"}),
            "hook",
            1,
            "",
            "",
        );
        assert_eq!(hook["shot_recipe"], json!("hook-counter-burst"));
        assert_eq!(hook["shot_contract_version"], json!(SHOT_CONTRACT_VERSION));

        let credits = normalise_shot_contract(
            &json!({"id": "s2", "narrative_role": "credits"}),
            "credits",
            2,
            "",
            "",
        );
        assert_eq!(credits["shot_recipe"], json!(""));
        assert!(shot_contract_errors(&json!([hook.clone(), credits])).is_empty());

        // Mismatched role/recipe, drift, and unsorted qa_progresses are rejected.
        let broken = json!([{
            "id": "bad",
            "shot_contract_version": SHOT_CONTRACT_VERSION,
            "narrative_role": "problem",
            "shot_recipe": "hook-counter-burst",
            "blueprint": "other",
            "motion_family": "wrong",
            "qa_progresses": [0.8, 0.2, 0.9]
        }]);
        let errs = shot_contract_errors(&broken).join("\n");
        assert!(errs.contains("is for hook, not problem"), "{errs}");
        assert!(errs.contains("blueprint/shot_recipe drift"), "{errs}");
        assert!(errs.contains("motion_family drift"), "{errs}");
        assert!(errs.contains("invalid qa_progresses"), "{errs}");

        // Adjacent same motion family and 3-shot flat energy run surface findings.
        let findings = shot_plan_findings(&[
            json!({"id": "a", "narrative_role": "hook", "motion_family": "kinetic-type", "shot_energy": 4}),
            json!({"id": "b", "narrative_role": "mechanism", "motion_family": "kinetic-type", "shot_energy": 4}),
            json!({"id": "c", "narrative_role": "cta", "motion_family": "tactile-cta", "shot_energy": 4}),
        ]);
        assert_eq!(findings.len(), 2);
        assert!(findings[0]["issue"]
            .as_str()
            .unwrap()
            .contains("repeat motion family"));
        assert!(findings[1]["issue"]
            .as_str()
            .unwrap()
            .contains("three consecutive shots hold energy 4/5"));
    }
}
