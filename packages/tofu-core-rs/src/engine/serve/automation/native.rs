//! Pure actions operate on already-resolved inputs, never a live tool or provider port.
use super::*;
use tofu_business_domains::automations::contract_and_conditions::{
    actions_catalog_doc, evaluate_condition,
};

pub(super) const CONDITION: &str = "condition.evaluate";

pub(super) fn bound(run: &Value, name: &str) -> bool {
    actions_catalog_doc()["actions"]
        .as_array()
        .is_some_and(|actions| {
            actions
                .iter()
                .any(|action| action["id"] == name && action == &run["actions"][name])
        })
}

pub(super) fn condition(arguments: &Value) -> Result<Value, String> {
    let input = arguments.get("input").ok_or("Missing condition input")?;
    let passed = evaluate_condition(&arguments["condition"], &json!({"event":input}))
        .map_err(|error| error.message)?;
    Ok(json!({"passed":passed}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_action_cannot_change_version_or_scopes() {
        let mut run = fixture();
        assert!(bound(&run, CONDITION));
        run["actions"][CONDITION]["version"] = json!(2);
        assert!(!bound(&run, CONDITION));
        run["actions"][CONDITION]["version"] = json!(1);
        run["actions"][CONDITION]["requiredScopes"] = json!([]);
        assert!(!bound(&run, CONDITION));
        assert!(!bound(&run, "shell"));
    }

    fn fixture() -> Value {
        let action = actions_catalog_doc()["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == CONDITION)
            .unwrap();
        json!({"actions":{(CONDITION):action},"status":"running","deadlineAt":100,
            "stepOrder":["gate","follow"],"trigger":{"evidence":{"score":0}},
            "snapshot":{"policy":{"maxStepAttempts":2},"steps":[
                {"id":"gate","action":CONDITION,"after":[],"arguments":{
                    "input":{"$source":{"from":"event","pointer":"/score"}},
                    "condition":{"source":{"from":"event","pointer":""},"operator":"gt","value":0}}},
                {"id":"follow","action":CONDITION,"after":["gate"],"arguments":{"input":null,"condition":true},
                 "when":{"source":{"from":"steps/gate","pointer":"/passed"},"operator":"eq","value":true}}
            ]},"steps":{"gate":{"status":"pending","effectKey":"same"},"follow":{"status":"pending"}}})
    }

    #[test]
    fn deterministic_dag_recovers_after_intent_and_after_output() {
        let bind = |run: &Value, token: u64| {
            bind_fence_op(&json!({"run":run,"now":token,"fence":{"jobId":"j","workerId":token.to_string(),"token":token}})).unwrap()
        };
        let prepare = |run: &Value| {
            prepare_step_op(&json!({"run":run,"now":5,"fence":run["fence"]})).unwrap()
        };
        let first = prepare(&bind(&fixture(), 1));
        let recovered = prepare(&bind(&first["run"], 2));
        let run = &recovered["run"];
        assert_eq!(run["steps"]["gate"]["effectKey"], "same");
        let output = condition(&run["steps"]["gate"]["arguments"]).unwrap();
        assert_eq!(output, json!({"passed":false}));
        let settle = |fence: &Value| {
            record_output_op(
                &json!({"run":run,"step_id":"gate","output":output,"now":6,"fence":fence}),
            )
        };
        assert!(settle(&first["run"]["fence"]).is_err());
        let settled = settle(&run["fence"]).unwrap();
        let final_step = prepare(&bind(&settled, 3));
        assert!(final_step["step_id"].is_null());
        assert_eq!(final_step["run"]["status"], "succeeded");
        assert_eq!(final_step["run"]["steps"]["gate"], settled["steps"]["gate"]);
        assert_eq!(final_step["run"]["steps"]["follow"]["status"], "skipped");
        assert!(condition(&json!({"input":{},"condition":{"script":"x"}})).is_err());
    }
}
