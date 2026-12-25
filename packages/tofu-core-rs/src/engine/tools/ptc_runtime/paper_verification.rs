//! One bounded verification pass. Keep the VM as sole child-dispatch and receipt owner.
use super::*;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    project_dir: String,
    figures: Vec<String>,
    vision_models: Vec<String>,
    panel_models: Vec<String>,
    ac_model: String,
}

impl Vm<'_> {
    pub(super) fn verify_paper(&mut self, args: &[JsValue]) -> EvalResult<JsValue> {
        let [arg] = args else {
            return Err(EvalSignal::Fatal(
                "verifyPaper expects one options object".into(),
            ));
        };
        let request: Request = serde_json::from_value(arg.to_serde().map_err(EvalSignal::Fatal)?)
            .map_err(|e| EvalSignal::Fatal(format!("verifyPaper: {e}")))?;
        let Request {
            project_dir,
            mut figures,
            vision_models,
            panel_models,
            ac_model,
        } = request;
        if project_dir.trim().is_empty()
            || ac_model.trim().is_empty()
            || [&vision_models, &panel_models]
                .iter()
                .any(|models| models.is_empty() || models.iter().any(|m| m.trim().is_empty()))
            || figures.iter().any(|p| {
                p.trim().is_empty()
                    || std::path::Path::new(p).components().any(|c| {
                        !matches!(
                            c,
                            std::path::Component::Normal(_) | std::path::Component::CurDir
                        )
                    })
            })
        {
            return Err(EvalSignal::Fatal("verifyPaper requires explicit models, project_dir and project-relative figure paths".into()));
        }
        let mut seen = std::collections::HashSet::new();
        figures.retain(|path| seen.insert(std::path::PathBuf::from(path)));
        if self.child_calls_count.load(Ordering::SeqCst) + 2 * figures.len() + 3
            > PTC_MAX_CHILD_CALLS
        {
            return Err(EvalSignal::Fatal("verifyPaper exceeds remaining PTC child calls; audit figures separately and pass figures:[]".into()));
        }
        for name in [
            "paper_compile",
            "paper_audit",
            "paper_panel_review",
            "paper_figure",
        ] {
            if name != "paper_figure" || !figures.is_empty() {
                self.host.preflight_child(name).map_err(EvalSignal::Fatal)?;
            }
        }
        let mut invoke = |name: &str, payload: Value| {
            self.execute_one_child(name, &payload, PendingMode::Invoke)?
                .to_serde()
                .map_err(EvalSignal::Fatal)
        };
        let mut results = serde_json::Map::new();
        let mut passed = true;
        // Both figure operations update shared receipt files. Never race their writes.
        for figure in figures {
            let path = std::path::Path::new(&project_dir).join(&figure);
            let inspect = invoke("paper_figure", json!({"action":"inspect","path":path}))?;
            let visual = if inspect["ok"] == true {
                invoke(
                    "paper_figure",
                    json!({"action":"visual_audit","path":path,"models":vision_models}),
                )?
            } else {
                Value::Null
            };
            let jury = &visual["consensus"];
            passed &= visual["ok"] == true && jury["passed"] == true;
            results.insert(
                figure,
                json!({"inspect_passed":inspect["ok"],
                "min_font":inspect["visual_geometry_audit"]["min_effective_font_pt"],
                "passed":jury["passed"],
                "composite":jury["composite_10"],
                "judge_count":jury["judge_count"],
                "blocking":jury["blocking_reasons"]}),
            );
        }
        let compile = invoke("paper_compile", json!({"project_dir":project_dir}))?;
        let audit = invoke(
            "paper_audit",
            json!({"project_dir":project_dir,"require_visual_audit":true}),
        )?;
        let panel = if passed
            && compile["ok"] == true
            && compile["clean_qa"] == true
            && audit["ready_for_submission"] == true
            && audit["errors"].as_array().is_some_and(Vec::is_empty)
        {
            let review = invoke(
                "paper_panel_review",
                json!({"action":"review","project_dir":project_dir,"models":panel_models,"ac_model":ac_model}),
            )?;
            json!({"accepted_ccfa":review["accepted_ccfa"],
                "unbiased_multi_model":review["unbiased_multi_model"],
                "consensus_decision":review["consensus_decision"],
                "mean_venue_overall":review["mean_venue_overall"],
                "ac_venue_overall":review["ac_venue_overall"],
                "next_action":review["next_action"],
                "unchanged_pdf_short_circuit":review["unchanged_pdf_short_circuit"],
                "strategic_pivot_diagnosis":review["strategic_pivot_diagnosis"]})
        } else {
            Value::Null
        };
        Ok(JsValue::from_serde(&json!({"figResults":results,
                "compile":{"ok":compile["ok"],
                "clean_qa":compile["clean_qa"],
                "body_pages":compile["body_pages"],
                "overfull_count":compile["compile_qa"]["overfull_count"],
                "overlaps":{"text":compile["visual_geometry_audit"]["total_text_overlaps"],
                "graphic":compile["graphic_geometry_audit"]["total_graphic_overlaps"]}},
                "audit":{"ready_for_submission":audit["ready_for_submission"],
                "blocking_errors":audit["errors"]},
                "panel":panel})))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    struct Paper(bool);
    impl PtcHostBridge for Paper {
        fn is_read_only(&self, _: &str) -> bool {
            false
        }
        fn search_catalog(&self, _: &Value) -> Value {
            unreachable!()
        }
        fn invoke_tool(&self, name: &str, args: &Value, i: usize) -> PtcChildOutcome {
            let result = match name {
                "paper_figure" => {
                    assert_eq!(args["path"], "paper/a.pdf");
                    if args["action"] == "inspect" {
                        json!({"ok":true,"visual_geometry_audit":{"min_effective_font_pt":8}})
                    } else {
                        assert_eq!(args["models"], json!(["v1", "v2"]));
                        json!({"ok":true,"consensus":{"passed":true,"composite_10":0,"judge_count":2}})
                    }
                }
                "paper_compile" => {
                    json!({"ok":true,"clean_qa":true,"compile_qa":{"overfull_count":0}})
                }
                "paper_audit" => {
                    json!({"ready_for_submission":self.0,"errors":if self.0 {vec![]}else{vec!["citation"]}})
                }
                "paper_panel_review" => {
                    assert!(self.0);
                    assert_eq!(args["ac_model"], "chair");
                    json!({"accepted_ccfa":false})
                }
                _ => panic!("{name}"),
            };
            PtcChildOutcome {
                call_id: i.to_string(),
                name: name.into(),
                output: result.to_string(),
                is_error: false,
                read_only: false,
            }
        }
    }
    #[test]
    fn paper_verification_gates_panel_and_preserves_zero_and_false() {
        for ready in [true, false] {
            let r = execute_ptc_program(
                r#"return await tools.verifyPaper({project_dir:'paper',figures:['a.pdf','a.pdf'],vision_models:['v1','v2'],panel_models:['r1','r2'],ac_model:'chair'});"#,
                &Paper(ready),
            );
            assert_eq!(r.error, None);
            assert_eq!(r.child_calls.len(), if ready { 5 } else { 4 });
            assert_eq!(r.value["figResults"]["a.pdf"]["composite"], 0);
            assert_eq!(r.value["compile"]["overfull_count"], 0);
            if ready {
                assert_eq!(r.value["panel"]["accepted_ccfa"], false)
            } else {
                assert!(r.value["panel"].is_null());
                assert_eq!(r.value["audit"]["blocking_errors"][0], "citation")
            }
        }
    }
}
