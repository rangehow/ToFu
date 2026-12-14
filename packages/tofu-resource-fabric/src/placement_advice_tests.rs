use super::*;
use crate::registered;

#[test]
fn move_requirements_use_the_shared_selector_and_reject_current_placement_fields() {
    let input = json!({
        "workspace_move":{"workspace":"Project","destination_node":"Build node","alias":"files"},
        "runtimes":["git"],
        "services":{"DATABASE_ADDR":"tofu://service/db"}
    });
    let request = AdviceRequest::parse(&input).unwrap();
    let movement = request.workspace_move().unwrap().unwrap();
    let WorkspaceMovePlacement::Selected(selection) = movement.selection else {
        panic!("a named destination uses the exact move selector");
    };
    assert_eq!(selection.destination_node, "Build node");
    assert_eq!(selection.alias.as_deref(), Some("files"));
    assert!(movement.runtimes.unwrap().contains("git"));
    assert_eq!(
        movement.services.unwrap().service_ids(),
        [ServiceId::parse("db").unwrap()].into()
    );

    let search = AdviceRequest::parse(&json!({
        "workspace_move":{"workspace":"Project","workspace_exec":true},"runtimes":["git"]
    }))
    .unwrap();
    assert!(
        matches!(search.workspace_move().unwrap().unwrap().selection,
        WorkspaceMovePlacement::Search(search) if search.workspace_exec)
    );
    assert!(AdviceRequest::parse(&json!({
        "workspace_move":{"workspace":"Project","destination_path":"/ambiguous"}
    }))
    .is_err());

    for field in [
        json!({"workspace":"Project"}),
        json!({"execute":true}),
        json!({"network":"tofu://service/db"}),
    ] {
        let mut conflicting = input.clone();
        conflicting
            .as_object_mut()
            .unwrap()
            .extend(field.as_object().unwrap().clone());
        let request = AdviceRequest::parse(&conflicting).unwrap();
        assert!(matches!(request.workspace_move(), Err(error) if error.code == codes::INVALID));
    }
}

#[test]
fn saved_workspace_requirements_are_visible_and_fill_only_omitted_categories() {
    let config = json!({
        "home_roots":[{"resource_id":"work","name":"Work","path":"/workspace-fixture"}],
        "grants":[{"id":"owner","node_id":"home","resource_id":"work",
            "capabilities":["workspace.read","workspace.write","workspace.exec"]}],
        "workspaces":[{"id":"project","name":"Project","bindings":[
            {"alias":"files","node_id":"home","resource_id":"work","mode":"read_write","primary":true}
        ]}]
    });
    let set = |requirements| {
        serde_json::from_value::<crate::changes::ChangeIntent>(json!({
        "operation":"set_workspace_requirements","workspace":"project","workspace_requirements":requirements
    })).unwrap()
    };
    let saved = json!({
        "runtimes":["unobserved-runtime-fixture"],"services":{"DATABASE_ADDR":"tofu://service/db"}
    });
    let config = set(saved.clone())
        .next_config(config.as_object().unwrap().clone(), "")
        .unwrap();
    let inventory = registered::project(&config, vec![], vec![], 1.0).unwrap();
    let read = AdviceRequest::parse(&json!({"workspace":"Project"})).unwrap();
    assert_eq!(
        advise(&inventory, read, 1.0).unwrap().summary["workspace_requirements"],
        saved
    );
    let execute = AdviceRequest::parse(&json!({"workspace":"Project","execute":true})).unwrap();
    assert!(execute.has_shared_network_requirements(&config));
    assert!(advise(&inventory, execute, 1.0)
        .unwrap_err()
        .message
        .contains("unobserved-runtime-fixture"));

    let one_off =
        AdviceRequest::parse(&json!({"workspace":"Project","execute":true,"runtimes":[]})).unwrap();
    assert_eq!(
        advise(&inventory, one_off, 1.0)
            .unwrap()
            .command
            .unwrap()
            .arguments(),
        json!({
            "cwd":"tofu://workspace/project/files/","services":{"DATABASE_ADDR":"tofu://service/db"},"runtimes":[]
        })
    );
    let clean = AdviceRequest::parse(&json!({
        "workspace":"Project","execute":true,"runtimes":[],"services":{}
    }))
    .unwrap();
    assert!(!clean.has_shared_network_requirements(&config));
    assert_eq!(
        advise(&inventory, clean, 1.0)
            .unwrap()
            .command
            .unwrap()
            .arguments(),
        json!({"cwd":"tofu://workspace/project/files/","services":{},"runtimes":[]})
    );
    let cleared = set(json!({})).next_config(config, "").unwrap();
    assert!(cleared["workspaces"][0].get("requirements").is_none());
}

