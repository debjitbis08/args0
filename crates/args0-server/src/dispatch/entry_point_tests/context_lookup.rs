use super::*;
use crate::mcp::{append_hub_tools, execute_hub_tool};
use serde_json::Value;

fn turn(fx: &DispatchFixture) -> McpTurnContext {
    McpTurnContext {
        run_id: "test".into(),
        invocation_id: 1,
        worktree_slug: "thread-main".into(),
        worktree_path: fx.wt.clone(),
        target_node: "local".into(),
        provenance: Default::default(),
        cancel_rx: watch::channel(false).1,
        git_policy: GitPolicy::ReviewGated,
        binding_id: None,
        conversation_incarnation: None,
    }
}

fn enable(fx: &DispatchFixture) {
    let mut cfg = fx.state.config.write().unwrap();
    cfg.optimizer.entry_points.context_lookup_roles = vec!["*".into()];
    cfg.optimizer.max_tool_output_chars = 0;
}

async fn call(fx: &DispatchFixture, turn: &McpTurnContext, args: Value) -> Result<Value, String> {
    let role = fx
        .cfg
        .roles
        .iter()
        .find(|r| r.role_class == RoleClass::Reviewer)
        .unwrap();
    execute_hub_tool(
        &fx.state,
        role,
        "main",
        false,
        false,
        turn,
        "context_lookup",
        args,
    )
    .await
}

async fn lookup(fx: &DispatchFixture, queries: Value) -> Value {
    call(fx, &turn(fx), json!({"queries":queries}))
        .await
        .unwrap()
}

#[tokio::test]
async fn discovery_and_execution_share_role_gate() {
    let fx = DispatchFixture::new().await;
    let role = fx
        .cfg
        .roles
        .iter()
        .find(|r| r.role_class == RoleClass::Reviewer)
        .unwrap();
    let listed = || {
        let mut tools = crate::mcp::list_tools_for_role(role, false, false);
        append_hub_tools(&mut tools, &fx.state.config_snapshot(), role);
        tools.iter().any(|v| v["name"] == "context_lookup")
    };
    let args = json!({"queries":[{"op":"definitions","symbol":"helper"}]});
    assert!(!listed());
    assert_eq!(
        call(&fx, &turn(&fx), args.clone()).await.unwrap_err(),
        format!(
            "Tool `context_lookup` is not enabled for role @{}",
            role.name
        )
    );
    enable(&fx);
    assert!(listed());
    assert!(call(&fx, &turn(&fx), args.clone()).await.is_ok());
    fx.state
        .config
        .write()
        .unwrap()
        .optimizer
        .entry_points
        .context_lookup_roles = vec![role.name.to_uppercase()];
    assert!(listed());
    fx.state
        .config
        .write()
        .unwrap()
        .optimizer
        .entry_points
        .enabled = false;
    assert!(!listed());
    assert!(call(&fx, &turn(&fx), args).await.is_err());
}

