//! Adversarial Formal Theorem, Proof & Algorithm Stress-Test Audit (`tofu.paper.proof-audit/v1`).
//!
//! Catches mathematical counterexamples, missing assumptions (e.g., absolute vs. relative
//! attenuation, non-disjoint paths, single-edge vs. general-DAG shifts), and undisclosed
//! theory-to-algorithm gaps BEFORE spending full multi-model CCF-A panel rounds.
//!
//! Content-addressed by `claims_sha256` (computed exclusively over extracted formal
//! statements, proofs, and algorithm blocks) so editing unrelated narrative prose does not
//! invalidate verified proofs while changing any theorem/proof/algorithm automatically
//! marks `.tofu/proof_audit.json` stale.

#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use tofu_bytes_util::sha256_hex;

pub const PROOF_AUDIT_SCHEMA: &str = "tofu.paper.proof-audit/v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedFormalClaim {
    pub kind: String,
    pub index: usize,
    pub label: String,
    pub title: String,
    pub statement_tex: String,
    #[serde(default)]
    pub linked_proof_tex: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedFormalClaims {
    pub formal_claim_count: usize,
    pub proof_count: usize,
    pub algorithm_count: usize,
    pub claims_sha256: String,
    #[serde(default)]
    pub claims: Vec<ExtractedFormalClaim>,
    #[serde(default)]
    pub algorithms_tex: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofClaimVerdict {
    pub label: String,
    #[serde(default)]
    pub kind: String,
    pub sound: bool,
    pub counterexample_found: bool,
    #[serde(default)]
    pub counterexample: String,
    #[serde(default)]
    pub assumption_gaps: Vec<String>,
    #[serde(default)]
    pub theory_to_algorithm_gap: String,
    #[serde(default)]
    pub minimal_fix: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofAuditReceipt {
    pub schema: String,
    pub claims_sha256: String,
    pub formal_claim_count: usize,
    pub proof_count: usize,
    pub algorithm_count: usize,
    pub verifier_model: String,
    pub verifier_family: String,
    pub evaluated_at_ms: i64,
    pub all_sound: bool,
    #[serde(default)]
    pub claims: Vec<ProofClaimVerdict>,
    #[serde(default)]
    pub summary: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofAuditCoverage {
    pub active: bool,
    pub passed: bool,
    pub formal_claim_count: usize,
    pub proof_count: usize,
    pub algorithm_count: usize,
    pub claims_sha256: String,
    pub receipt_present: bool,
    pub receipt_fresh: bool,
    pub verifier_model: Option<String>,
    pub all_sound: Option<bool>,
    pub counterexample_count: usize,
    pub unsound_claim_count: usize,
    #[serde(default)]
    pub blocking_errors: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

fn strip_tex_comments(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for line in raw.lines() {
        let bytes = line.as_bytes();
        let mut cut = bytes.len();
        let mut escaped = false;
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'%' && !escaped {
                cut = i;
                break;
            }
            escaped = b == b'\\' && !escaped;
        }
        out.push_str(&line[..cut]);
        out.push('\n');
    }
    out
}

#[derive(Debug, Clone)]
struct EnvBlock {
    kind: String,
    start: usize,
    end: usize,
    body: String,
}

fn extract_named_envs(tex: &str, envs: &[&str]) -> Vec<EnvBlock> {
    let mut blocks = Vec::new();
    for &env in envs {
        let open = format!("\\begin{{{env}}}");
        let close = format!("\\end{{{env}}}");
        let mut pos = 0usize;
        while let Some(rel) = tex[pos..].find(&open) {
            let start = pos + rel;
            let body_start = start + open.len();
            let Some(end_rel) = tex[body_start..].find(&close) else {
                break;
            };
            let body_end = body_start + end_rel;
            let end = body_end + close.len();
            blocks.push(EnvBlock {
                kind: env.to_string(),
                start,
                end,
                body: tex[body_start..body_end].trim().to_string(),
            });
            pos = end;
        }
    }
    blocks.sort_by_key(|b| b.start);
    blocks
}

fn extract_optional_title(body: &str) -> String {
    let trimmed = body.trim_start();
    if !trimmed.starts_with('[') {
        return String::new();
    }
    let mut depth = 0usize;
    for (idx, ch) in trimmed.char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return trimmed[1..idx].trim().to_string();
                }
            }
            _ => {}
        }
    }
    String::new()
}