#[test]
fn alternatives_preserve_explicit_scope_and_require_existing_grants_for_automatic_selection() {
    let config = json!({
        "home_roots":[
            {"resource_id":"approved","name":"Approved","path":"/approved"},
            {"resource_id":"writable","name":"Writable","path":"/writable"},
            {"resource_id":"inspect","name":"Inspect","path":"/inspect","read_only":true}
        ],
        "grants":[
            {"id":"approved-exec","node_id":"home","resource_id":"approved",
                "capabilities":["workspace.read","workspace.write","workspace.exec"]},
            {"id":"writable-only","node_id":"home","resource_id":"writable",
                "capabilities":["workspace.read","workspace.write"]},
            {"id":"inspect-only","node_id":"home","resource_id":"inspect","capabilities":["workspace.read"]}
        ],
        "workspaces":[
            {"id":"approved","name":"First project","bindings":[
                {"alias":"files","node_id":"home","resource_id":"approved","mode":"read_write"}
            ]},
            {"id":"writable","name":"Second project","bindings":[
                {"alias":"files","node_id":"home","resource_id":"writable","mode":"read_write"}
            ]},
            {"id":"inspect","name":"Inspection","bindings":[
                {"alias":"files","node_id":"home","resource_id":"inspect","mode":"read_only"}
            ]}
        ]
    });
    let inventory = registered::project(config.as_object().unwrap(), vec![], vec![], 1.0).unwrap();
    let approved = "tofu://workspace/approved/files/";
    let pending = "tofu://workspace/writable/files/";
    let mut explicit = AdviceRequest::parse(&json!({
        "workspace_candidates":["Removed project", "Second project", pending, "First project"], "execute":true
    })).unwrap();
    let candidates = explicit
        .take_workspace_alternatives(&inventory, 1.0)
        .unwrap()
        .unwrap();
    assert_eq!(candidates.addresses, [pending, approved]);
    assert!(candidates.may_review);
    assert_eq!(candidates.unresolved.len(), 1);
    assert!(candidates.unresolved[0].contains(codes::UNKNOWN_WORKSPACE));
    let fixed = explicit.for_workspace_candidate(approved.into());
    let plan = advise(&inventory, fixed, 1.0).unwrap();
    assert_eq!(plan.command.unwrap().cwd, approved);

    let mut automatic = AdviceRequest::parse(&json!({
        "workspace_candidates":"registered", "execute":true
    }))
    .unwrap();
    let candidates = automatic
        .take_workspace_alternatives(&inventory, 1.0)
        .unwrap()
        .unwrap();
    assert_eq!(candidates.addresses, [approved]);
    assert!(!candidates.may_review);
    for input in [
        json!({"workspace_candidates":[], "execute":true}),
        json!({"workspace_candidates":"registered"}),
        json!({"workspace_candidates":"registered", "workspace":"First project", "execute":true}),
        json!({"workspace_candidates":["First project"], "path":"files/src", "execute":true}),
    ] {
        assert_eq!(
            AdviceRequest::parse(&input)
                .unwrap()
                .take_workspace_alternatives(&inventory, 1.0)
                .err()
                .unwrap()
                .code,
            codes::INVALID
        );
    }
}

#[test]
fn writable_binding_keeps_pending_execution_requirements_for_live_home_checks() {
    let config = json!({
        "home_roots":[{"resource_id":"source","name":"Source","path":"/work"}],
        "grants":[{"id":"read-write","node_id":"home","resource_id":"source",
            "capabilities":["workspace.read","workspace.write"]}],
        "workspaces":[{"id":"project","name":"Project","bindings":[
            {"alias":"files","node_id":"home","resource_id":"source","mode":"read_write"}
        ]}]
    });
    let mut inventory =
        registered::project(config.as_object().unwrap(), vec![], vec![], 1.0).unwrap();
    let input = json!({"workspace":"tofu://workspace/project/files/subdir", "execute":true,
        "services":{"FILE_URL":"https://example.com/file"}});
    let plan = advise(&inventory, AdviceRequest::parse(&input).unwrap(), 1.0).unwrap();
    assert!(plan.summary.get("execution").is_none());
    assert_eq!(
        plan.command.unwrap().arguments(),
        json!({
            "cwd":"tofu://workspace/project/files/subdir",
            "services":input["services"],
            "runtimes":[],
        })
    );
    inventory.grants[0]
        .capabilities
        .insert(crate::capability::capability("workspace.exec"));
    let plan = advise(&inventory, AdviceRequest::parse(&input).unwrap(), 1.0).unwrap();
    assert_eq!(plan.summary["execution"]["node"], "home");
}