#[tokio::test]
async fn mixed_batch_tracks_shortened_file_and_moved_definition() {
    let fx = DispatchFixture::with_tree(
        &[
            ("api.rs", "pub fn reconcile() {\n// x\n}\n"),
            ("use.rs", "reconcile();\n"),
            ("tests/t.rs", "fn test_it() { reconcile(); }\n"),
        ],
        &[("api.rs", Some("\npub fn reconcile() {}\n"))],
    )
    .await;
    enable(&fx);
    let r=lookup(&fx,json!([
        {"op":"impact","symbol":"reconcile"},{"op":"bogus"},{"op":"definitions","symbol":"bad.name"},
        {"op":"read","path":"api.rs","start_line":1,"end_line":3},{"op":"definitions","symbol":"fn reconcile"},
        {"op":"tests","path":"api.rs"},{"op":"tests","symbol":"reconcile"},{"op":"references","symbol":"reconcile"}
    ])).await;
    assert_eq!(r["dirty"], true);
    assert!(r["revision"].is_string());
    let rows = &r["results"];
    for (i, status) in [
        "ok",
        "invalid",
        "invalid",
        "stale_span",
        "ok",
        "ok",
        "ok",
        "ok",
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(rows[i]["status"], *status, "{r}");
    }
    assert_eq!(rows[3]["line_count"], 2);
    assert_eq!(rows[4]["matches"][0]["line"], 2);
    assert_eq!(rows[5]["matches"], rows[6]["matches"]);
    assert_eq!(rows[5]["matches"][0]["path"], "tests/t.rs");
    assert_eq!(rows[7]["matches"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn path_denials_are_indistinguishable() {
    let fx = DispatchFixture::new().await;
    enable(&fx);
    std::fs::create_dir(fx.wt.join("sub")).unwrap();
    for path in [".env", "sub/.env.local", "secret.pt", "state.db"] {
        std::fs::write(fx.wt.join(path), "SECRET").unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(fx.temp.join("repo/read.rs"), fx.wt.join("escape")).unwrap();
    let queries = [
        "../x",
        "/etc/passwd",
        ".git/config",
        ".env",
        "sub/.env.local",
        "secret.pt",
        "escape",
        "state.db",
    ]
    .map(|path| json!({"op":"read","path":path,"start_line":1,"end_line":1}));
    let r = lookup(&fx, json!(queries)).await;
    for row in r["results"].as_array().unwrap() {
        assert_eq!(row["status"], "denied_path", "{r}");
        assert_eq!(row["reason"], "path is not available");
        assert_eq!(row["matches"], json!([]));
    }
}

#[tokio::test]
async fn remote_and_missing_trees_never_fall_back() {
    let fx = DispatchFixture::new().await;
    enable(&fx);
    let mut t = turn(&fx);
    let args = json!({"worktree_path":fx.temp.join("repo"),"target_node":"local","queries":[{"op":"read","path":"read.rs","start_line":1,"end_line":1},{"op":"definitions","symbol":"helper"}]});
    for node in ["runner", "local"] {
        t.target_node = node.into();
        if node == "local" {
            t.worktree_path = fx.temp.join("missing");
        }
        let r = call(&fx, &t, args.clone()).await.unwrap();
        assert!(!r.to_string().contains("helper"));
        for row in r["results"].as_array().unwrap() {
            assert_eq!(row["status"], "unavailable");
        }
    }
}

#[tokio::test]
async fn reads_respect_unicode_crlf_and_fair_serialized_budgets() {
    let body = format!("{}\r\nfin\r\n", "é😀\"".repeat(5000));
    let fx =
        DispatchFixture::with_tree(&[("body.txt", &body), ("small.rs", "fn small() {}\n")], &[])
            .await;
    enable(&fx);
    let queries = json!([{"op":"read","path":"body.txt","start_line":1,"end_line":2},{"op":"definitions","symbol":"small"}]);
    for (requested, budget) in [
        (1, 256),
        (256, 256),
        (1000, 1000),
        (4000, 4000),
        (50000, 12000),
        (8000, 700),
    ] {
        if budget == 700 {
            fx.state
                .config
                .write()
                .unwrap()
                .optimizer
                .max_tool_output_chars = 700;
        }
        let r = call(
            &fx,
            &turn(&fx),
            json!({"queries":queries,"max_chars":requested}),
        )
        .await
        .unwrap();
        assert_eq!(r["budget"], budget);
        assert!(r.to_string().chars().count() <= budget);
        assert_eq!(r["truncated"], true);
        if budget >= 700 {
            assert_eq!(r["results"][1]["status"], "ok", "{r}");
            let row = &r["results"][0]["matches"][0];
            assert_eq!(row["excerpt_truncated"], true);
            assert!(body.starts_with(row["excerpt"].as_str().unwrap()));
        }
    }
    let exact = "mé😀\r\nend\r\n";
    std::fs::write(fx.wt.join("body.txt"), exact).unwrap();
    let r = lookup(&fx, json!([queries[0]])).await;
    assert_eq!(r["results"][0]["matches"][0]["excerpt"], exact);
    let r = call(
        &fx,
        &turn(&fx),
        json!({"queries":vec![queries[0].clone();8],"max_chars":256}),
    )
    .await
    .unwrap();
    assert!(r.to_string().chars().count() <= 256);
    assert_eq!(r["results"].as_array().unwrap().len(), 8);
}

#[tokio::test]
async fn ambiguous_reads_need_path_and_ignore_worker_history() {
    let fx = DispatchFixture::with_tree(
        &[
            ("a.rs", "fn duplicated() {}\n"),
            ("b.rs", "fn duplicated() { other(); }\n"),
        ],
        &[],
    )
    .await;
    enable(&fx);
    let q = json!([{"op":"definitions","symbol":"duplicated"},{"op":"read","symbol":"duplicated"},{"op":"read","symbol":"duplicated","path":"b.rs"}]);
    let first = lookup(&fx, q.clone()).await;
    for i in 0..2 {
        let row = &first["results"][i];
        assert_eq!(row["status"], "ambiguous");
        assert_eq!(row["matches"].as_array().unwrap().len(), 2);
        assert!(!row.to_string().contains("excerpt"));
    }
    assert_eq!(
        first["results"][2]["matches"][0]["excerpt"],
        "fn duplicated() { other(); }\n"
    );
    fx.state
        .store
        .insert_message(
            "main",
            MessageKind::Result,
            Some("Coder"),
            "HISTORY_MARKER",
            &[],
            None,
            None,
            None,
            &Default::default(),
        )
        .unwrap();
    fx.state
        .repo_analysis
        .refresh(fx.state.config_snapshot(), fx.state.store.clone(), false)
        .await
        .unwrap();
    let after = lookup(&fx, q).await;
    assert_eq!(first, after);
    assert!(!after.to_string().contains("HISTORY_MARKER"));
}

#[tokio::test]
async fn batch_size_and_missing_index() {
    let fx = DispatchFixture::new().await;
    enable(&fx);
    for n in [0, 9] {
        assert_eq!(
            call(&fx, &turn(&fx), json!({"queries":vec![json!({});n]}))
                .await
                .unwrap_err(),
            "context_lookup accepts 1 to 8 queries"
        );
    }
    fx.state
        .config
        .write()
        .unwrap()
        .ignore_paths
        .push("other.rs".into());
    let r=lookup(&fx,json!([{"op":"definitions","symbol":"helper"},{"op":"read","path":"read.rs","start_line":1,"end_line":1}])).await;
    assert_eq!(r["results"][0]["status"], "index_missing");
    assert_eq!(r["results"][1]["status"], "ok");
}
