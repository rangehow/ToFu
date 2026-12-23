use super::*;
use tofu_contracts::swarm_native_dispatch::{LAUNCH_MODE, WORKER_JOB_KIND};

fn catalog(pricing: u64) -> Value {
    json!({
        "contract_version":"tofu.model-routing/v2","revision":1,
        "models":[],"providers":[],"routes":[],"credentials":[],
        "connections":[{"connection_id":"local","provider_access_id":"local","enabled":true,
            "base_url":"http://127.0.0.1:10000","protocol":"openai"}],
        "provider_accesses":[{"provider_access_id":"local","provider_id":"local","enabled":true}],
        "deployments":[{"deployment_id":"local","offering_id":"local","connection_id":"local",
            "probe_status":"passed","max_output_tokens":4096}],
        "offerings":[{"offering_id":"local","provider_access_id":"local","enabled":true,
            "identity_state":"confirmed","model":{"model_id":"local-model"},"context_window":4096,
            "actual_pricing":{"input":pricing,"output":0,"cache_read":0,"cache_write":0,
                "currency":"USD","unit":"per_million_tokens"}}]
    })
}

#[test]
fn native_swarm_launch_atomically_binds_paid_refusal_current_attempt_roster_and_worker_job() {
    verify_native_admission_and_recovery(&[(0, 0), (1, 0), (0, 1)]);
}

#[test]
fn native_swarm_fanout_rolls_back_late_archive_fault_and_reads_both_cold_workers() {
    verify_native_admission_and_recovery(&[(0, 2)]);
}