fn extract_labels(body: &str) -> Vec<String> {
    static RE_LBL: OnceLock<Regex> = OnceLock::new();
    let re = RE_LBL.get_or_init(|| Regex::new(r"\\label\{([^}]+)\}").expect("label regex"));
    re.captures_iter(body)
        .filter_map(|c| c.get(1).map(|m| m.as_str().trim().to_string()))
        .filter(|s| !s.is_empty())
        .collect()
}

fn normalize_for_hash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Return only the immediate heading/context directly preceding a `\begin{proof}` block
/// (starting at the nearest `\subsection`, `\subsubsection`, `\paragraph`, `\section`, or
/// previous `\end{proof}`), so an umbrella `\section{Proofs of A, B, C}` never hijacks
/// individual `\subsection{Proof of B}` matches.
fn immediate_proof_heading(clean: &str, proof_start: usize, prev_proof_end: usize) -> &str {
    let window_start = prev_proof_end.max(proof_start.saturating_sub(360));
    let mut safe_start = window_start;
    while safe_start < proof_start && !clean.is_char_boundary(safe_start) {
        safe_start += 1;
    }
    let slice = &clean[safe_start..proof_start];
    let mut best_rel = 0usize;
    for marker in [
        "\\subsection",
        "\\subsubsection",
        "\\paragraph",
        "\\section",
    ] {
        if let Some(idx) = slice.rfind(marker) {
            if idx > best_rel {
                best_rel = idx;
            }
        }
    }
    &slice[best_rel..]
}

