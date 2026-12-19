//! Deterministic figure-depth audit rules.
//!
//! Pure domain rules: every threshold (box ranges, label character budget) is
//! either a caller-supplied input or an explicit structural requirement of the
//! role. Missing inputs become `unknowns`, never guesses.

use serde::{Deserialize, Serialize};

/// Purpose of a figure; determines which depth requirements apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FigureRole {
    /// Conceptual hero figure (illustrative example of the central idea).
    ConceptHero,
    /// Method diagram (pipeline / architecture).
    MethodDiagram,
    /// Result chart (quantitative outcome figure).
    ResultChart,
    /// Any other figure role.
    Other,
}

/// Severity of a rule finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// A required structural property is violated.
    Error,
    /// A caller-supplied presentation budget is exceeded.
    Warning,
}

/// Caller-supplied facts about one figure. Any `None` field is unknown, not false.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FigureAuditInput {
    pub role: FigureRole,
    #[serde(default)]
    pub box_count: Option<usize>,
    #[serde(default)]
    pub concrete_examples: Option<usize>,
    #[serde(default)]
    pub has_quantitative_values: Option<bool>,
    #[serde(default)]
    pub labels: Vec<String>,
    /// Character budget per label, supplied by the caller (never hardcoded here).
    #[serde(default)]
    pub label_budget_chars: Option<usize>,
    #[serde(default)]
    pub is_decorative_only: bool,
}

/// One deterministic rule violation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub code: String,
    pub severity: Severity,
    pub detail: String,
}

/// Audit verdict for one figure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FigureAudit {
    pub role: FigureRole,
    pub findings: Vec<Finding>,
    pub unknowns: Vec<String>,
}

const CODE_BOX_COUNT_OUT_OF_RANGE: &str = "box_count_out_of_range";
const CODE_MISSING_CONCRETE_EXAMPLES: &str = "missing_concrete_examples";
const CODE_METHOD_DIAGRAM_NO_BOXES: &str = "method_diagram_no_boxes";
const CODE_RESULT_CHART_NOT_QUANTITATIVE: &str = "result_chart_not_quantitative";
const CODE_DECORATIVE_ONLY: &str = "decorative_only";
const CODE_LABEL_OVER_BUDGET: &str = "label_over_budget";

fn finding(code: &str, severity: Severity, detail: String) -> Finding {
    Finding {
        code: code.to_string(),
        severity,
        detail,
    }
}