fn verify_native_admission_and_recovery(cases: &[(u64, usize)]) {
    for &(price, dependent_count) in cases {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut call = |operation, owner, payload, command| {
            execute(
                &mut database,
                &request(operation, owner, payload, command),
                2_000,
            )
        };
        let parent = call("turn.create_pair", 11, json!({
            "conversation_id":"owned-swarm-conversation","user_id":11,"command_id":"turn-pair-sw",
            "input_projection":{"content":"Run one local text agent"},"config":{"model":"local-model"},
            "conversation_defaults":{"allowCreate":true},"now":1_000,
        }), Some("turn-pair-sw")).unwrap();
        let turn = parent["turn"]["turnId"].as_str().unwrap();
        let attempt = parent["attempt"]["attemptId"].as_str().unwrap();
        let caller = format!("conversation-attempt:{attempt}");
        call("model_routing.commit", 11, json!({
            "owner_user_id":11,"tenant_id":"","expected_revision":0,"document":catalog(price),"updated_at":2.0,
        }), Some("swarm-free-route-catalog")).unwrap();
        let mut launch = json!({
            "save_mode":LAUNCH_MODE,"user_id":11,"conversation_id":"owned-swarm-conversation","turn_id":turn,"attempt_id":attempt,
            "call_id":"exact-tool-occurrence","agent_id":"one-agent","role":"researcher","objective":"Keep exact text.",
            "parent_claim":{"worker_id":"parent-worker","fencing_token":1},
            "price":{"revision":1,"offering":"local","deployment":"local","model":"local-model","provider":"local",
                "tenant_label":"","output_tokens":50,"margin":0.0},
        });
        let dependent_ids = &["second-agent", "third-agent"][..dependent_count];
        if !dependent_ids.is_empty() {
            launch["additional_agents"] = Value::Array(dependent_ids.iter().map(|agent| json!({
                "agent_id":agent,"role":"analyst","objective":format!("Consume the exact first outcome for {agent}."),
                "depends_on":["one-agent"],
            })).collect());
        }
        let swarm = "swarm:11:owned-swarm-conversation";
        let session = json!({"swarm_key":swarm,"include_agents":true});
        let mut wrong_parent = launch.clone();
        wrong_parent["turn_id"] = json!("wrong-turn");
        assert!(call(
            "swarm.session.save",
            11,
            wrong_parent,
            Some("wrong-swarm-caller")
        )
        .is_err());
        assert!(call("swarm.session.get", 11, session.clone(), None)
            .unwrap()
            .is_null());

        call("turn.attempt.dispatch_worker", 11, json!({
            "user_id":11,"attempt_id":attempt,"principal":{
                "kind":"user","subject_id":"owner","owner_user_id":11,"tenant_id":null,"scopes":[]
            },"now_ms":2000,
        }), Some("dispatch-swarm-parent")).unwrap();
        let claimed = call("worker_job.claim_next", 11, json!({
            "user_id":11,"worker_id":"parent-worker","task_kinds":["conversation-attempt"],"now_ms":2000,
        }), Some("claim-parent-for-swarm")).unwrap();
        assert_eq!(claimed["taskId"], caller);
        let parent_claim =
            json!({"worker_id":"parent-worker","fencing_token":claimed["fencingToken"]});
        launch["parent_claim"] = parent_claim.clone();
        call(
            "turn.attempt.start",
            11,
            json!({
                "attempt_id":attempt,"task_id":caller,"user_id":11,"worker_claim":parent_claim,
            }),
            Some("enter-parent-for-swarm"),
        )
        .unwrap();
        let forged = call(
            "worker_job.enqueue",
            11,
            json!({
                "user_id":11,"task_id":"forged","task_kind":WORKER_JOB_KIND,"idempotency_key":"forged","now_ms":2000,
            }),
            Some("swarm-forged-queue"),
        );
        assert!(forged.is_err());
        assert!(call(
            "swarm.session.save",
            12,
            launch.clone(),
            Some("foreign-swarm-caller")
        )
        .is_err());
        let mut mismatched_owner = launch.clone();
        mismatched_owner["user_id"] = json!(12);
        assert!(call(
            "swarm.session.save",
            11,
            mismatched_owner,
            Some("foreign-swarm-envelope-owner"),
        )
        .is_err());
        let mut stale_launch = launch.clone();
        stale_launch["parent_claim"]["fencing_token"] =
            json!(claimed["fencingToken"].as_u64().unwrap() + 1);
        let stale = call(
            "swarm.session.save",
            11,
            stale_launch,
            Some("stale-parent-claim"),
        );
        assert!(stale.is_err());
        assert!(call("swarm.session.get", 11, session.clone(), None)
            .unwrap()
            .is_null());

        let result = call(
            "swarm.session.save",
            11,
            launch.clone(),
            Some("swarm-native-first-launch"),
        );
        if price != 0 {
            assert!(result.is_err());
            assert!(call("swarm.session.get", 11, session, None)
                .unwrap()
                .is_null());
            let queue = call(
                "worker_job.active.list",
                11,
                json!({
                    "user_id":11,"task_kinds":[WORKER_JOB_KIND]
                }),
                None,
            )
            .unwrap();
            assert_eq!(queue, json!([]));
            continue;
        }
        let accepted = match result {
            Ok(receipt) => receipt,
            Err(error) => {
                drop(call);
                let mut uncommitted = database.begin_with_identity_claim_scopes(7, 11).unwrap();
                let cause = crate::swarm::execute(
                    &database,
                    &mut uncommitted,
                    &crate::swarm::Request {
                        operation: "swarm.session.save".into(),
                        payload: launch.as_object().unwrap().clone(),
                        now_ms: 2_000,
                    },
                );
                panic!("native Swarm launch refused: {error:?} ({cause:?})");
            }
        };
        assert_eq!(accepted["admitted"], true);
        assert_eq!(accepted["job"]["taskKind"], WORKER_JOB_KIND);
        assert_eq!(accepted["job"]["status"], "queued");
        assert_eq!(accepted["job"]["payload"]["identity"], accepted["identity"]);
        assert_eq!(
            call(
                "swarm.session.save",
                11,
                launch,
                Some("swarm-native-first-launch")
            )
            .unwrap(),
            accepted,
        );
        let dependent_tasks: Vec<_> = dependent_ids
            .iter()
            .map(|agent| {
                accepted["spawned"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|member| member["agent_id"] == *agent)
                    .unwrap()["task_id"]
                    .as_str()
                    .unwrap()
            })
            .collect();
        for task in &dependent_tasks {
            assert!(call(
                "worker_job.get",
                11,
                json!({"task_id":task,"user_id":11}),
                None
            )
            .unwrap()
            .is_null());
        }
        let stored = call("swarm.session.get", 11, session.clone(), None).unwrap();
        assert_eq!(stored["task_id"], accepted["identity"]["run_id"]);
        assert_eq!(stored["agents"][0]["agent_id"], "one-agent");
        assert_eq!(stored["agents"][0]["status"], "pending");
        assert_eq!(stored["agents"][0]["objective"], "Keep exact text.");
        assert!(call("swarm.session.get", 12, session, None)
            .unwrap()
            .is_null());
        drop(database);

        let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
        let queued = execute(
            &mut reopened,
            &request(
                "worker_job.get",
                11,
                json!({"task_id":accepted["job"]["taskId"],"user_id":11}),
                None,
            ),
            2_001,
        )
        .unwrap();
        assert_eq!(queued, accepted["job"]);
        let mut call = |operation, owner, payload, command| {
            execute(
                &mut reopened,
                &request(operation, owner, payload, command),
                2_100,
            )
        };
        let running = call("worker_job.claim_next", 11, json!({
            "user_id":11,"worker_id":"swarm-worker","task_kinds":[WORKER_JOB_KIND],"now_ms":2100,
        }), Some("claim-swarm-child")).unwrap();
        assert_eq!(running["taskId"], accepted["job"]["taskId"]);
        let mut start = json!({"save_mode":"native_worker_start","worker_task_id":running["taskId"],
            "worker_claim":{"worker_id":"swarm-worker","fencing_token":running["fencingToken"]}});
        let token = running["fencingToken"].as_u64().unwrap();
        start["worker_claim"]["fencing_token"] = json!(token + 1);
        assert!(call(
            "swarm.session.save",
            11,
            start.clone(),
            Some("foreign-fence")
        )
        .is_err());
        start["worker_claim"]["fencing_token"] = json!(token);
        assert_eq!(
            call(
                "swarm.session.save",
                11,
                start.clone(),
                Some("native-entry")
            )
            .unwrap()["entered"],
            true
        );
        assert_eq!(
            call(
                "swarm.session.save",
                11,
                start.clone(),
                Some("no-second-entry")
            )
            .unwrap()["entered"],
            false
        );
        start["save_mode"] = json!("native_worker_complete");
        start["status"] = json!("completed");
        start["result"] = json!({"final_answer":"Exact child result","rounds_used":1});
        let digest = |input: &[u8]| -> String {
            use sha2::{Digest, Sha256};
            Sha256::digest(input)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
        };
        let run = accepted["identity"]["run_id"].as_str().unwrap();
        let key = format!("11:{}:{}", digest(run.as_bytes()), digest(b"one-agent"));
        let archive = json!({"namespace":"swarm.run_results.v1","key":key,"user_id":11});
        let mut occupied = archive.clone();
        occupied["value"] = json!({"fixture":"existing key with no terminal witness"});
        call("record.put", 11, occupied, Some("occupied-native-archive")).unwrap();
        assert!(call(
            "swarm.session.save",
            11,
            start.clone(),
            Some("settle-with-occupied-archive")
        )
        .is_err());
        let rolled_back = call(
            "swarm.session.get",
            11,
            json!({"swarm_key":swarm,"include_agents":true}),
            None,
        )
        .unwrap();
        assert_eq!(rolled_back["status"], "running");
        assert_eq!(rolled_back["agents"][0]["status"], "running");
        assert_eq!(
            call(
                "worker_job.get",
                11,
                json!({"task_id":running["taskId"],"user_id":11}),
                None
            )
            .unwrap()["status"],
            "running"
        );
        for task in &dependent_tasks {
            assert!(call(
                "worker_job.get",
                11,
                json!({"task_id":task,"user_id":11}),
                None
            )
            .unwrap()
            .is_null());
        }
        call(
            "record.delete",
            11,
            archive.clone(),
            Some("clear-occupied-native-archive"),
        )
        .unwrap();
        if let Some(last_agent) = dependent_ids.last() {
            let dependent_key = format!(
                "11:{}:{}",
                digest(run.as_bytes()),
                digest(last_agent.as_bytes())
            );
            let target =
                json!({"namespace":"swarm.run_results.v1","key":dependent_key,"user_id":11});
            let mut occupied = target.clone();
            occupied["value"] = json!({"fixture":"one occupied delayed dependent archive"});
            call("record.put", 11, occupied, Some("occupy-dependent-archive")).unwrap();
            let mut unknown = start.clone();
            unknown["status"] = json!("failed");
            unknown["result"] = json!({
                "error_message":"The model outcome is unconfirmed",
                "recovery_reason":tofu_contracts::swarm_native_dispatch::MODEL_OUTCOME_UNCONFIRMED,
            });
            assert!(call(
                "swarm.session.save",
                11,
                unknown,
                Some("late-dependent-archive-conflict")
            )
            .is_err());
            assert!(call("record.get", 11, archive.clone(), None)
                .unwrap()
                .is_null());
            for (agent, task) in dependent_ids.iter().zip(&dependent_tasks) {
                assert!(call(
                    "worker_job.get",
                    11,
                    json!({"task_id":task,"user_id":11}),
                    None
                )
                .unwrap()
                .is_null());
                if agent != last_agent {
                    let agent_key =
                        format!("11:{}:{}", digest(run.as_bytes()), digest(agent.as_bytes()));
                    assert!(call(
                        "record.get",
                        11,
                        json!({"namespace":"swarm.run_results.v1","key":agent_key,"user_id":11}),
                        None
                    )
                    .unwrap()
                    .is_null());
                }
            }
            assert_eq!(
                call(
                    "worker_job.get",
                    11,
                    json!({"task_id":running["taskId"],"user_id":11}),
                    None
                )
                .unwrap()["status"],
                "running"
            );
            let preserved = call("record.get", 11, target.clone(), None).unwrap();
            assert_eq!(
                preserved["value"]["fixture"],
                "one occupied delayed dependent archive"
            );
            call("record.delete", 11, target, Some("clear-dependent-archive")).unwrap();
        }
        assert_eq!(
            call("swarm.session.save", 11, start, Some("settle-native-child")).unwrap()["settled"],
            true
        );
        if !dependent_tasks.is_empty() {
            for task in &dependent_tasks {
                let admitted = call(
                    "worker_job.get",
                    11,
                    json!({"task_id":task,"user_id":11}),
                    None,
                )
                .unwrap();
                assert_eq!(admitted["status"], "queued");
                assert_eq!(admitted["attempt"], 0);
            }
            drop(call);
            drop(reopened);
            let mut cold = AuthorityDatabase::open(directory.path()).unwrap();
            let mut command =
                |op, data, id: &str| execute(&mut cold, &request(op, 11, data, Some(id)), 2_200);
            let mut claimed = std::collections::BTreeSet::new();
            for index in 0..dependent_tasks.len() {
                let claim = command("worker_job.claim_next", json!({
                    "user_id":11,"worker_id":"cold-dependent","task_kinds":[WORKER_JOB_KIND],"now_ms":2200,
                }), &format!("claim-cold-dependent-{index}")).unwrap();
                let task = claim["taskId"].as_str().unwrap();
                assert!(dependent_tasks.contains(&task));
                assert!(claimed.insert(task.to_owned()));
                let mut enter = json!({
                    "save_mode":"native_worker_start","worker_task_id":task,
                    "worker_claim":{"worker_id":"cold-dependent","fencing_token":claim["fencingToken"]},
                });
                let entered = command(
                    "swarm.session.save",
                    enter.clone(),
                    &format!("enter-cold-dependent-{index}"),
                )
                .unwrap();
                assert_eq!(entered["entered"], true);
                assert_eq!(entered["prerequisite"]["swarmRunId"], run);
                assert_eq!(entered["prerequisite"]["agentId"], "one-agent");
                assert_eq!(
                    entered["prerequisite"]["result"]["final_answer"],
                    "Exact child result"
                );
                enter["save_mode"] = json!("native_worker_complete");
                enter["status"] = json!("completed");
                enter["result"] = json!({"final_answer":format!("Exact downstream result {index}"),"rounds_used":1});
                let settled = command(
                    "swarm.session.save",
                    enter,
                    &format!("settle-cold-dependent-{index}"),
                )
                .unwrap();
                assert_eq!(settled["terminated"], index + 1 == dependent_tasks.len());
            }
            continue;
        }
        let actual = call(
            "swarm.session.get",
            11,
            json!({"swarm_key":swarm,"include_agents":true}),
            None,
        )
        .unwrap();
        assert_eq!(actual["status"], "terminated");
        assert_eq!(
            actual["agents"][0]["result"]["final_answer"],
            "Exact child result"
        );
        let job = call(
            "worker_job.get",
            11,
            json!({"task_id":running["taskId"],"user_id":11}),
            None,
        )
        .unwrap();
        assert_eq!(job["status"], "succeeded");
        assert_eq!(job["resultRef"], actual["task_id"]);
        assert_eq!(
            call("record.get", 11, archive, None).unwrap()["value"]["result"]["final_answer"],
            "Exact child result"
        );
    }
}