/// Extract every `\begin{theorem|proposition|lemma|corollary}`, its linked `\begin{proof}`
/// (inline or in an Appendix proof subsection), and every `\begin{algorithm}` block from an
/// expanded manuscript (`main.tex` + `\input` appendix/sections).
pub fn extract_formal_claims(assembled_full_tex: &str) -> ExtractedFormalClaims {
    let clean = strip_tex_comments(assembled_full_tex);
    let claim_envs = extract_named_envs(&clean, &["theorem", "proposition", "lemma", "corollary"]);
    let proof_envs = extract_named_envs(&clean, &["proof"]);
    let alg_envs = extract_named_envs(&clean, &["algorithm", "algorithm*"]);

    let proof_headings: Vec<&str> = proof_envs
        .iter()
        .enumerate()
        .map(|(idx, p)| {
            let prev_end = if idx == 0 { 0 } else { proof_envs[idx - 1].end };
            immediate_proof_heading(&clean, p.start, prev_end)
        })
        .collect();
    let mut claimed_proofs = vec![false; proof_envs.len()];

    let mut kind_counts: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    let mut claims = Vec::with_capacity(claim_envs.len());

    for blk in &claim_envs {
        let idx = kind_counts
            .entry(blk.kind.clone())
            .and_modify(|c| *c += 1)
            .or_insert(1);
        let idx_val = *idx;
        let labels = extract_labels(&blk.body);
        let primary_label = labels
            .first()
            .cloned()
            .unwrap_or_else(|| format!("{}_{}", blk.kind, idx_val));
        let title = extract_optional_title(&blk.body);

        // Link proof by priority:
        // (1) immediately following `\begin{proof}` within 400 chars (inline proof),
        // (2) unclaimed proof whose immediate `\subsection`/`\paragraph` heading references a label,
        // (3) unclaimed proof whose body references a label.
        let mut linked_proof = String::new();
        for (p_idx, p) in proof_envs.iter().enumerate() {
            if !claimed_proofs[p_idx]
                && p.start >= blk.end
                && p.start.saturating_sub(blk.end) <= 400
            {
                let gap = &clean[blk.end..p.start];
                if !gap.contains("\\begin{theorem}")
                    && !gap.contains("\\begin{proposition}")
                    && !gap.contains("\\begin{lemma}")
                    && !gap.contains("\\begin{corollary}")
                {
                    linked_proof = p.body.clone();
                    claimed_proofs[p_idx] = true;
                    break;
                }
            }
        }
        if linked_proof.is_empty() && !labels.is_empty() {
            for (p_idx, p) in proof_envs.iter().enumerate() {
                if !claimed_proofs[p_idx]
                    && labels.iter().any(|lbl| proof_headings[p_idx].contains(lbl))
                {
                    linked_proof = p.body.clone();
                    claimed_proofs[p_idx] = true;
                    break;
                }
            }
        }
        if linked_proof.is_empty() && !labels.is_empty() {
            for (p_idx, p) in proof_envs.iter().enumerate() {
                if !claimed_proofs[p_idx] && labels.iter().any(|lbl| p.body.contains(lbl)) {
                    linked_proof = p.body.clone();
                    claimed_proofs[p_idx] = true;
                    break;
                }
            }
        }

        claims.push(ExtractedFormalClaim {
            kind: blk.kind.clone(),
            index: idx_val,
            label: primary_label,
            title,
            statement_tex: blk.body.clone(),
            linked_proof_tex: linked_proof,
        });
    }

    let algorithms_tex: Vec<String> = alg_envs.into_iter().map(|a| a.body).collect();

    let mut digest_buf = String::new();
    for c in &claims {
        digest_buf.push_str(&c.kind);
        digest_buf.push('|');
        digest_buf.push_str(&c.label);
        digest_buf.push('|');
        digest_buf.push_str(&normalize_for_hash(&c.statement_tex));
        digest_buf.push('|');
        digest_buf.push_str(&normalize_for_hash(&c.linked_proof_tex));
        digest_buf.push('\n');
    }
    for a in &algorithms_tex {
        digest_buf.push_str("ALG|");
        digest_buf.push_str(&normalize_for_hash(a));
        digest_buf.push('\n');
    }
    let claims_sha256 = sha256_hex(digest_buf.as_bytes());

    ExtractedFormalClaims {
        formal_claim_count: claims.len(),
        proof_count: proof_envs.len(),
        algorithm_count: algorithms_tex.len(),
        claims_sha256,
        claims,
        algorithms_tex,
    }
}

/// Build adversarial mathematician prompts targeting concrete small counterexamples,
/// assumption-to-proof sufficiency, and theory-to-algorithm alignment.
pub fn build_adversarial_proof_verifier_prompts(
    extracted: &ExtractedFormalClaims,
) -> (String, String) {
    let sys = "You are a ruthless adversarial mathematician and CCF-A theory referee.\n\
Your ONLY job is to break every theorem, proposition, lemma, and corollary before submission.\n\
For EVERY formal claim below:\n\
1. Actively try to construct a CONCRETE SMALL COUNTEREXAMPLE (e.g., 2-5 node DAGs, disjoint chains, shared-child roots, spurious bypass edges, explicit probabilities such as p_1=0.8, p_2=0.5, gamma=0.3, boundary 0/1 values, or adaptive/selective stopping).\n\
2. Check EVERY proof step for hidden assumptions: absolute vs. relative attenuation, marginal vs. conditional chain rule, layer-dependent denominators, clipping bias, non-separable greedy optimality, or edge-addition side effects.\n\
3. Check THEORY-TO-ALGORITHM ALIGNMENT: compare the formal assumptions against any attached Algorithm pseudocode. If the algorithm violates an assumption (e.g., adaptive repair/early stopping vs. static i.i.d. open-loop model, or structural slot checks vs. semantic sufficiency), verify whether the manuscript explicitly discloses that scope boundary rather than claiming the theorem guarantees the heuristic.\n\
Mark `sound: false` ONLY when an actual counterexample, broken proof step, or unstated/false mathematical implication exists (NOT for stylistic preferences or clearly disclosed heuristic connections).\n\
Return ONLY raw JSON:\n\
{\n\
  \"all_sound\": boolean,\n\
  \"summary\": string,\n\
  \"claims\": [\n\
    {\n\
      \"label\": string,\n\
      \"kind\": string,\n\
      \"sound\": boolean,\n\
      \"counterexample_found\": boolean,\n\
      \"counterexample\": string,\n\
      \"assumption_gaps\": [string],\n\
      \"theory_to_algorithm_gap\": string,\n\
      \"minimal_fix\": string\n\
    }\n\
  ]\n\
}"
    .to_string();

    let mut user = String::new();
    user.push_str(&format!(
        "Extracted {} formal claim(s), {} proof block(s), and {} algorithm(s).\n\n",
        extracted.formal_claim_count, extracted.proof_count, extracted.algorithm_count
    ));
    for c in &extracted.claims {
        user.push_str(&format!(
            "=== {} {} [label={}] {} ===\nSTATEMENT:\n{}\n",
            c.kind.to_ascii_uppercase(),
            c.index,
            c.label,
            if c.title.is_empty() {
                String::new()
            } else {
                format!("({})", c.title)
            },
            c.statement_tex
        ));
        if c.linked_proof_tex.is_empty() {
            user.push_str("PROOF: (no linked \\begin{proof} block matched)\n\n");
        } else {
            user.push_str(&format!("PROOF:\n{}\n\n", c.linked_proof_tex));
        }
    }
    if !extracted.algorithms_tex.is_empty() {
        user.push_str("=== ALGORITHMS ===\n");
        for (idx, alg) in extracted.algorithms_tex.iter().enumerate() {
            user.push_str(&format!("--- Algorithm {} ---\n{}\n\n", idx + 1, alg));
        }
    }
    (sys, user)
}