#[test]
fn shared_network_address_uses_home_by_default_and_preserves_observed_target_input() {
    let inventory = registered::project(&serde_json::Map::new(), vec![], vec![], 1.0).unwrap();
    let input = AdviceRequest::parse(&json!({"network":"https://Example.com/page"})).unwrap();
    let route = advise(&inventory, input, 1.0)
        .unwrap()
        .shared_route
        .unwrap();
    assert_eq!(route.consumer, inventory.home.node_id);
    let SharedRouteTarget::PublicPage(page) = route.target else {
        panic!("Expected a public page address.");
    };
    assert_eq!(page.target(), "https://example.com/page");
    let input = AdviceRequest::parse(&json!({"network":"tofu://service/builds"})).unwrap();
    let route = advise(&inventory, input, 1.0)
        .unwrap()
        .shared_route
        .unwrap();
    assert!(matches!(route.target, SharedRouteTarget::NamedService(id) if id.as_str() == "builds"));

    for target in [
        "https://example.com/?token=fixture",
        "http://127.0.0.1/",
        "database:5432",
    ] {
        let input = AdviceRequest::parse(&json!({"network":target})).unwrap();
        assert_eq!(
            advise(&inventory, input, 1.0).unwrap_err().code,
            codes::INVALID
        );
    }
    let observed = json!({"network":{"target":"internal","protocol":"tcp"}});
    let input = AdviceRequest::parse(&observed).unwrap();
    assert_eq!(
        serde_json::to_value(input).unwrap()["network"],
        observed["network"]
    );
}

#[test]
fn chat_placement_uses_the_registered_binding_and_refuses_undelegated_execution() {
    let config = json!({
        "home_roots":[{"resource_id":"source","name":"Source","path":"/work","filesystem_id":"disk"}],
        "grants":[{"id":"read","node_id":"home","resource_id":"source","capabilities":["workspace.read"]}],
        "workspaces":[{"id":"project","name":"Project","bindings":[
            {"alias":"files","node_id":"home","resource_id":"source","mode":"read_only","primary":true}
        ]}]
    });
    let inventory = registered::project(config.as_object().unwrap(), vec![], vec![], 1.0).unwrap();
    let input = json!({"workspace_id":"project","path":"files/hello.txt"});
    let answer = advise(
        &inventory,
        serde_json::from_value(input.clone()).unwrap(),
        1.0,
    )
    .unwrap();
    assert_eq!(
        answer.summary,
        json!({
            "evidence":"authorized_resource_placement",
            "storage":{"node":"home","resource":"source","transport":"local","address":"tofu://workspace/project/files/hello.txt"}
        })
    );
    let alternate =
        AdviceRequest::parse(&json!({"workspace":"Project","path":"files/with space.txt"}))
            .unwrap();
    let by_name = advise(&inventory, alternate, 1.0).unwrap();
    assert_eq!(
        by_name.summary["storage"]["address"],
        "tofu://workspace/project/files/with%20space.txt"
    );
    let uri = AdviceRequest::parse(
        &json!({"workspace":"tofu://workspace/project/files/with%20space.txt"}),
    )
    .unwrap();
    assert_eq!(
        advise(&inventory, uri, 1.0).unwrap().summary,
        by_name.summary
    );
    let unknown =
        AdviceRequest::parse(&json!({"workspace":"tofu://workspace/project/unknown/"})).unwrap();
    assert_eq!(
        advise(&inventory, unknown, 1.0).unwrap_err().code,
        codes::UNKNOWN_ALIAS
    );
    let mut multiple = config;
    multiple["home_roots"].as_array_mut().unwrap().push(json!({
        "resource_id":"archive","name":"Archive","path":"/archive","filesystem_id":"archive-disk"
    }));
    multiple["grants"].as_array_mut().unwrap().push(json!({
        "id":"archive-read","node_id":"home","resource_id":"archive","capabilities":["workspace.read"]
    }));
    multiple["workspaces"][0]["bindings"].as_array_mut().unwrap().push(json!({
        "alias":"archive","node_id":"home","resource_id":"archive","mode":"read_only","primary":false
    }));
    let primary = registered::project(multiple.as_object().unwrap(), vec![], vec![], 1.0).unwrap();
    let by_workspace = AdviceRequest::parse(&json!({"workspace":"Project"})).unwrap();
    assert_eq!(
        advise(&primary, by_workspace, 1.0).unwrap().summary["storage"]["address"],
        "tofu://workspace/project/files/"
    );
    let mut selected = WorkspaceSelector {
        workspace: "project".into(),
        path: Some("archive/docs".into()),
    };
    let (id, alias, relative) = selected.resolve(&primary.workspaces).unwrap();
    assert_eq!(
        logical_workspace_uri(&id, &alias, &relative),
        "tofu://workspace/project/archive/docs"
    );
    selected.path = Some("../other".into());
    assert_eq!(
        selected.resolve(&primary.workspaces).unwrap_err().code,
        codes::PATH_ESCAPE
    );
    let command_args = CommandAdvice {
        cwd: logical_workspace_uri(&id, &alias, &relative),
        services: Default::default(),
        runtimes: ["git".into()].into(),
    }
    .arguments();
    assert_eq!(command_args["runtimes"], json!(["git"]));
    let mut command = input;
    command["execute"] = json!(true);
    let denied = advise(&inventory, serde_json::from_value(command).unwrap(), 1.0).unwrap_err();
    assert!(
        denied
            .reasons
            .iter()
            .any(|reason| reason.contains("workspace.exec")),
        "{denied:?}"
    );
}
