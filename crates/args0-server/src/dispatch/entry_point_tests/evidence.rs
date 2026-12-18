use super::*;
use args0_core::checks::{CheckSpec, CheckStatus};
use args0_core::config::project_id;

async fn rotate(
    f: &DispatchFixture,
    cfg: &ProjectConfig,
    conversation: &str,
    role: &Role,
    isolated: bool,
) -> (ContextPacket, Value) {
    let (packet, _, obs) = f
        .assemble(
            cfg,
            role,
            conversation,
            "Continue",
            true,
            isolated,
            vec![Turn {
                role: "user".into(),
                content: "Prior task".into(),
            }],
            Some((SessionRotationReason::ContextCeiling, 42000)),
        )
        .await;
    (packet, observation_meta(&obs, role))
}

#[tokio::test]
async fn rotation_scopes_live_evidence_and_invalidates_policy() {
    let f = DispatchFixture::new().await;
    let mut cfg = f.cfg.clone();
    let role = &cfg.roles[0].clone();
    let project = project_id(&f.state.project_root);
    let rows = || f.state.store.evidence(&project, "main").unwrap();
    let msg=f.state.store.insert_message("main",MessageKind::Result,Some(&role.name),"done",&[],None,None,None,&HashMap::from([
        ("tool_calls".into(),json!([
            {"status":"completed","kind":"read","input":{"path":"active.rs","start_line":2,"end_line":2}},
            {"status":"failed","kind":"read","input":{"path":"active.rs"}}
        ])),("diff_files".into(),json!([{"path":"read.rs"}]))
    ])).unwrap();
    assert!(!evidence_cache::allowed(&cfg, role, false));
    let (before, off) = rotate(&f, &cfg, "main", role, false).await;
    assert!(off.get("evidence_reuse").is_none() && rows().is_empty());
    cfg.optimizer.entry_points.evidence_reuse = true;
    evidence_cache::capture(&f.state, &cfg, &msg, &f.wt, None).unwrap();
    assert_eq!(rows().len(), 2);
    let (after, _) = rotate(&f, &f.cfg, "main", role, false).await;
    assert_eq!(
        serde_json::to_vec(&before).unwrap(),
        serde_json::to_vec(&after).unwrap()
    );
    for class in [RoleClass::Worker, RoleClass::Reviewer] {
        let mut reviewer = role.clone();
        reviewer.role_class = class;
        assert!(!evidence_cache::allowed(&cfg, &reviewer, true));
        let (control, _) = rotate(&f, &f.cfg, "main", &reviewer, true).await;
        let (review, obs) = rotate(&f, &cfg, "main", &reviewer, true).await;
        assert!(obs.get("evidence_reuse").is_none());
        assert_eq!(
            serde_json::to_vec(&control).unwrap(),
            serde_json::to_vec(&review).unwrap()
        );
    }
    f.state
        .store
        .create_conversation(Some("other"), "other")
        .unwrap();
    let (other, obs) = rotate(&f, &cfg, "other", role, false).await;
    assert!(!other.user_prompt.contains("Evidence from earlier turns"));
    assert_eq!(obs["evidence_reuse"]["pointers"], 0);
    std::fs::rename(f.wt.join("read.rs"), f.wt.join("moved.rs")).unwrap();
    let (packet, obs) = rotate(&f, &cfg, "main", role, false).await;
    assert!(packet.user_prompt.contains("Gone: `read.rs`"));
    assert!(packet.user_prompt.contains("Unchanged: `active.rs` L2-2"));
    assert_eq!(obs["evidence_reuse"]["deleted"], 1);
    assert!(packet.user_prompt.len() <= cfg.optimizer.effective_max_packet_chars());
    cfg.ignore_paths.push("active.rs".into());
    let (_, obs) = rotate(&f, &cfg, "main", role, false).await;
    assert_eq!(obs["evidence_reuse"]["unknown"], 2);
    assert!(rows().is_empty());
}

#[tokio::test]
async fn reuse_is_a_summary_label_only() {
    let f = DispatchFixture::new().await;
    let mut cfg = f.cfg.clone();
    cfg.optimizer.entry_points.evidence_reuse = true;
    let spec = CheckSpec::new("probe", "echo ran");
    cfg.checks = vec![spec.clone()];
    let request = || {
        crate::checks::enqueue_checks(
            &f.state,
            &f.wt_ctx.slug,
            f.wt.clone(),
            vec![spec.clone()],
            "user",
        )
        .unwrap()
        .remove(0)
    };
    let first = request();
    let run = crate::checks::await_run(&f.state, &first.run.id)
        .await
        .unwrap();
    assert_eq!(run.status, CheckStatus::Passed);
    let tree = run.tree_sha.as_deref();
    let summary =
        |cfg: &ProjectConfig| worktree_check_summary(&f.state, cfg, &f.wt_ctx, tree).unwrap();
    assert!(summary(&cfg).contains("(reused)"));
    assert!(!summary(&f.cfg).contains("reused"));
    assert!(!reusable_check(&cfg, &run, Some("other")));
    let mut altered = run.clone();
    altered.status = CheckStatus::Cancelled;
    assert!(!reusable_check(&cfg, &altered, tree));
    altered.status = CheckStatus::Failed;
    assert!(reusable_check(&cfg, &altered, tree));
    cfg.checks[0].deterministic = false;
    assert!(!summary(&cfg).contains("reused"));
    cfg.checks[0] = spec.clone();
    cfg.checks[0].cmd = "echo different".into();
    assert!(!summary(&cfg).contains("reused"));
    let second = request();
    assert!(second.created && second.run.id != run.id);
    let done = crate::checks::await_run(&f.state, &second.run.id)
        .await
        .unwrap();
    assert_eq!(done.status, CheckStatus::Passed);
    assert!(done.output.contains("ran"));
}