/// Evaluate `.tofu/proof_audit.json` against the current expanded manuscript.
/// Blocks whenever a fresh verified receipt reports any counterexample or unsound claim;
/// warns when formal claims exist without a fresh verification receipt.
pub fn evaluate_proof_audit_receipt(
    project_dir: &Path,
    assembled_full_tex: &str,
) -> ProofAuditCoverage {
    let extracted = extract_formal_claims(assembled_full_tex);
    if extracted.formal_claim_count == 0 {
        return ProofAuditCoverage {
            active: false,
            passed: true,
            formal_claim_count: 0,
            proof_count: extracted.proof_count,
            algorithm_count: extracted.algorithm_count,
            claims_sha256: extracted.claims_sha256,
            ..ProofAuditCoverage::default()
        };
    }

    let receipt_path = project_dir.join(".tofu/proof_audit.json");
    let receipt: Option<ProofAuditReceipt> = std::fs::read_to_string(&receipt_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<ProofAuditReceipt>(&raw).ok())
        .filter(|r| r.schema == PROOF_AUDIT_SCHEMA);

    let Some(r) = receipt else {
        return ProofAuditCoverage {
            active: true,
            passed: true,
            formal_claim_count: extracted.formal_claim_count,
            proof_count: extracted.proof_count,
            algorithm_count: extracted.algorithm_count,
            claims_sha256: extracted.claims_sha256,
            receipt_present: false,
            receipt_fresh: false,
            warnings: vec![format!(
                "proof_audit.unverified_theorems: manuscript defines {} formal claim(s) ({} proof(s)) with no `.tofu/proof_audit.json` receipt; run `paper_audit(action='verify_proofs')` to stress-test theorems for counterexamples before panel review",
                extracted.formal_claim_count, extracted.proof_count
            )],
            ..ProofAuditCoverage::default()
        };
    };

    let fresh = r.claims_sha256 == extracted.claims_sha256;
    if !fresh {
        return ProofAuditCoverage {
            active: true,
            passed: true,
            formal_claim_count: extracted.formal_claim_count,
            proof_count: extracted.proof_count,
            algorithm_count: extracted.algorithm_count,
            claims_sha256: extracted.claims_sha256,
            receipt_present: true,
            receipt_fresh: false,
            verifier_model: Some(r.verifier_model),
            all_sound: Some(r.all_sound),
            warnings: vec![
                "proof_audit.stale_receipt: theorem, proof, or algorithm text changed since `.tofu/proof_audit.json` was generated; re-run `paper_audit(action='verify_proofs')` before panel review".to_string()
            ],
            ..ProofAuditCoverage::default()
        };
    }

    let counterexample_count = r.claims.iter().filter(|c| c.counterexample_found).count();
    let unsound_claim_count = r.claims.iter().filter(|c| !c.sound).count();
    let mut blocking_errors = Vec::new();
    let mut warnings = Vec::new();
    if !r.all_sound || counterexample_count > 0 || unsound_claim_count > 0 {
        for c in &r.claims {
            if c.counterexample_found || !c.sound {
                let detail = if !c.counterexample.trim().is_empty() {
                    c.counterexample.trim().to_string()
                } else if !c.assumption_gaps.is_empty() {
                    c.assumption_gaps.join("; ")
                } else {
                    "unsound proof step".to_string()
                };
                blocking_errors.push(format!(
                    "proof_audit.counterexample_or_unsound [{}]: {}",
                    c.label, detail
                ));
            }
        }
        if blocking_errors.is_empty() {
            blocking_errors.push(format!(
                "proof_audit.unsound: adversarial verifier ({}) marked `all_sound=false`: {}",
                r.verifier_model, r.summary
            ));
        }
    } else {
        for c in &r.claims {
            if !c.theory_to_algorithm_gap.trim().is_empty() {
                warnings.push(format!(
                    "proof_audit.theory_to_algorithm_note [{}]: {}",
                    c.label,
                    c.theory_to_algorithm_gap.trim()
                ));
            }
        }
    }

    ProofAuditCoverage {
        active: true,
        passed: blocking_errors.is_empty(),
        formal_claim_count: extracted.formal_claim_count,
        proof_count: extracted.proof_count,
        algorithm_count: extracted.algorithm_count,
        claims_sha256: extracted.claims_sha256,
        receipt_present: true,
        receipt_fresh: true,
        verifier_model: Some(r.verifier_model),
        all_sound: Some(r.all_sound),
        counterexample_count,
        unsound_claim_count,
        blocking_errors,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_TEX: &str = r#"
\section{Method}
Introductory narrative prose.
\begin{theorem}[DAG Utility]
\label{thm:dag}
For any DAG $G$, $D(\hat{G}) \le D(G) + m_{\mathrm{false}}$.
\end{theorem}
\begin{algorithm}[t]
\caption{Scheduler}
\begin{algorithmic}[1]
\STATE Run layer barrier.
\end{algorithmic}
\end{algorithm}
\appendix
\subsection{Proof of Theorem~\ref{thm:dag}}
\begin{proof}
Each added edge adds at most one round.
\end{proof}
"#;

    #[test]
    fn extracts_claims_links_appendix_proofs_and_ignores_unrelated_prose_in_hash() {
        let ex1 = extract_formal_claims(SAMPLE_TEX);
        assert_eq!(ex1.formal_claim_count, 1);
        assert_eq!(ex1.proof_count, 1);
        assert_eq!(ex1.algorithm_count, 1);
        assert_eq!(ex1.claims[0].label, "thm:dag");
        assert_eq!(ex1.claims[0].title, "DAG Utility");
        assert!(ex1.claims[0].linked_proof_tex.contains("Each added edge"));

        // Editing unrelated prose keeps claims_sha256 identical
        let edited_prose = SAMPLE_TEX.replace(
            "Introductory narrative prose.",
            "Completely rewritten abstract and intro!",
        );
        let ex2 = extract_formal_claims(&edited_prose);
        assert_eq!(ex1.claims_sha256, ex2.claims_sha256);

        // Editing theorem statement invalidates claims_sha256
        let edited_thm = SAMPLE_TEX.replace(
            "D(G) + m_{\\mathrm{false}}",
            "(m_{\\mathrm{false}} + 1) D(G)",
        );
        let ex3 = extract_formal_claims(&edited_thm);
        assert_ne!(ex1.claims_sha256, ex3.claims_sha256);
    }

    #[test]
    fn receipt_evaluator_blocks_counterexamples_and_passes_sound_fresh_receipt() {
        let tmp =
            std::env::temp_dir().join(format!("tofu_proof_audit_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join(".tofu")).unwrap();

        // Missing receipt -> warns, does not block offline runs
        let cov0 = evaluate_proof_audit_receipt(&tmp, SAMPLE_TEX);
        assert!(cov0.active && cov0.passed && !cov0.receipt_present);
        assert!(cov0
            .warnings
            .iter()
            .any(|w| w.contains("unverified_theorems")));

        // Fresh counterexample receipt -> HARD BLOCKS
        let bad = ProofAuditReceipt {
            schema: PROOF_AUDIT_SCHEMA.to_string(),
            claims_sha256: cov0.claims_sha256.clone(),
            formal_claim_count: 1,
            proof_count: 1,
            algorithm_count: 1,
            verifier_model: "gpt-6.3-astra".to_string(),
            verifier_family: "openai".to_string(),
            evaluated_at_ms: 1000,
            all_sound: false,
            claims: vec![ProofClaimVerdict {
                label: "thm:dag".to_string(),
                kind: "theorem".to_string(),
                sound: false,
                counterexample_found: true,
                counterexample:
                    "Two disjoint length-d chains connected by 1 edge give depth 2d > d+1."
                        .to_string(),
                assumption_gaps: vec![],
                theory_to_algorithm_gap: String::new(),
                minimal_fix: "State D(G_hat) <= (m_false + 1) D(G).".to_string(),
            }],
            summary: "Counterexample breaks Theorem 1.".to_string(),
        };
        std::fs::write(
            tmp.join(".tofu/proof_audit.json"),
            serde_json::to_string_pretty(&bad).unwrap(),
        )
        .unwrap();
        let cov1 = evaluate_proof_audit_receipt(&tmp, SAMPLE_TEX);
        assert!(!cov1.passed);
        assert_eq!(cov1.counterexample_count, 1);
        assert!(cov1
            .blocking_errors
            .iter()
            .any(|e| e.contains("Two disjoint length-d chains")));

        // Fresh sound receipt -> PASSES
        let good = ProofAuditReceipt {
            all_sound: true,
            claims: vec![ProofClaimVerdict {
                label: "thm:dag".to_string(),
                kind: "theorem".to_string(),
                sound: true,
                counterexample_found: false,
                ..ProofClaimVerdict::default()
            }],
            summary: "All formal claims verified.".to_string(),
            ..bad
        };
        std::fs::write(
            tmp.join(".tofu/proof_audit.json"),
            serde_json::to_string_pretty(&good).unwrap(),
        )
        .unwrap();
        let cov2 = evaluate_proof_audit_receipt(&tmp, SAMPLE_TEX);
        assert!(cov2.passed && cov2.receipt_fresh && cov2.blocking_errors.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn umbrella_appendix_section_title_does_not_hijack_individual_subsection_proofs() {
        let tex = r#"
\begin{proposition}\label{prop:one} First statement. \end{proposition}
\begin{theorem}\label{thm:two} Second statement. \end{theorem}
\begin{theorem}\label{thm:three} Third statement. \end{theorem}
\appendix
\section{Proofs of Proposition~\ref{prop:one} and Theorems~\ref{thm:two}--\ref{thm:three}}
\subsection{Proof of Proposition~\ref{prop:one}}
\begin{proof} UNIQUE_PROOF_ONE \end{proof}
\subsection{Proof of Theorem~\ref{thm:two}}
\begin{proof} UNIQUE_PROOF_TWO \end{proof}
\subsection{Proof of Theorem~\ref{thm:three}}
\begin{proof} UNIQUE_PROOF_THREE \end{proof}
"#;
        let ex = extract_formal_claims(tex);
        assert_eq!(ex.formal_claim_count, 3);
        assert!(ex.claims[0].linked_proof_tex.contains("UNIQUE_PROOF_ONE"));
        assert!(ex.claims[1].linked_proof_tex.contains("UNIQUE_PROOF_TWO"));
        assert!(ex.claims[2].linked_proof_tex.contains("UNIQUE_PROOF_THREE"));
    }
}
