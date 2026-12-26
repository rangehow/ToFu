//! Delegated project worker creation and assignment launch (`delegate_project_work`).

use super::*;

/// `delegate_project_work`: create an isolated Worker conversation + durable
/// assignment + live `worker_job` that executes with full coding tools and
/// wakes the calling Coordinator on settlement.
pub(in crate::engine::tools) fn tool_delegate_project_work(
    cc: &CoordinationContext<'_>,
    args: &Value,
    _cancel: &CancelToken,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if cc.role == SessionRole::Watchdog || cc.role == SessionRole::TaskWorkerL2 {
        return ToolRun::RefusedBeforeEntry {
            reason: format!("{:?} is not permitted to delegate project work", cc.role),
        };
    }
    // Surface an explicit diagnostic if the owner explicitly disabled
    // `delegate_project_work` on this conversation or revoked `assign` on the
    // persisted project binding policy.
    if let Ok(conv_doc) = read_conversation_doc(
        cc.storage.client,
        cc.storage.owner_user_id,
        cc.storage.conversation_id,
        false,
    ) {
        let disabled = conv_doc
            .get("settings")
            .or_else(|| conv_doc.pointer("/metadata/settings"))
            .and_then(|s| s.get("disabledTools").or_else(|| s.get("disabled_tools")))
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .any(|name| name == "delegate_project_work")
            });
        if disabled {
            return ToolRun::RefusedBeforeEntry {
                reason: "Owner explicitly disabled `delegate_project_work` in this conversation's `disabledTools` setting; re-enable it in conversation settings to dispatch Workers.".into(),
            };
        }
    }
    let Some(objective) = args
        .get("objective")
        .or_else(|| args.get("brief"))
        .or_else(|| args.get("instruction"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: delegate_project_work requires a non-empty `objective`".into(),
            is_error: true,
        };
    };

    if let Some(refused) = crate::engine::tools::relay::refusal(objective) {
        return refused;
    }
    let project_path = effective_project_path(cc, args);
    let project_dir = PathBuf::from(&project_path);
    if !project_dir.is_dir() {
        if let Some(root) = cc.data_root {
            if project_dir.starts_with(root) {
                let _ = std::fs::create_dir_all(&project_dir);
            }
        }
    }
    if !project_dir.is_dir() {
        return ToolRun::Finished {
            output: format!(
                "Error: project_path does not exist or is not a directory: {project_path}"
            ),
            is_error: true,
        };
    }

    let idempotency = args
        .get("idempotency_key")
        .or_else(|| args.get("idempotencyKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let seed = match idempotency {
        Some(key) => format!(
            "assign:{}:{}:{key}",
            cc.storage.owner_user_id, cc.storage.conversation_id
        ),
        None => format!(
            "assign:{}:{}:{}:{}",
            cc.storage.owner_user_id,
            cc.storage.conversation_id,
            cc.storage.call_id,
            now_unix_ms()
        ),
    };
    let assignment_id = short_id("asgn", &seed);
    let assignment_key = worker_assignment_key(cc.storage.owner_user_id, &assignment_id);
    let worker_conv_id = tofu_contracts::worker_assignment::worker_conversation_id(&assignment_id);

    // Idempotency replay check: if this exact assignment already exists, return it.
    if idempotency.is_some() {
        if let Ok(Some((_, existing_val, _))) =
            find_assignment(cc.storage.client, cc.storage.owner_user_id, &assignment_id)
        {
            let mut replay = json!({
                "ok": true,
                "replayed": true,
                "assignment": existing_val,
            });
            if let Some(loop_id) = existing_val
                .get("review_loop_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                replay["review_loop_id"] = json!(loop_id);
            }
            return ToolRun::Finished {
                output: replay.to_string(),
                is_error: false,
            };
        }
    }

    // Validate optional independent review loop spec before creating any
    // worktree or Worker so malformed review configs fail cleanly before entry.
    let review_spec = match args.get("review").filter(|v| !v.is_null()) {
        Some(raw_review) => match validate_review_config(raw_review) {
            Ok(validated) => Some(validated),
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error: {err}"),
                    is_error: true,
                };
            }
        },
        None => None,
    };
    let review_loop_id = review_spec
        .as_ref()
        .map(|_| tofu_turn_lifecycle::review_loops::loop_id_for(&seed));

    let title = args
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let snippet: String = objective.chars().take(60).collect();
            format!("Worker: {snippet}")
        });
    let role_label = args
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("implementer");
    let tier = args
        .get("tier")
        .and_then(Value::as_str)
        .unwrap_or("standard");
    let read_only = args
        .get("read_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let use_worktree = args
        .get("use_worktree")
        .and_then(Value::as_bool)
        .unwrap_or(!read_only);

    // Parse optional `dependencies` (prerequisite assignment IDs) and `board_task_keys`.
    let dependencies: Vec<String> = {
        let mut seen = HashSet::new();
        let mut deps = Vec::new();
        if let Some(arr) = args.get("dependencies").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if seen.insert(s.to_owned()) {
                        deps.push(s.to_owned());
                    }
                }
            }
        }
        deps
    };
    let board_task_keys: Vec<String> = args
        .get("board_task_keys")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mut pending_deps: Vec<String> = Vec::new();
    let mut completed_prereq_docs: Vec<Value> = Vec::new();
    for dep_id in &dependencies {
        if dep_id == &assignment_id {
            return ToolRun::Finished {
                output: format!(
                    "Error: delegate_project_work cannot depend on itself ({assignment_id})"
                ),
                is_error: true,
            };
        }
        match find_assignment(cc.storage.client, cc.storage.owner_user_id, dep_id) {
            Ok(Some((_, dep_doc, _))) => {
                let st = dep_doc["status"].as_str().unwrap_or("");
                match st {
                    "completed" => completed_prereq_docs.push(dep_doc),
                    "failed" | "cancelled" | "blocked" => {
                        return ToolRun::Finished {
                            output: format!(
                                "Error: prerequisite assignment `{dep_id}` is already `{st}`; cannot schedule dependent worker"
                            ),
                            is_error: true,
                        };
                    }
                    _ => pending_deps.push(dep_id.clone()),
                }
            }
            Ok(None) => {
                return ToolRun::Finished {
                    output: format!(
                        "Error: prerequisite assignment `{dep_id}` in `dependencies` was not found"
                    ),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error resolving prerequisite assignment `{dep_id}`: {err}"),
                    is_error: true,
                };
            }
        }
    }

    let explicit_model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let work_class = args
        .get("work_class")
        .and_then(Value::as_str)
        .and_then(tofu_resource_fabric::supply::WorkClass::parse);
    let resource_hints: Vec<String> = args
        .get("resource_hints")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .take(16)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let now_ms = now_unix_ms() as i64;
    let charter = crate::engine::tools::resource_brief::load_effective_charter(
        cc.storage.client,
        cc.storage.owner_user_id,
        Some(&project_path),
        now_ms,
    );

    // Per docs/ROUTER.md R5 ("Models cannot choose models"): native Workers
    // ALWAYS inherit the owner's configured Worker model (`reviewerModel` /
    // `fastWorkerModel` / `workerModel` -> `modelOverride` -> `model`), never
    // a model-supplied `args["model"]` override. (`explicit_model` is used only
    // when selecting an admitted OpenCode ACP catalog model below.)
    let effective_tier = match work_class {
        Some(tofu_resource_fabric::supply::WorkClass::BulkFree) => "fast",
        _ => tier,
    };
    let effective_role_label = match work_class {
        Some(tofu_resource_fabric::supply::WorkClass::IndependentReview) => "reviewer",
        _ => role_label,
    };
    let native_fallback_model = resolve_worker_model(
        cc.storage.client,
        cc.storage.owner_user_id,
        cc.storage.conversation_id,
        effective_role_label,
        effective_tier,
        cc.data_root,
    )
    .unwrap_or_else(|| "default".to_owned());
    // R5 resolves the owner/lead's explicit Worker model. When it names a
    // concrete native backend model (e.g. a deep-reasoning provider model),
    // that model is the primary route: the Resource Charter's automatic
    // free-CLI pool must not demote it to `nativeFallbackModel`.
    let explicit_native_worker_model = is_native_worker_model_candidate(&native_fallback_model);
    let mut worker_model = native_fallback_model.clone();

    // External CLI worker pool:
    // - Explicit `runtime` arg (or `settings.workerRuntime`) resolves through the
    //   single `tofu_agent_runtime::registry` (supporting `opencode_acp`, `acp`
    //   for Antigravity, `codex_app_server`, `claude_code`, `command_code_acp`,
    //   `qwen_acp`, `kiro_acp`, `copilot_acp`, `gemini_acp`, or `"native"`).
    // - Otherwise, when the owner/project Resource Charter enables free external
    //   workers and prefers free-first for this `work_class`, automatically pick
    //   the best healthy OpenCode pool model explicitly marked `free: true` in
    //   the authoritative OpenCode catalog, with sibling-model rotation AND
    //   automatic failover back to `native_fallback_model` if free models fail.
    //   Other CLIs (including Antigravity) are never auto-selected as free.
    let opencode_selection = json!({
        "runtime": "opencode_acp",
        "subscription": "opencode",
    });
    let runtime_arg = args
        .get("runtime")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let settings_runtime = read_conversation_doc(
        cc.storage.client,
        cc.storage.owner_user_id,
        cc.storage.conversation_id,
        false,
    )
    .ok()
    .and_then(|doc| {
        doc.get("settings")
            .and_then(Value::as_object)
            .and_then(|settings| settings.get("workerRuntime").cloned())
    });
    let settings_runtime_spec = settings_runtime.as_ref().and_then(|v| {
        let obj = v.as_object()?;
        let drv = obj.get("runtime").and_then(Value::as_str)?;
        let sub = obj.get("subscription").and_then(Value::as_str);
        tofu_agent_runtime::registry::resolve_pair(drv, sub)
    });
    let settings_opencode = settings_runtime_spec.is_some_and(|s| s.driver == "opencode_acp");
    let force_native = runtime_arg == Some("native");
    let requested_spec = match runtime_arg {
        None | Some("native") => None,
        Some(other) => match tofu_agent_runtime::registry::find_spec_by_driver(other) {
            Some(spec) => Some(spec),
            None => {
                return ToolRun::Finished {
                    output: format!("Error: unsupported worker runtime `{other}`"),
                    is_error: true,
                };
            }
        },
    };
    let effective_pinned_spec = if force_native {
        None
    } else {
        requested_spec.or(settings_runtime_spec)
    };
    let requested_opencode_explicit = requested_spec.is_some_and(|s| s.driver == "opencode_acp");
    // Static delegation-time admission precheck mirroring `serve::antigravity::admitted`:
    // unix + owner 1 + personal host. Unadmitted external CLI runtimes are
    // skipped here instead of being selected and refused at execution time.
    let route_external_admitted =
        delegate_external_runtime_admitted(cc.data_root, cc.storage.owner_user_id);
    let charter_prefers_opencode = !force_native
        && effective_pinned_spec.is_none()
        && !(explicit_native_worker_model && route_external_admitted)
        && charter.prefers_free_external_worker(work_class);
    let mut use_opencode = false;
    let mut external_runtime_driver: Option<&'static str> = None;
    let mut external_runtime_selection: Option<Value> = None;
    let mut external_antigravity_account: Option<String> = None;
    let mut opencode_fallback_models: Vec<String> = Vec::new();
    let mut skipped_cooled_free: Vec<String> = Vec::new();
    let mut supply_resolution = "native_owner_route";
    let mut route_skipped: Vec<Value> = Vec::new();
    let mut route_chosen_provider: Option<String> = None;
    let mut route_chosen_tier: Option<&'static str> = None;

    let load_verified_antigravity_account = || -> Option<String> {
        cc.storage
            .client
            .query(
                "model_routing.get",
                json!({
                    "owner_user_id": cc.storage.owner_user_id,
                    "tenant_id": "",
                })
                .as_object(),
                None,
                None,
            )
            .ok()
            .and_then(|row| tofu_oauth::antigravity::verified_account(&row).map(str::to_owned))
    };

    if let Some(spec) = effective_pinned_spec.filter(|s| s.driver != "opencode_acp") {
        let source_label = if requested_spec.is_some() {
            "runtime_arg"
        } else {
            "conversation_settings"
        };
        if !route_external_admitted {
            if requested_spec.is_some() && !charter.auto_fallback_on_free_failure {
                return ToolRun::Finished {
                    output: format!(
                        "Error: external runtime `{}` is not admitted on this host",
                        spec.driver
                    ),
                    is_error: true,
                };
            }
            route_skipped.push(json!({
                "runtime": spec.driver,
                "source": source_label,
                "reason": "external_runtime_not_admitted_on_host",
            }));
        } else if spec.driver == "acp" {
            let cli_ok = tofu_oauth::antigravity::find_cli().is_some();
            let account = cli_ok.then(load_verified_antigravity_account).flatten();
            if let Some(account_id) = account {
                let (healthy, skipped) = cc
                    .data_root
                    .map(|root| {
                        crate::engine::tools::resource_brief::select_healthy_antigravity_models(
                            root,
                            cc.storage.client,
                            cc.storage.owner_user_id,
                            explicit_model.as_deref(),
                            now_ms,
                        )
                    })
                    .unwrap_or_default();
                skipped_cooled_free = skipped;
                if let Some(chosen) = healthy.first().cloned().or_else(|| explicit_model.clone()) {
                    external_runtime_driver = Some(spec.driver);
                    external_runtime_selection = Some(json!({
                        "runtime": spec.driver,
                        "subscription": spec.subscription,
                    }));
                    external_antigravity_account = Some(account_id);
                    worker_model = chosen.clone();
                    opencode_fallback_models =
                        healthy.into_iter().filter(|id| id != &chosen).collect();
                    supply_resolution = "antigravity_cli_pool";
                    route_chosen_provider = Some(spec.display_name.to_owned());
                    route_chosen_tier = Some("subscription");
                } else if charter.auto_fallback_on_free_failure {
                    route_skipped.push(json!({
                        "runtime": spec.driver,
                        "source": source_label,
                        "reason": "no_healthy_cached_antigravity_model",
                    }));
                    supply_resolution = "native_fallback_prelaunch_all_free_cooled";
                } else {
                    return ToolRun::Finished {
                        output: "Error: no Antigravity model supplied and no healthy model in runtime-catalog-cache/antigravity_u1.json; open Settings → Subscription Login → Antigravity to verify first".into(),
                        is_error: true,
                    };
                }
            } else if requested_spec.is_some() && !charter.auto_fallback_on_free_failure {
                return ToolRun::Finished {
                    output: "Error: Antigravity CLI (`agy`) requires a verified personal CLI account in Settings → Subscription Login → Antigravity".into(),
                    is_error: true,
                };
            } else {
                route_skipped.push(json!({
                    "runtime": spec.driver,
                    "source": source_label,
                    "reason": if cli_ok { "antigravity_account_unverified" } else { "antigravity_cli_missing" },
                }));
            }
        } else if tofu_agent_runtime::registry::find_cli_executable(spec).is_none() {
            if requested_spec.is_some() && !charter.auto_fallback_on_free_failure {
                return ToolRun::Finished {
                    output: format!(
                        "Error: {} binary (`{}`) is not installed on this host",
                        spec.display_name, spec.executable
                    ),
                    is_error: true,
                };
            }
            route_skipped.push(json!({
                "runtime": spec.driver,
                "source": source_label,
                "reason": spec.missing_cli_issue,
            }));
        } else {
            external_runtime_driver = Some(spec.driver);
            external_runtime_selection = Some(json!({
                "runtime": spec.driver,
                "subscription": spec.subscription,
            }));
            if let Some(chosen) = explicit_model.clone() {
                worker_model = chosen;
            } else if worker_model == "default" {
                if !spec.default_worker_model.is_empty() {
                    worker_model = spec.default_worker_model.to_owned();
                } else {
                    worker_model = "auto".to_owned();
                }
            }
            supply_resolution = match spec.driver {
                "codex_app_server" => "codex_app_server_cli",
                "claude_code" => "claude_code_cli",
                "command_code_acp" => "command_code_cli",
                "qwen_acp" => "qwen_code_cli",
                "kiro_acp" => "kiro_cli",
                "copilot_acp" => "copilot_cli",
                "gemini_acp" => "gemini_cli",
                _ => "external_cli",
            };
            route_chosen_provider = Some(spec.display_name.to_owned());
            route_chosen_tier = Some(if spec.has_authoritative_free_models() {
                "free"
            } else {
                "subscription"
            });
        }
    } else if requested_opencode_explicit || settings_opencode {
        if !settings_opencode && !charter.allow_free_external_workers {
            return ToolRun::Finished {
                output: "Error: OpenCode worker runtime is not configured for this conversation or project Resource Charter (enable allow_free_external_workers in Resource Hub or set workerRuntime in conversation settings first)".into(),
                is_error: true,
            };
        }
        if !route_external_admitted {
            route_skipped.push(opencode_admission_skipped_entry(
                if requested_opencode_explicit {
                    "runtime_arg"
                } else {
                    "conversation_settings"
                },
                work_class,
            ));
        } else {
            let (healthy, skipped) = cc
                .data_root
                .map(|root| {
                    crate::engine::tools::resource_brief::select_healthy_opencode_models(
                        root,
                        cc.storage.client,
                        cc.storage.owner_user_id,
                        explicit_model.as_deref(),
                        now_ms,
                    )
                })
                .unwrap_or_default();
            skipped_cooled_free = skipped;
            let cached_ids: Option<Vec<String>> = cc.data_root.and_then(|root| {
                let path = root
                    .join("runtime-catalog-cache")
                    .join(format!("opencode_u{}.json", cc.storage.owner_user_id));
                let doc: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
                Some(
                    doc["models"]
                        .as_array()?
                        .iter()
                        .filter_map(|row| row["id"].as_str().map(str::to_owned))
                        .collect(),
                )
            });
            let cached_free_ids: Vec<String> = cc
                .data_root
                .map(|root| {
                    crate::engine::tools::resource_brief::read_opencode_free_models(
                        root,
                        cc.storage.owner_user_id,
                    )
                })
                .unwrap_or_default();
            if let Some(chosen) = healthy.first().cloned().or_else(|| explicit_model.clone()) {
                let valid_model = match cached_ids {
                    Some(ref ids) if !ids.is_empty() => ids.iter().any(|id| id == &chosen),
                    _ => chosen.contains('/') && !chosen.starts_with('/') && !chosen.ends_with('/'),
                };
                if !valid_model {
                    return ToolRun::Finished {
                        output: format!(
                            "Error: OpenCode worker model `{chosen}` is not in the cached OpenCode CLI catalog"
                        ),
                        is_error: true,
                    };
                }
                worker_model = chosen.clone();
                opencode_fallback_models = healthy.into_iter().filter(|id| id != &chosen).collect();
                use_opencode = true;
                route_chosen_provider = Some("OpenCode CLI".to_owned());
                if tofu_resource_fabric::supply::is_authoritative_free_cli_model(
                    "opencode_acp",
                    &chosen,
                    &cached_free_ids,
                ) {
                    supply_resolution = "opencode_free_pool";
                    route_chosen_tier = Some("free");
                } else {
                    supply_resolution = "opencode_authorized_cli_model";
                    route_chosen_tier = Some("subscription");
                }
            } else if charter.auto_fallback_on_free_failure && !settings_opencode {
                supply_resolution = "native_fallback_prelaunch_all_free_cooled";
            } else {
                return ToolRun::Finished {
                    output: "Error: no OpenCode model supplied and no healthy free model in the runtime catalog cache; open Settings → Subscription Login → OpenCode to probe the catalog first".into(),
                    is_error: true,
                };
            }
        }
    } else if charter_prefers_opencode {
        if !route_external_admitted {
            route_skipped.push(opencode_admission_skipped_entry("charter_auto", work_class));
        } else {
            if tofu_oauth::opencode::find_cli().is_some() {
                let (healthy, skipped) = cc
                    .data_root
                    .map(|root| {
                        crate::engine::tools::resource_brief::select_healthy_opencode_models(
                            root,
                            cc.storage.client,
                            cc.storage.owner_user_id,
                            None,
                            now_ms,
                        )
                    })
                    .unwrap_or_default();
                skipped_cooled_free = skipped;
                if let Some((first, rest)) = healthy.split_first() {
                    worker_model = first.clone();
                    opencode_fallback_models = rest.to_vec();
                    use_opencode = true;
                    supply_resolution = "opencode_free_charter_auto";
                    route_chosen_provider = Some("OpenCode CLI".to_owned());
                    route_chosen_tier = Some("free");
                }
            }
            if !use_opencode
                && external_runtime_selection.is_none()
                && !skipped_cooled_free.is_empty()
            {
                supply_resolution = "native_fallback_prelaunch_all_free_cooled";
            }
        }
    }

    // Cost-optimal tiered supply selection via `tofu_resource_fabric::supply::plan_supply`:
    // when delegating to native execution without an explicit model override,
    // consult the owner's ResourceCharter + durable SupplyHealthLedger so:
    // - BulkFree / fast inspection tasks route to healthy Free/Local/cheap supply,
    // - DeepReasoning / StandardCoding tasks route to healthy strong primary supply,
    // - IndependentReview enforces cross-family diversity (`exclude_family`),
    // - Exhausted credentials (e.g. Bailian token-plan) are skipped automatically.
    let mut worker_fallback_model: Option<String> = None;
    if !use_opencode && external_runtime_selection.is_none() && explicit_model.is_none() {
        let effective_wc =
            infer_worker_work_class(work_class, effective_role_label, effective_tier);
        let parent_family = matches!(
            effective_wc,
            tofu_resource_fabric::supply::WorkClass::IndependentReview
        )
        .then(|| {
            let p_model = resolve_conversation_model(
                cc.storage.client,
                cc.storage.owner_user_id,
                cc.storage.conversation_id,
                None,
                cc.data_root,
            )
            .unwrap_or_default();
            infer_model_family(&p_model)
        })
        .flatten();
        let ledger = crate::engine::tools::resource_brief::load_supply_health(
            cc.storage.client,
            cc.storage.owner_user_id,
        );
        let (units, known_credentials) =
            crate::engine::tools::resource_brief::collect_owner_supply_and_credentials_with_authority(
                cc.storage.client,
                cc.data_root,
                cc.storage.owner_user_id,
                None,
            );
        let planned_choice = select_native_supply_choice(
            &units,
            effective_wc,
            charter.strategy,
            parent_family.as_deref(),
            &ledger,
            Some(&known_credentials),
            now_ms,
        );
        let planned_fallbacks = planned_choice
            .as_ref()
            .map(|choice| choice.fallbacks.clone())
            .unwrap_or_default();
        if effective_wc == tofu_resource_fabric::supply::WorkClass::LocalPrivate
            && planned_choice.is_none()
        {
            return ToolRun::Finished {
                output: "Error: work_class=local_private has no admitted local_hosted native model supply (configure a local vLLM/Ollama provider with an enabled offering or change work_class)".into(),
                is_error: true,
            };
        }
        // `deep_reasoning` always keeps the owner's configured native route;
        // only cheaper/local/review work classes (or unconfigured workers on
        // non-deep work) adopt the tiered supply plan's chosen model.
        if matches!(
            effective_wc,
            tofu_resource_fabric::supply::WorkClass::BulkFree
                | tofu_resource_fabric::supply::WorkClass::LocalPrivate
                | tofu_resource_fabric::supply::WorkClass::IndependentReview
        ) || (worker_model == "default"
            && effective_wc != tofu_resource_fabric::supply::WorkClass::DeepReasoning)
        {
            if let Some(choice) = planned_choice {
                route_chosen_provider = Some(choice.provider.clone());
                route_chosen_tier = Some(choice.tier);
                if choice.model != worker_model {
                    worker_fallback_model =
                        (worker_model != "default").then(|| worker_model.clone());
                    worker_model = choice.model;
                    supply_resolution = "supply_plan_tiered_cost_optimal";
                }
            }
        }
        if worker_fallback_model.is_none() {
            worker_fallback_model = planned_fallbacks.into_iter().find(|m| m != &worker_model);
        }
    }
    if worker_fallback_model.is_none() {
        if let Some(root) = cc.data_root {
            let cfg_dir = if root.join("config").is_dir() {
                root.join("config")
            } else {
                root.to_path_buf()
            };
            let saved = tofu_core_utils::server_config::read_saved(&cfg_dir);
            let fb = tofu_core_utils::server_config::default_fallback_model(&saved);
            if !fb.is_empty() && fb != worker_model {
                worker_fallback_model = Some(fb);
            }
        }
    }

    let route_work_class =
        infer_worker_work_class(work_class, effective_role_label, effective_tier);
    let mut route_chosen = serde_json::Map::new();
    route_chosen.insert("model".into(), json!(worker_model));
    route_chosen.insert("supply_resolution".into(), json!(supply_resolution));
    route_chosen.insert(
        "runtime".into(),
        json!(if use_opencode {
            "opencode_acp"
        } else {
            external_runtime_driver.unwrap_or("tofu_native")
        }),
    );
    if let Some(ref provider) = route_chosen_provider {
        route_chosen.insert("provider".into(), json!(provider));
    }
    if let Some(tier) = route_chosen_tier {
        route_chosen.insert("tier".into(), json!(tier));
    }
    let route_decision = json!({
        "work_class": route_work_class.as_str(),
        "resource_hints": resource_hints,
        "chosen": Value::Object(route_chosen),
        "chosen_model": worker_model,
        "skipped": route_skipped,
    });

    let acceptance = args
        .get("acceptance_criteria")
        .or_else(|| args.get("acceptance"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let context_note = args
        .get("context")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // If prerequisite assignments are still running/pending, park this worker as
    // `waiting_dependencies` without creating its worktree yet; `settle_delegated_worker_attempt`
    // will branch from the fresh post-prerequisite commit and launch it automatically.
    if !pending_deps.is_empty() {
        let now_ms_parked = now_unix_ms();
        let pending_launch = json!({
            "objective": objective,
            "context": context_note,
            "acceptance_criteria": acceptance,
            "title": title,
            "role": role_label,
            "tier": tier,
            "read_only": read_only,
            "use_worktree": use_worktree,
            "work_class": route_work_class.as_str(),
            "resource_hints": resource_hints,
            "worker_model": worker_model,
            "native_fallback_model": native_fallback_model,
            "use_opencode": use_opencode,
            "external_runtime_driver": external_runtime_driver,
            "external_runtime_selection": external_runtime_selection,
            "external_antigravity_account": external_antigravity_account,
            "opencode_fallback_models": opencode_fallback_models,
            "external_fallback_models": opencode_fallback_models,
            "auto_fallback_on_free_failure": charter.auto_fallback_on_free_failure,
            "review_spec": review_spec,
            "review_loop_id": review_loop_id,
            "parent_task_id": cc.storage.task_id,
            "route_decision": route_decision.clone(),
        });
        let parked_doc = json!({
            "owner": cc.storage.owner_user_id,
            "assignment_id": assignment_id,
            "worker_conversation_id": worker_conv_id,
            "parent_conversation_id": cc.storage.conversation_id,
            "project_path": project_path,
            "workspace": "",
            "branch": Value::Null,
            "base_commit": Value::Null,
            "title": title,
            "objective": objective,
            "acceptance_criteria": acceptance,
            "role": role_label,
            "tier": tier,
            "model": worker_model,
            "runtime": external_runtime_driver.unwrap_or("tofu"),
            "external_runtime": external_runtime_selection.clone().unwrap_or(Value::Null),
            "review_loop_id": review_loop_id,
            "read_only": read_only,
            "dependencies": dependencies,
            "waiting_on": pending_deps,
            "board_task_keys": board_task_keys,
            "pending_launch": pending_launch,
            "status": "waiting_dependencies",
            "route_decision": route_decision.clone(),
            "native_fallback_model": native_fallback_model.clone(),
            "turn_id": "",
            "attempt_id": "",
            "task_id": "",
            "created_at": now_iso(),
            "updated_at": now_iso(),
            "created_at_ms": now_ms_parked,
            "updated_at_ms": now_ms_parked,
        });
        let park_cmd = cc.storage.cmd_id(&format!("delegate-park:{assignment_id}"));
        if let Err(err) = record_put(
            cc.storage.client,
            cc.storage.owner_user_id,
            WORKER_ASSIGNMENT_NAMESPACE,
            &assignment_key,
            parked_doc,
            None,
            &park_cmd,
        ) {
            return ToolRun::Finished {
                output: format!("Error persisting parked assignment `{assignment_id}`: {err}"),
                is_error: true,
            };
        }
        return ToolRun::Finished {
            output: json!({
                "ok": true,
                "assignment_id": assignment_id,
                "worker_conversation_id": worker_conv_id,
                "model": worker_model,
                "supply_resolution": supply_resolution,
                "route_decision": route_decision,
                "status": "waiting_dependencies",
                "dependencies": dependencies,
                "waiting_on": pending_deps,
                "board_task_keys": board_task_keys,
                "note": "Worker is parked waiting for prerequisite assignments and will launch automatically (with fresh worktree + upstream context) as soon as all dependencies complete."
            })
            .to_string(),
            is_error: false,
        };
    }

    // If all prerequisites already completed and one or more unlanded
    // same-repo prerequisite commits exist, chain this worktree directly off
    // that commit (or synthesize an ephemeral multi-parent merge commit when
    // >= 2 unlanded prerequisite commits exist).
    let chained_base_ref =
        match resolve_prereq_base_ref(&project_dir, &project_path, &completed_prereq_docs) {
            Ok(base_ref) => base_ref,
            Err(conflict_detail) => {
                return ToolRun::Finished {
                    output: json!({
                        "ok": false,
                        "error": "dependency_merge_conflict",
                        "detail": conflict_detail,
                        "assignment_id": assignment_id,
                        "dependencies": dependencies,
                    })
                    .to_string(),
                    is_error: true,
                };
            }
        };
    let (worker_workspace, branch, base_sha) = match prepare_worker_workspace_from_ref(
        &project_dir,
        cc.data_root,
        &assignment_id,
        use_worktree,
        read_only,
        chained_base_ref.as_deref(),
    ) {
        Ok(ws) => ws,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error: {err}"),
                is_error: true,
            };
        }
    };
    let worker_workspace_str = normalize_project_path(&worker_workspace.to_string_lossy());

    let sibling_read_only_roots: Vec<String> = cc
        .data_root
        .map(|root| {
            let owner_roots =
                owner_project_workspace_roots(cc.storage.client, root, cc.storage.owner_user_id);
            let ws_path = Path::new(&worker_workspace_str);
            let proj_path = Path::new(&project_path);
            owner_sibling_read_only_roots(&owner_roots, &[ws_path, proj_path])
                .into_iter()
                .map(|p| normalize_project_path(&p.to_string_lossy()))
                .collect()
        })
        .unwrap_or_default();

    let mut prompt =
        format!("# Delegated Assignment ({assignment_id})\n\n## Objective\n{objective}");
    if let Some(ctx_text) = context_note {
        prompt.push_str(&format!("\n\n## Context\n{ctx_text}"));
    }
    if let Some(acc) = acceptance {
        prompt.push_str(&format!("\n\n## Acceptance & Verification\n{acc}"));
    }
    append_completed_prereqs_to_prompt(&mut prompt, &completed_prereq_docs);
    prompt.push_str(&format!(
        "\n\n## Workspace\n- Working directory: `{worker_workspace_str}`\n- Canonical project: `{project_path}`"
    ));
    if !sibling_read_only_roots.is_empty() {
        prompt.push_str(&format!(
            "\n- Owner cross-project read-only roots (read/search via `all_roots=true` or explicit path; writes stay confined to your working directory): {}",
            sibling_read_only_roots.join(", ")
        ));
    }
    if let Some(ref b) = branch {
        prompt.push_str(&format!("\n- Isolated git branch: `{b}`"));
    }
    if !resource_hints.is_empty() {
        prompt.push_str(&format!(
            "\n\n## Resource Hints from Coordinator\nProactively leverage these attached resources (inspect live details via `resource_brief`): {}",
            resource_hints.join(", ")
        ));
    }

    let now_ms = now_unix_ms();
    let scope = json!({
        "owner": cc.storage.owner_user_id,
        "assignmentId": assignment_id,
        "parentConversationId": cc.storage.conversation_id,
        "parentTaskId": cc.storage.task_id,
        "projectPath": project_path,
        "workspace": worker_workspace_str,
        "branch": branch,
        "baseCommit": base_sha,
        "title": title,
        "role": role_label,
        "readOnly": read_only,
        "createdAtMs": now_ms,
    });

    let mut worker_cfg = Map::new();
    worker_cfg.insert("model".into(), json!(worker_model));
    if let Some(ref fb) = worker_fallback_model {
        worker_cfg.insert("fallbackModel".into(), json!(fb));
    }
    worker_cfg.insert("workClass".into(), json!(route_work_class.as_str()));
    if !resource_hints.is_empty() {
        worker_cfg.insert("resourceHints".into(), json!(resource_hints));
    }
    if use_opencode {
        external_runtime_driver = Some("opencode_acp");
        external_runtime_selection = Some(opencode_selection.clone());
        worker_cfg.insert("externalRuntime".into(), opencode_selection.clone());
        worker_cfg.insert("nativeFallbackModel".into(), json!(native_fallback_model));
        worker_cfg.insert(
            "autoFallbackOnFreeFailure".into(),
            json!(charter.auto_fallback_on_free_failure),
        );
        if !opencode_fallback_models.is_empty() {
            worker_cfg.insert(
                "opencodeFallbackModels".into(),
                json!(opencode_fallback_models),
            );
            worker_cfg.insert(
                "externalFallbackModels".into(),
                json!(opencode_fallback_models),
            );
        }
    } else if let Some(ref ext_sel) = external_runtime_selection {
        worker_cfg.insert("externalRuntime".into(), ext_sel.clone());
        if let Some(ref acct) = external_antigravity_account {
            worker_cfg.insert(tofu_oauth::antigravity::ATTEMPT_ACCOUNT.into(), json!(acct));
        }
        worker_cfg.insert("nativeFallbackModel".into(), json!(native_fallback_model));
        worker_cfg.insert(
            "autoFallbackOnFreeFailure".into(),
            json!(charter.auto_fallback_on_free_failure),
        );
        if !opencode_fallback_models.is_empty() {
            worker_cfg.insert(
                "externalFallbackModels".into(),
                json!(opencode_fallback_models),
            );
        }
    }
    worker_cfg.insert("sessionRole".into(), json!("task_worker_l2"));
    worker_cfg.insert("projectPath".into(), json!(worker_workspace_str));
    worker_cfg.insert("workspace".into(), json!(worker_workspace_str));
    worker_cfg.insert("canonicalProjectPath".into(), json!(project_path));
    if !sibling_read_only_roots.is_empty() {
        worker_cfg.insert("readOnlyPaths".into(), json!(sibling_read_only_roots));
    }
    worker_cfg.insert("codeExecEnabled".into(), json!(!read_only));
    worker_cfg.insert("workerReadOnly".into(), json!(read_only));
    worker_cfg.insert(DELEGATED_WORKER_SCOPE_KEY.into(), scope.clone());

    let parent_folder_id = read_conversation_doc(
        cc.storage.client,
        cc.storage.owner_user_id,
        cc.storage.conversation_id,
        false,
    )
    .ok()
    .and_then(|doc| {
        doc.get("settings")
            .or_else(|| doc.pointer("/metadata/settings"))
            .and_then(|s| s.get("folderId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    });
    let mut defaults_settings = json!({
        "model": worker_model,
        "projectPath": worker_workspace_str,
        "canonicalProjectPath": project_path,
        "sessionRole": "task_worker_l2",
        "workerAssignmentId": assignment_id,
        "parentConversationId": cc.storage.conversation_id,
        "_coordinatorSource": cc.storage.conversation_id,
        "codeExecEnabled": !read_only,
        "workerReadOnly": read_only,
        DELEGATED_WORKER_SCOPE_KEY: scope.clone(),
    });
    if !sibling_read_only_roots.is_empty() {
        defaults_settings["readOnlyPaths"] = json!(sibling_read_only_roots);
    }
    if let Some(ref fid) = parent_folder_id {
        defaults_settings["folderId"] = json!(fid);
    }
    if let Some(ref ext_sel) = external_runtime_selection {
        defaults_settings["externalRuntime"] = ext_sel.clone();
    }
    if let Some(nf) = worker_cfg
        .get("nativeFallbackModel")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            (!native_fallback_model.trim().is_empty()).then_some(native_fallback_model.as_str())
        })
    {
        defaults_settings["nativeFallbackModel"] = json!(nf);
    }
    if let Some(auto_fb) = worker_cfg.get("autoFallbackOnFreeFailure") {
        defaults_settings["autoFallbackOnFreeFailure"] = auto_fb.clone();
    }
    if let Some(oc_fbs) = worker_cfg.get("opencodeFallbackModels") {
        defaults_settings["opencodeFallbackModels"] = oc_fbs.clone();
    }
    let defaults = json!({
        "allowCreate": true,
        "title": title,
        "createdAt": now_ms,
        "settings": defaults_settings,
    });

    // Persist the durable assignment record BEFORE starting the worker Turn so
    // a fast settlement callback (`settle_delegated_worker_turn`) can never race
    // ahead of record creation.
    let initial_assignment_doc = json!({
        "owner": cc.storage.owner_user_id,
        "assignment_id": assignment_id,
        "worker_conversation_id": worker_conv_id,
        "parent_conversation_id": cc.storage.conversation_id,
        "parent_task_id": cc.storage.task_id,
        "project_path": project_path,
        "workspace": worker_workspace_str,
        "branch": branch,
        "base_commit": base_sha,
        "title": title,
        "objective": objective,
        "acceptance_criteria": acceptance,
        "role": role_label,
        "tier": tier,
        "model": worker_model,
        "runtime": external_runtime_driver.unwrap_or("tofu"),
        "external_runtime": external_runtime_selection.clone().unwrap_or(Value::Null),
        "review_loop_id": review_loop_id,
        "read_only": read_only,
        "dependencies": dependencies,
        "board_task_keys": board_task_keys,
        "route_decision": route_decision.clone(),
        "native_fallback_model": native_fallback_model.clone(),
        "status": "pending",
        "turn_id": "",
        "attempt_id": "",
        "task_id": "",
        "created_at": now_iso(),
        "updated_at": now_iso(),
        "created_at_ms": now_ms,
        "updated_at_ms": now_ms,
    });
    let init_put_cmd = cc
        .storage
        .cmd_id(&format!("delegate-rec-init:{assignment_id}"));
    let init_ver = match record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        WORKER_ASSIGNMENT_NAMESPACE,
        &assignment_key,
        initial_assignment_doc.clone(),
        None,
        &init_put_cmd,
    ) {
        Ok(rec) => rec.get("version").and_then(Value::as_u64),
        Err(err) => {
            let cleanup = cleanup_managed_worker_worktree(
                &project_dir,
                &worker_workspace,
                branch.as_deref(),
                false,
                true,
            );
            if cleanup.get("ok").and_then(Value::as_bool) == Some(false) {
                eprintln!(
                    "[coordination] failed cleaning up worker worktree assignment={assignment_id}: {cleanup}"
                );
            }
            return ToolRun::Finished {
                output: format!(
                    "Error persisting assignment record before worker launch \
                     (op=record.put assignment={assignment_id} worker={worker_conv_id}): {err}"
                ),
                is_error: true,
            };
        }
    };

    let turn_cmd = cc.storage.cmd_id(&format!("delegate-turn:{assignment_id}"));
    let created = match enqueue_live_turn(
        cc.storage.client,
        cc.storage.owner_user_id,
        &worker_conv_id,
        &prompt,
        "virtual_user",
        worker_cfg,
        Some(defaults),
        None,
        true,
        false,
        &turn_cmd,
    ) {
        Ok(res) => res,
        Err(err) => {
            // Roll back the freshly created empty worktree and remove the
            // pending assignment record so failed delegations never leak disk
            // worktrees or orphan pending rows.
            let cleanup = cleanup_managed_worker_worktree(
                &project_dir,
                &worker_workspace,
                branch.as_deref(),
                false,
                true,
            );
            if cleanup.get("ok").and_then(Value::as_bool) == Some(false) {
                eprintln!(
                    "[coordination] failed rolling back worker worktree assignment={assignment_id}: {cleanup}"
                );
            }
            if let Err(del_err) = record_delete(
                cc.storage.client,
                cc.storage.owner_user_id,
                WORKER_ASSIGNMENT_NAMESPACE,
                &assignment_key,
                None,
                &cc.storage
                    .cmd_id(&format!("delegate-rec-rollback:{assignment_id}")),
            ) {
                eprintln!(
                    "[coordination] failed rolling back assignment record assignment={assignment_id}: {del_err}"
                );
            }
            return ToolRun::Finished {
                output: format!(
                    "Error dispatching delegated worker (op=turn.create_pair \
                     assignment={assignment_id} worker={worker_conv_id} \
                     parent={parent}): {err}",
                    parent = cc.storage.conversation_id,
                ),
                is_error: true,
            };
        }
    };

    let attempt_id = created["attempt"]["attemptId"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let turn_id = created["turn"]["turnId"]
        .as_str()
        .or_else(|| created["outputTurn"]["turnId"].as_str())
        .unwrap_or("")
        .to_owned();
    let task_id = created["attempt"]["taskId"]
        .as_str()
        .unwrap_or("")
        .to_owned();

    let mut assignment_doc = initial_assignment_doc;
    let running_now_ms = now_unix_ms();
    assignment_doc["status"] = json!("running");
    assignment_doc["turn_id"] = json!(turn_id);
    assignment_doc["attempt_id"] = json!(attempt_id);
    assignment_doc["task_id"] = json!(task_id);
    assignment_doc["updated_at"] = json!(now_iso());
    assignment_doc["updated_at_ms"] = json!(running_now_ms);
    let put_cmd = cc.storage.cmd_id(&format!("delegate-rec:{assignment_id}"));
    if let Err(err) = record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        WORKER_ASSIGNMENT_NAMESPACE,
        &assignment_key,
        assignment_doc,
        init_ver,
        &put_cmd,
    ) {
        // The worker may have already settled and bumped the version (or a
        // concurrent sweep may have prematurely marked the empty-attempt pending
        // row as `orphaned_no_live_worker`); re-read and merge safely.
        if let Ok(Some((_, mut live_doc, live_ver))) =
            find_assignment(cc.storage.client, cc.storage.owner_user_id, &assignment_id)
        {
            merge_enqueued_assignment_doc(
                &mut live_doc,
                &turn_id,
                &attempt_id,
                &task_id,
                &now_iso(),
                now_unix_ms(),
            );
            if let Err(merge_err) = record_put(
                cc.storage.client,
                cc.storage.owner_user_id,
                WORKER_ASSIGNMENT_NAMESPACE,
                &assignment_key,
                live_doc,
                live_ver,
                &cc.storage
                    .cmd_id(&format!("delegate-rec-merge:{assignment_id}")),
            ) {
                eprintln!(
                    "tool_delegate_project_work: assignment merge update failed assignment={assignment_id}: {merge_err}"
                );
                return ToolRun::Finished {
                    output: format!(
                        "Worker enqueued (op=record.put assignment={assignment_id} \
                         worker={worker_conv_id} parent={parent}) but assignment record update failed: \
                         initial={err}; merge={merge_err}",
                        parent = cc.storage.conversation_id,
                    ),
                    is_error: true,
                };
            }
        } else {
            return ToolRun::Finished {
                output: format!(
                    "Worker enqueued (op=record.put assignment={assignment_id} \
                     worker={worker_conv_id} parent={parent}) but assignment record update failed: {err}",
                    parent = cc.storage.conversation_id,
                ),
                is_error: true,
            };
        }
    }

    if !board_task_keys.is_empty() {
        sync_board_for_assignment_lifecycle(
            cc.storage.client,
            cc.storage.owner_user_id,
            &project_path,
            cc.storage.conversation_id,
            &assignment_id,
            &board_task_keys,
            BoardLifecycleSync::Dispatched,
        );
    }

    let mut review_loop_summary: Option<Value> = None;
    if let (Some(spec), Some(loop_id)) = (&review_spec, &review_loop_id) {
        let subject = spec["subject"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(objective);
        let binding_rev = record_get(
            cc.storage.client,
            cc.storage.owner_user_id,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(cc.storage.owner_user_id, &project_path),
        )
        .ok()
        .and_then(|row| row.get("version").and_then(Value::as_u64));
        let loop_record = json!({
            "loopId": loop_id,
            "owner": cc.storage.owner_user_id,
            "projectPath": project_path,
            "coordinatorId": cc.storage.conversation_id,
            "tenantId": cc.storage.client.tenant_id(),
            "bindingRevision": binding_rev,
            "title": title,
            "subject": subject,
            "reviewers": spec["reviewers"],
            "authorAssignmentId": assignment_id,
            "rounds": [],
            "outcome": Value::Null,
            "createdAt": now_ms,
            "updatedAt": now_ms,
        });
        let loop_key = review_loop_key(cc.storage.owner_user_id, &project_path, loop_id);
        if let Err(err) = record_put(
            cc.storage.client,
            cc.storage.owner_user_id,
            REVIEW_LOOP_NAMESPACE,
            &loop_key,
            loop_record.clone(),
            None,
            &cc.storage.cmd_id(&format!("review-loop-init:{loop_id}")),
        ) {
            return ToolRun::Finished {
                output: format!(
                    "Worker enqueued (assignment={assignment_id}) but review loop persistence failed ({loop_id}): {err}"
                ),
                is_error: true,
            };
        }
        review_loop_summary = Some(tofu_turn_lifecycle::review_loops::loop_summary(
            &loop_record,
            &[json!(assignment_id)],
            &[],
        ));
    }

    let note = if let Some(ref loop_id) = review_loop_id {
        format!(
            "Worker is executing asynchronously inside independent review loop {loop_id}. Pass all pending loop_ids together in one poll (or yield for settlement wakeup) to advance review rounds until pass or impasse."
        )
    } else {
        "Worker is executing asynchronously with workspace/shell and charter-granted resource tools and will automatically wake you upon completion; dispatch any remaining independent tasks now and yield (or inspect via conversations_snapshot / conversation_watch instead of blocking poll waits).".to_owned()
    };
    let mut tool_output = json!({
        "ok": true,
        "assignment_id": assignment_id,
        "worker_conversation_id": worker_conv_id,
        "workspace": worker_workspace_str,
        "branch": branch,
        "model": worker_model,
        "supply_resolution": supply_resolution,
        "route_decision": route_decision,
        "status": "running",
        "turn_id": turn_id,
        "attempt_id": attempt_id,
        "task_id": task_id,
        "note": note
    });
    if let Some(ref loop_id) = review_loop_id {
        tool_output["review_loop_id"] = json!(loop_id);
    }
    if let Some(summary) = review_loop_summary {
        tool_output["review_loop"] = summary;
    }
    if let Some(wc) = work_class {
        tool_output["work_class"] = json!(wc.as_str());
    }
    if let Some(driver) = external_runtime_driver {
        tool_output["runtime"] = json!(driver);
    }
    if use_opencode {
        tool_output["native_fallback_model"] = json!(native_fallback_model);
        tool_output["auto_fallback_on_free_failure"] = json!(charter.auto_fallback_on_free_failure);
        if !opencode_fallback_models.is_empty() {
            tool_output["opencode_fallback_models"] = json!(opencode_fallback_models);
        }
    }
    if !skipped_cooled_free.is_empty() {
        tool_output["skipped_cooled_free_models"] = json!(skipped_cooled_free);
    }
    ToolRun::Finished {
        output: tool_output.to_string(),
        is_error: false,
    }
}

/// Resolve the base commit for a downstream worker from its completed
/// same-repo unlanded prerequisite assignments:
/// - `0` unlanded commits -> `Ok(None)` (branch off HEAD or ahead integration ref)
/// - `1` unlanded commit -> `Ok(Some(commit_sha))`
/// - `>= 2` unlanded commits -> synthesize an ephemeral ref-free multi-parent
///   merge commit via `git merge-tree --write-tree` + `git commit-tree` without
///   touching the canonical checkout; returns `Err("dependency_merge_conflict: ...")`
///   ONLY on true textual merge conflicts.
pub(in crate::engine::tools) fn resolve_prereq_base_ref(
    project_dir: &Path,
    project_path: &str,
    completed_prereqs: &[Value],
) -> Result<Option<String>, String> {
    let norm_proj = normalize_project_path(project_path);
    let mut commits: Vec<String> = Vec::new();
    for up in completed_prereqs {
        let up_proj = up["project_path"]
            .as_str()
            .map(normalize_project_path)
            .unwrap_or_default();
        if up_proj != norm_proj {
            continue;
        }
        if up.get("landed").and_then(Value::as_bool) == Some(true)
            || up.get("review_status").and_then(Value::as_str) == Some("landed")
        {
            continue;
        }
        let Some(head) = up["head_commit"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let base = up["base_commit"].as_str().map(str::trim).unwrap_or("");
        if head == base {
            continue;
        }
        if is_git_repo(project_dir) && git_is_ancestor(project_dir, head, "HEAD").unwrap_or(false) {
            continue;
        }
        if !commits.iter().any(|existing| existing == head) {
            commits.push(head.to_owned());
        }
    }
    match commits.len() {
        0 => Ok(None),
        1 => Ok(commits.into_iter().next()),
        _ => {
            if !is_git_repo(project_dir) {
                return Ok(None);
            }
            let merged = tofu_project::git_landing_engine::synthesize_multi_parent_merge_commit(
                project_dir,
                "HEAD",
                &commits,
            )
            .map_err(|err| format!("dependency_merge_conflict: {err}"))?;
            if merged.get("status").and_then(Value::as_str) == Some("ok") {
                Ok(merged
                    .get("commit")
                    .and_then(Value::as_str)
                    .map(str::to_owned))
            } else {
                let paths: Vec<&str> = merged
                    .get("paths")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let conflicting = merged
                    .get("conflictingCommit")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let reason = merged
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("prerequisite commits conflict");
                Err(format!(
                    "dependency_merge_conflict: failed combining prerequisite commits {commits:?} at {conflicting} ({reason}); conflicting paths: [{}]",
                    paths.join(", ")
                ))
            }
        }
    }
}

pub(in crate::engine::tools) enum BoardLifecycleSync<'a> {
    Dispatched,
    Settled {
        status: &'a str,
        head_commit: Option<&'a str>,
        error_detail: Option<&'a str>,
    },
    Reviewed {
        action: &'a str,
        landed: bool,
        landed_sha: Option<&'a str>,
        landed_tier: Option<&'a str>,
        evidence: Option<&'a str>,
        read_only: bool,
        no_change_reason: Option<&'a str>,
    },
    Cancelled {
        reason: &'a str,
    },
}

pub(in crate::engine::tools) fn extract_board_task_keys(doc: &Value) -> Vec<String> {
    doc.get("board_task_keys")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}
