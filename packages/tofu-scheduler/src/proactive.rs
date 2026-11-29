//! Pure predicate/LLM reconciliation state machine, ported from
//! `lib/scheduler/_shared.py`.

#[derive(Clone, Debug, Default)]
pub struct Predicate {
    pub matched: Option<bool>,
    pub exit_code: i64,
    pub error_note: String,
}

#[derive(Clone, Debug)]
pub struct Outcome {
    pub authoritative_ready: bool,
    pub tier: String,
    pub new_kind: String,
    pub new_streak: i64,
    pub new_fallback_streak: i64,
    pub predicate_matched: i64,
    pub llm_agreed: i64,
    pub fallback_to_llm: bool,
    pub promoted: bool,
    pub demoted: bool,
    pub note: String,
}

fn matched_col(matched: Option<bool>) -> i64 {
    match matched {
        Some(true) => 1,
        Some(false) => 0,
        None => -1,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn reconcile(
    kind: &str,
    predicate: Option<&Predicate>,
    llm_ready: Option<bool>,
    llm_available: bool,
    current_streak: i64,
    fallback_streak: i64,
    promotion_threshold: i64,
    fallback_threshold: i64,
    allow_promotion: bool,
    allow_demotion: bool,
) -> Outcome {
    if kind == "code" {
        let matched = predicate.and_then(|item| item.matched);
        if matched.is_none() {
            let new_fallback = fallback_streak + 1;
            let demote = allow_demotion && new_fallback >= fallback_threshold;
            let note = format!(
                "predicate ambiguous ({}); {}",
                predicate.map_or("no result", |item| item.error_note.as_str()),
                if demote {
                    "demoting to hybrid for LLM re-check".to_owned()
                } else {
                    format!("waiting (ambiguity {new_fallback}/{fallback_threshold})")
                }
            );
            return Outcome {
                authoritative_ready: false,
                tier: "code".to_owned(),
                new_kind: if demote { "hybrid" } else { "code" }.to_owned(),
                new_streak: 0,
                new_fallback_streak: if demote { 0 } else { new_fallback },
                predicate_matched: -1,
                llm_agreed: -1,
                fallback_to_llm: true,
                promoted: false,
                demoted: demote,
                note,
            };
        }
        let matched = matched.unwrap();
        return Outcome {
            authoritative_ready: matched,
            tier: "code".to_owned(),
            new_kind: "code".to_owned(),
            new_streak: current_streak,
            new_fallback_streak: 0,
            predicate_matched: matched_col(Some(matched)),
            llm_agreed: -1,
            fallback_to_llm: false,
            promoted: false,
            demoted: false,
            note: format!(
                "predicate {} (exit={})",
                if matched { "matched" } else { "no match" },
                predicate.map_or(-1, |item| item.exit_code)
            ),
        };
    }
    if kind != "hybrid" {
        return Outcome {
            authoritative_ready: llm_available && llm_ready.unwrap_or(false),
            tier: "llm".to_owned(),
            new_kind: "llm".to_owned(),
            new_streak: current_streak,
            new_fallback_streak: fallback_streak,
            predicate_matched: -1,
            llm_agreed: -1,
            fallback_to_llm: false,
            promoted: false,
            demoted: false,
            note: "llm decision".to_owned(),
        };
    }
    let matched = predicate.and_then(|item| item.matched);
    let authoritative = llm_available && llm_ready.unwrap_or(false);
    if !llm_available || matched.is_none() {
        let note = if !llm_available {
            "cannot reconcile (LLM unparsed)".to_owned()
        } else {
            format!(
                "predicate ambiguous ({}); streak reset",
                predicate.map_or("?", |item| item.error_note.as_str())
            )
        };
        return Outcome {
            authoritative_ready: authoritative,
            tier: "llm".to_owned(),
            new_kind: "hybrid".to_owned(),
            new_streak: 0,
            new_fallback_streak: fallback_streak,
            predicate_matched: matched_col(matched),
            llm_agreed: -1,
            fallback_to_llm: false,
            promoted: false,
            demoted: false,
            note,
        };
    }
    let predicate_ready = matched.unwrap();
    let agreed = predicate_ready == authoritative;
    let new_streak = if agreed { current_streak + 1 } else { 0 };
    let promote = allow_promotion && agreed && new_streak >= promotion_threshold;
    Outcome {
        authoritative_ready: authoritative,
        tier: "llm".to_owned(),
        new_kind: if promote { "code" } else { "hybrid" }.to_owned(),
        new_streak,
        new_fallback_streak: 0,
        predicate_matched: matched_col(Some(predicate_ready)),
        llm_agreed: if agreed { 1 } else { 0 },
        fallback_to_llm: false,
        promoted: promote,
        demoted: false,
        note: format!(
            "predicate {} with LLM (streak {new_streak}/{promotion_threshold}){}",
            if agreed { "agrees" } else { "disagrees" },
            if promote { " → PROMOTED to code" } else { "" }
        ),
    }
}

pub fn derive_condition_kind(check_instruction: &str, condition_command: &str) -> &'static str {
    let has_command = !condition_command.trim().is_empty();
    let has_instruction = !check_instruction.trim().is_empty();
    if has_command && has_instruction {
        "hybrid"
    } else if has_command {
        "code"
    } else {
        "llm"
    }
}

pub fn derive_scheduled_condition_kind(task_type: &str, condition_command: &str) -> &'static str {
    if task_type == "agent" && !condition_command.trim().is_empty() {
        "code"
    } else {
        "llm"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_tier_ambiguity_demotes_at_the_threshold() {
        let predicate = Predicate {
            matched: None,
            exit_code: -1,
            error_note: "timeout".into(),
        };
        let outcome = reconcile(
            "code",
            Some(&predicate),
            None,
            false,
            0,
            2,
            3,
            3,
            true,
            true,
        );
        assert!(outcome.demoted);
        assert_eq!(outcome.new_kind, "hybrid");
        assert_eq!(outcome.new_fallback_streak, 0);
    }

    #[test]
    fn hybrid_agreement_promotes_only_at_threshold() {
        let predicate = Predicate {
            matched: Some(true),
            exit_code: 0,
            error_note: String::new(),
        };
        let outcome = reconcile(
            "hybrid",
            Some(&predicate),
            Some(true),
            true,
            2,
            0,
            3,
            3,
            true,
            true,
        );
        assert!(outcome.promoted);
        assert_eq!(outcome.new_kind, "code");
        assert_eq!(outcome.new_streak, 3);
    }

    #[test]
    fn condition_kind_derivation_matches_the_contract() {
        assert_eq!(derive_condition_kind("check", "cmd"), "hybrid");
        assert_eq!(derive_condition_kind("", "cmd"), "code");
        assert_eq!(derive_condition_kind("check", ""), "llm");
        assert_eq!(derive_scheduled_condition_kind("agent", " cmd "), "code");
        assert_eq!(derive_scheduled_condition_kind("prompt", "cmd"), "llm");
    }
}