/// Audit one figure against the deterministic depth rules.
///
/// Rules:
/// - `ConceptHero`: needs `concrete_examples >= 1` and `box_count` in `3..=6`.
/// - `MethodDiagram`: needs `box_count >= 1`.
/// - `ResultChart`: needs `has_quantitative_values == Some(true)`.
/// - `Other`: only the decorative and label rules apply.
/// - Every role: `is_decorative_only` is a finding; any label longer than the
///   caller-supplied `label_budget_chars` is a finding.
/// - A missing input (`None`) produces an unknown, never a guess.
pub fn audit_figure_depth(input: &FigureAuditInput) -> FigureAudit {
    let mut findings = Vec::new();
    let mut unknowns = Vec::new();

    match input.role {
        FigureRole::ConceptHero => {
            match input.box_count {
                None => unknowns.push("box_count".to_string()),
                Some(n) if !(3..=6).contains(&n) => findings.push(finding(
                    CODE_BOX_COUNT_OUT_OF_RANGE,
                    Severity::Error,
                    format!("concept_hero box_count {n} is outside 3..=6"),
                )),
                Some(_) => {}
            }
            match input.concrete_examples {
                None => unknowns.push("concrete_examples".to_string()),
                Some(0) => findings.push(finding(
                    CODE_MISSING_CONCRETE_EXAMPLES,
                    Severity::Error,
                    "concept_hero requires at least 1 concrete example".to_string(),
                )),
                Some(_) => {}
            }
        }
        FigureRole::MethodDiagram => match input.box_count {
            None => unknowns.push("box_count".to_string()),
            Some(0) => findings.push(finding(
                CODE_METHOD_DIAGRAM_NO_BOXES,
                Severity::Error,
                "method_diagram requires box_count >= 1".to_string(),
            )),
            Some(_) => {}
        },
        FigureRole::ResultChart => match input.has_quantitative_values {
            None => unknowns.push("has_quantitative_values".to_string()),
            Some(false) => findings.push(finding(
                CODE_RESULT_CHART_NOT_QUANTITATIVE,
                Severity::Error,
                "result_chart requires quantitative values".to_string(),
            )),
            Some(true) => {}
        },
        FigureRole::Other => {}
    }

    if input.is_decorative_only {
        findings.push(finding(
            CODE_DECORATIVE_ONLY,
            Severity::Error,
            "figure is decorative only and carries no substantive content".to_string(),
        ));
    }

    if !input.labels.is_empty() {
        match input.label_budget_chars {
            None => unknowns.push("label_budget_chars".to_string()),
            Some(budget) => {
                for label in &input.labels {
                    let chars = label.chars().count();
                    if chars > budget {
                        findings.push(finding(
                            CODE_LABEL_OVER_BUDGET,
                            Severity::Warning,
                            format!("label of {chars} chars exceeds budget of {budget} chars"),
                        ));
                    }
                }
            }
        }
    }

    FigureAudit {
        role: input.role,
        findings,
        unknowns,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(role: FigureRole) -> FigureAuditInput {
        FigureAuditInput {
            role,
            box_count: None,
            concrete_examples: None,
            has_quantitative_values: None,
            labels: Vec::new(),
            label_budget_chars: None,
            is_decorative_only: false,
        }
    }

    #[test]
    fn concept_hero_complete_passes_and_missing_fields_are_reported() {
        let complete = FigureAuditInput {
            box_count: Some(4),
            concrete_examples: Some(2),
            labels: vec!["encoder".to_string(), "decoder".to_string()],
            label_budget_chars: Some(16),
            ..input(FigureRole::ConceptHero)
        };
        let audit = audit_figure_depth(&complete);
        assert_eq!(audit.role, FigureRole::ConceptHero);
        assert!(audit.findings.is_empty(), "{:?}", audit.findings);
        assert!(audit.unknowns.is_empty(), "{:?}", audit.unknowns);

        let missing_examples = FigureAuditInput {
            box_count: Some(4),
            concrete_examples: Some(0),
            ..input(FigureRole::ConceptHero)
        };
        let audit = audit_figure_depth(&missing_examples);
        assert!(audit.unknowns.is_empty(), "{:?}", audit.unknowns);
        assert_eq!(audit.findings.len(), 1);
        assert_eq!(audit.findings[0].code, CODE_MISSING_CONCRETE_EXAMPLES);

        let unknown_fields = audit_figure_depth(&input(FigureRole::ConceptHero));
        assert!(
            unknown_fields.findings.is_empty(),
            "{:?}",
            unknown_fields.findings
        );
        assert_eq!(
            unknown_fields.unknowns,
            vec!["box_count", "concrete_examples"]
        );
    }

    #[test]
    fn result_chart_without_quantitative_values_is_a_finding() {
        let non_quantitative = FigureAuditInput {
            has_quantitative_values: Some(false),
            ..input(FigureRole::ResultChart)
        };
        let audit = audit_figure_depth(&non_quantitative);
        assert!(audit.unknowns.is_empty(), "{:?}", audit.unknowns);
        assert_eq!(audit.findings.len(), 1);
        assert_eq!(audit.findings[0].code, CODE_RESULT_CHART_NOT_QUANTITATIVE);

        let unknown = audit_figure_depth(&input(FigureRole::ResultChart));
        assert!(unknown.findings.is_empty(), "{:?}", unknown.findings);
        assert_eq!(unknown.unknowns, vec!["has_quantitative_values"]);

        let quantitative = FigureAuditInput {
            has_quantitative_values: Some(true),
            ..input(FigureRole::ResultChart)
        };
        let audit = audit_figure_depth(&quantitative);
        assert!(audit.findings.is_empty(), "{:?}", audit.findings);
        assert!(audit.unknowns.is_empty(), "{:?}", audit.unknowns);
    }

    #[test]
    fn label_over_caller_budget_is_a_finding() {
        let over_budget = FigureAuditInput {
            has_quantitative_values: Some(true),
            labels: vec!["ok".to_string(), "a label that is far too long".to_string()],
            label_budget_chars: Some(10),
            ..input(FigureRole::ResultChart)
        };
        let audit = audit_figure_depth(&over_budget);
        assert!(audit.unknowns.is_empty(), "{:?}", audit.unknowns);
        assert_eq!(audit.findings.len(), 1);
        assert_eq!(audit.findings[0].code, CODE_LABEL_OVER_BUDGET);

        let no_budget = FigureAuditInput {
            has_quantitative_values: Some(true),
            labels: vec!["x".to_string()],
            label_budget_chars: None,
            ..input(FigureRole::ResultChart)
        };
        let audit = audit_figure_depth(&no_budget);
        assert!(audit.findings.is_empty(), "{:?}", audit.findings);
        assert_eq!(audit.unknowns, vec!["label_budget_chars"]);
    }

    #[test]
    fn decorative_only_is_a_finding_for_every_role() {
        for role in [
            FigureRole::ConceptHero,
            FigureRole::MethodDiagram,
            FigureRole::ResultChart,
            FigureRole::Other,
        ] {
            let decorative = FigureAuditInput {
                box_count: Some(4),
                concrete_examples: Some(1),
                has_quantitative_values: Some(true),
                is_decorative_only: true,
                ..input(role)
            };
            let audit = audit_figure_depth(&decorative);
            assert!(
                audit
                    .findings
                    .iter()
                    .any(|f| f.code == CODE_DECORATIVE_ONLY),
                "role {role:?} findings: {:?}",
                audit.findings
            );
        }

        let other = FigureAuditInput {
            box_count: Some(0),
            has_quantitative_values: Some(false),
            ..input(FigureRole::Other)
        };
        let audit = audit_figure_depth(&other);
        assert!(audit.findings.is_empty(), "{:?}", audit.findings);
        assert!(audit.unknowns.is_empty(), "{:?}", audit.unknowns);
    }
}
