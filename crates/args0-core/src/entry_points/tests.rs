use super::*;
use crate::models::Message;
use serde_json::json;
use std::collections::BTreeSet;

fn snapshot(files: &[(&str, &str)], commits: Vec<IndexedCommit>) -> RepoAnalysisSnapshot {
    let mut snapshot = RepoAnalysisSnapshot {
        head_sha: "abcdef123456".into(),
        indexed_files: files
            .iter()
            .map(|(path, text)| IndexedFile::from_text(path, text))
            .collect(),
        git_commits: commits,
        ..Default::default()
    };
    snapshot.rebuild_statistics(&EntryPointsConfig::default());
    snapshot
}

#[test]
fn identifier_splitting_retains_acronyms_compounds_digits_and_stems() {
    assert_eq!(
        split_ident_tokens("HTTPServer2xx/job_run pairing reviews stories private_key JSON42Value"),
        [
            "http",
            "server",
            "serv",
            "xx",
            "job",
            "run",
            "job_run",
            "pairing",
            "pair",
            "reviews",
            "review",
            "stories",
            "story",
            "private",
            "key",
            "private_key",
            "json",
            "42",
            "value",
        ]
    );
    assert!(split_ident_tokens("the coder should please check this feature and task").is_empty());
    assert_eq!(stem_simple("notifications"), "notific");
    assert_eq!(stem_simple("test"), "test");
}

#[test]
fn query_verifies_paths_and_weights_prompt_refs_and_anchors() {
    let prompt = format!(
        "@Coder[best-model] & @Planner: inspect `job_run` in [acp.claude_code], src/engine.rs:12-23 and `with space.toml`. confused.rs #12345\n```json\n{}\n```\n```rust\nsmall_block\n```",
        "noisyIdentifier ".repeat(30)
    );
    let files = [
        "src/engine.rs",
        "with space.toml",
        "a/confused.rs",
        "confused.rs",
        "refs/task.rs",
    ];
    let query = extract_prompt_query(
        &prompt,
        &["Ordinary prose. Error: invalid payload. invokeRemote with build_packet and refs/task.rs:7"],
        &files,
    );
    assert_eq!(query.terms["job_run"], 3.0);
    assert_eq!(query.terms["claude_code"], 3.0);
    assert_eq!(query.terms["inspect"], 1.0);
    assert_eq!(query.terms["small_block"], 1.0);
    assert_eq!(query.terms["remote"], 0.6);
    assert_eq!(query.terms["build_packet"], 0.6);
    assert_eq!(query.terms["payload"], 0.6);
    for absent in ["best", "planner", "12345", "ordinary", "noisy", "json"] {
        assert!(!query.terms.contains_key(absent), "{absent}");
    }
    assert_eq!(
        query.anchors,
        [
            FileAnchor {
                path: "refs/task.rs".into(),
                lines: LineRange::new(7, 7)
            },
            FileAnchor {
                path: "src/engine.rs".into(),
                lines: LineRange::new(12, 23)
            },
            FileAnchor {
                path: "with space.toml".into(),
                lines: None
            },
        ]
    );
    assert_eq!(
        extract_prompt_query("./confused.rs", &[], &files).anchors[0].path,
        "confused.rs"
    );
}

#[test]
fn symbols_cover_supported_languages_and_end_at_real_boundaries() {
    let cases = [
        ("src/a.rs", "pub const fn parse() -> i32 {\n    1\n}\nstruct Shape;\nenum Choice {}\ntrait Render {}\nconst COUNT: u32 = 2;\ntype Alias = Shape;\nimpl Shape {\n    fn draw(&self) {}\n}\n", vec![
            ("fn parse", 1, 3, false), ("struct Shape", 4, 4, false),
            ("enum Choice", 5, 5, false), ("trait Render", 6, 6, false),
            ("const COUNT", 7, 7, false), ("type Alias", 8, 8, false),
            ("impl Shape", 9, 11, false), ("fn draw", 10, 10, false),
        ]),
        ("src/a.tsx", "export default async function Page() {\n    const internal = () => ({ value: '}' });\n    return internal();\n}\nexport interface Mode { name: string }\nexport type Kind = Mode;\nexport const run = () => 42;\nclass Router {}\n", vec![
            ("function Page", 1, 4, false), ("interface Mode", 5, 5, false),
            ("type Kind", 6, 6, false), ("const run", 7, 7, false), ("class Router", 8, 8, false),
        ]),
        ("src/a.py", "async def run():\n    return 1\n\nclass Suite:\n    def test_case(self):\n        return 1\n    def helper(self):\n        return 2\n", vec![
            ("def run", 1, 2, false), ("class Suite", 4, 8, false),
            ("def test_case", 5, 6, true), ("def helper", 7, 8, false),
        ]),
        ("src/a.go", "type Store struct {}\ntype Reader interface {}\nfunc (s *Store) Open() {\n}\nfunc TestStore() {}\n", vec![
            ("type Store", 1, 1, false), ("type Reader", 2, 2, false),
            ("func Open", 3, 4, false), ("func TestStore", 5, 5, true),
        ]),
        (".args0/config.toml", "[acp.claude_code] # comment\nenabled = true\n[[roles]]\nname = 'Coder'\n", vec![
            ("[acp.claude_code]", 1, 2, false), ("[[roles]]", 3, 4, false),
        ]),
        ("scripts/run.sh", "boot() {\n  echo \"}\"\n}\nfunction finish () { :; }\n", vec![
            ("boot()", 1, 3, false), ("finish()", 4, 4, false),
        ]),
    ];
    for (path, source, expected) in cases {
        let spans = extract_symbols(path, source);
        let got: Vec<_> = spans
            .iter()
            .map(|s| (s.name.as_str(), s.start_line, s.end_line, s.is_test))
            .collect();
        assert_eq!(got, expected, "{path}");
    }
    assert!(extract_symbols("src/widget.test.ts", "function run() {}")[0].is_test);
}

#[test]
fn rust_test_blocks_do_not_absorb_production_terms_or_outrank_production() {
    let tests = r###"#[cfg(test)]
mod checks
{
    const BRACE: &str = r#" } {"#;
    /* } fn invisible() {} */
    #[test]
    fn delivery() {
        helper();
    }
    fn helper() { let only_in_tests = "delivery delivery delivery"; }
}
#[test]
fn standalone() { let standalone_marker = "delivery"; }
fn reopen() { let production_marker = "alive"; }
"###;
    let snapshot = snapshot(
        &[
            ("source.rs", "fn send() { let payload = \"delivery\"; }"),
            ("mixed.rs", tests),
        ],
        Vec::new(),
    );
    let mixed = &snapshot.indexed_files[1];
    assert!(mixed.test_term_freqs.contains_key("only_in_tests"));
    assert!(mixed.test_term_freqs.contains_key("standalone_marker"));
    assert!(mixed.term_freqs.contains_key("production_marker"));
    assert!(!mixed.term_freqs.contains_key("only_in_tests"));
    assert_eq!(mixed.symbols.iter().filter(|s| s.is_test).count(), 4);
    assert!(mixed
        .symbols
        .iter()
        .any(|s| s.name == "fn reopen" && !s.is_test));

    let query = extract_prompt_query("delivery", &[], &[]);
    let got = snapshot.rank(&query, &EntryPointsConfig::default());
    assert_eq!(got[0].path, "source.rs");
    assert_eq!(
        got[0].symbols[0].name, "fn send",
        "body-only match localizes a symbol"
    );
}

#[test]
fn rank_fuses_independent_signals_and_obeys_confidence_and_anchors() {
    let mut snapshot = snapshot(
        &[
            ("src/a.rs", "fn migrate() {}"),
            ("src/b.rs", "fn side_effect() {}"),
            ("src/migrate.rs", "fn unrelated() {}"),
            ("docs/notes.md", "migrate"),
            ("src/history.rs", "fn unexplored() {}"),
        ],
        vec![
            IndexedCommit::new("aaa".into(), "migrate data".into(), vec!["src/b.rs".into()]),
            IndexedCommit::new(
                "bbb".into(),
                "common changes".into(),
                vec!["src/a.rs".into(), "src/b.rs".into()],
            ),
        ],
    );
    snapshot.thread_history.push(ThreadHistoryExample {
        conversation_id: "historical".into(),
        prompt_tokens: vec!["migrate".into()],
        target_files: vec!["src/history.rs".into()],
        finished_at: 1,
    });
    let query = extract_prompt_query("migrate", &[], &[]);
    let cfg = EntryPointsConfig::default();
    let ranked = snapshot.rank(&query, &cfg);
    assert_eq!(ranked[0].path, "src/a.rs");
    assert_eq!(ranked[0].reason, "code, co-change");
    assert!((ranked[0].score - (1.5 / 9.0 + 0.3 / 9.0)).abs() < 0.005);
    assert_eq!(
        ranked
            .iter()
            .find(|c| c.path == "src/migrate.rs")
            .unwrap()
            .reason,
        "path"
    );
    assert_eq!(
        ranked
            .iter()
            .find(|c| c.path == "src/history.rs")
            .unwrap()
            .reason,
        "thread history"
    );
    let raised = EntryPointsConfig {
        min_confidence: 1.0,
        ..cfg.clone()
    };
    let plan = snapshot.build_pointer_card(&query, &raised);
    assert_eq!(plan.mode, EntryPointMode::Abstained);
    assert!(plan.markdown.is_empty());
    assert!(plan.predicted_files.is_empty());
    let query = extract_prompt_query("src/b.rs:1", &[], &["src/b.rs"]);
    let ranked = snapshot.rank(&query, &raised);
    assert_eq!(ranked[0].path, "src/b.rs");
    assert_eq!(ranked[0].symbols[0].name, "fn side_effect");
    assert!(snapshot
        .rank(
            &query,
            &EntryPointsConfig {
                enabled: false,
                ..raised
            }
        )
        .is_empty());

    let no_history = EntryPointsConfig {
        include_git_history: false,
        include_thread_history: false,
        ..cfg
    };
    let query = extract_prompt_query("migrate", &[], &[]);
    let ranked = snapshot.rank(&query, &no_history);
    assert!(ranked
        .iter()
        .all(|c| !c.reason.contains("history") && !c.reason.contains("co-change")));
}

#[test]
fn pointer_card_drops_commits_and_whole_symbols_within_unicode_budget() {
    let path = "src/日本語.rs";
    let snapshot = snapshot(
        &[(path, "fn 配信() { let token = \"delivery\"; }")],
        vec![IndexedCommit::new(
            "deadbee".into(),
            "delivery 日本語".into(),
            vec![path.into()],
        )],
    );
    let query = extract_prompt_query("delivery", &[], &[]);
    let cfg = EntryPointsConfig::default();
    let full = snapshot.build_pointer_card(&query, &cfg);
    assert!(full.markdown.contains("`fn 配信` (L1)"));
    assert!(full.markdown.contains("Recent related commits:"));
    let without_history = full
        .markdown
        .split("\nRecent related commits:")
        .next()
        .unwrap();
    let trimmed = snapshot.build_pointer_card(
        &query,
        &EntryPointsConfig {
            max_chars: without_history.chars().count(),
            ..cfg.clone()
        },
    );
    assert_eq!(trimmed.markdown, without_history);
    let bare = without_history.split(" — ").next().unwrap();
    let trimmed = snapshot.build_pointer_card(
        &query,
        &EntryPointsConfig {
            max_chars: bare.chars().count(),
            ..cfg.clone()
        },
    );
    assert_eq!(trimmed.markdown, bare);
    assert_eq!(trimmed.predicted_files, [path]);
    let trimmed = snapshot.build_pointer_card(
        &query,
        &EntryPointsConfig {
            max_chars: bare.chars().count() - 1,
            ..cfg
        },
    );
    assert_eq!(trimmed.mode, EntryPointMode::Abstained);
}

fn message(id: i64, conversation: &str, content: &str, meta: serde_json::Value) -> Message {
    serde_json::from_value(json!({
        "id": id, "conversation_id": conversation, "kind": "result",
        "content": content, "meta": meta, "created_at": id,
    }))
    .unwrap()
}

#[test]
fn working_set_verifies_tool_reads_and_merges_ranges_with_source_weights() {
    let newest = message(
        2,
        "thread",
        "See [file](src/b.rs:2-8) and `src/a.rs:14-20`",
        json!({
            "diff_files": [{"path": "src/a.rs"}, {"path": "missing.rs"}],
            "tool_calls": [
                {"title": "view_file", "kind": "read", "status": "completed",
                 "input": {"Path": "/checkout/src/a.rs", "StartLine": 30, "EndLine": 40}},
                {"title": "Read (src/c.rs)"},
                {"title": "exec_command", "kind": "execute",
                 "input": {"cmd": ["bash", "-lc", "nl -ba src/a.rs | sed -n '51,60p'; cat missing.rs"]}},
                {"title": "Bash", "kind": "execute",
                 "input": {"command": "sed -n '110,121p' src/a.rs; cat 'src/with space.rs'"}},
                {"title": "read_file", "kind": "read", "input": {"file_path": "/outside/src/a.rs", "offset": 3, "limit": 10}},
                {"title": "read_file", "kind": "read", "status": "failed", "input": {"filePath": "failed.rs"}},
                {"title": "write_file", "kind": "edit", "input": {"path": "written.rs"}}
            ],
        }),
    );
    let older = message(
        1,
        "thread",
        "",
        json!({"tool_calls": [
            {"title": "Read", "kind": "read", "input": {"file_path": "src/a.rs", "offset": 1, "limit": 6}}
        ]}),
    );
    let unrelated = message(
        3,
        "other",
        "secret.rs",
        json!({"diff_files": ["secret.rs"]}),
    );
    let set = build_thread_working_set(
        "thread",
        &[newest, older, unrelated],
        &[
            "src/a.rs",
            "src/b.rs",
            "src/c.rs",
            "src/with space.rs",
            "secret.rs",
            "failed.rs",
            "written.rs",
        ],
        Some(std::path::Path::new("/checkout")),
    );
    let first = &set.files[0];
    assert_eq!(first.path, "src/a.rs");
    assert_eq!(first.source, WorkingSetSource::Edited);
    assert!((first.score - 6.8).abs() < 0.001);
    assert_eq!(
        first.ranges,
        [
            LineRange::new(1, 60).unwrap(),
            LineRange::new(110, 121).unwrap()
        ]
    );
    assert_eq!(
        set.files
            .iter()
            .map(|f| (f.path.as_str(), f.source))
            .collect::<Vec<_>>(),
        [
            ("src/a.rs", WorkingSetSource::Edited),
            ("src/b.rs", WorkingSetSource::Cited),
            ("src/c.rs", WorkingSetSource::Read),
            ("src/with space.rs", WorkingSetSource::Read),
        ]
    );
}

#[test]
fn working_set_blends_shifted_topics_within_the_same_budget() {
    let snapshot = snapshot(
        &[
            ("active.rs", "fn inventory() {}"),
            ("auth.rs", "fn authenticate() {}"),
        ],
        Vec::new(),
    );
    let prior = message(1, "thread", "active.rs", json!({}));
    let set = build_thread_working_set("thread", &[prior], &["active.rs", "auth.rs"], None);
    let cfg = EntryPointsConfig {
        max_files: 2,
        ..Default::default()
    };
    let plan = snapshot.build_working_set_card(
        &extract_prompt_query("authenticate", &[], &[]),
        &set,
        &cfg,
    );
    assert_eq!(plan.mode, EntryPointMode::ThreadWorkingSet);
    assert_eq!(plan.predicted_files, ["active.rs", "auth.rs"]);
    assert!(plan.markdown.contains("`active.rs` [cited]"));
    let plan =
        snapshot.build_working_set_card(&extract_prompt_query("inventory", &[], &[]), &set, &cfg);
    assert_eq!(plan.predicted_files, ["active.rs"]);
}

#[test]
fn calibration_requires_five_examples_and_excludes_evaluated_and_future_history() {
    let mut snapshot = snapshot(&[("target.rs", "")], Vec::new());
    let examples: Vec<_> = (0..5)
        .map(|i| ThreadHistoryExample {
            conversation_id: format!("thread-{i}"),
            prompt_tokens: vec!["specific".into()],
            target_files: vec!["target.rs".into()],
            finished_at: i,
        })
        .collect();
    let cfg = EntryPointsConfig::default();
    snapshot.thread_history = examples[..4].to_vec();
    let (weights, summary) = calibrate_signal_weights(&snapshot, &cfg);
    assert_eq!(weights, SignalWeights::default());
    assert_eq!(summary.evaluated_tasks, 0);

    snapshot.thread_history = examples;
    let (weights, summary) = calibrate_signal_weights(&snapshot, &cfg);
    assert_eq!(weights, SignalWeights::default(), "ties favor balanced");
    assert_eq!(summary.evaluated_tasks, 5);
    assert_eq!(
        (summary.hit_at_1, summary.hit_at_3, summary.hit_at_5),
        (4, 4, 4)
    );
    assert!((summary.mean_recall_at_5 - 0.8).abs() < 0.001);
    assert!((summary.mean_precision_at_5 - 0.16).abs() < 0.001);
}

#[test]
fn calibration_can_select_a_stronger_git_weight() {
    let mut snapshot = snapshot(
        &[("a.rs", "fn migration() {}"), ("b.rs", "")],
        vec![IndexedCommit::new(
            "aaa".into(),
            "migration".into(),
            vec!["b.rs".into()],
        )],
    );
    // Equal completion timestamps prevent this fixture from contributing a history signal.
    snapshot.thread_history = (0..5)
        .map(|i| ThreadHistoryExample {
            conversation_id: i.to_string(),
            prompt_tokens: vec!["migration".into()],
            target_files: vec!["b.rs".into()],
            finished_at: 1,
        })
        .collect();
    let cfg = EntryPointsConfig::default();
    snapshot.calibrate(&cfg);
    assert!(snapshot.calibrated_weights.git > SignalWeights::default().git);
    assert_eq!(snapshot.backtest_summary.hit_at_1, 5);
}

#[test]
fn entry_point_accuracy_distinguishes_reads_targets_and_top_five() {
    let plan = EntryPointPlan {
        mode: EntryPointMode::Turn0Index,
        markdown: "Résumé".into(),
        predicted_files: ["src/one.rs", "src/two.rs", "src/three.rs", "src/four.rs", "src/five.rs", "src/six.rs"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        build_ms: 3,
    };
    let calls = [
        json!({"kind":"read","input":{"path":"/repo/src/one.rs"},"status":"completed"}),
        json!({"kind":"execute","title":"exec_command","input":{"cmd":"cat src/one.rs src/two.rs"}}),
        json!({"kind":"read","input":{"path":"/other/src/four.rs"}}),
        json!({"kind":"read","input":{"path":"src/five.rs"},"status":"failed"}),
        json!({"kind":"edit","input":{"path":"src/six.rs"}}),
        json!({"kind":"read","input":{"path":"src/two.rs"}}),
    ];
    let root = std::path::Path::new("/repo");
    let below_five = evaluate_entry_points(plan.clone(), &calls, ["src/six.rs"], "Done", Some(root));
    assert!(!below_five.hit_at_5);
    assert_eq!(below_five.precision_at_5, Some(0.0));
    assert_eq!(below_five.precision_at_k, 1.0 / 6.0);
    let with_citation = evaluate_entry_points(
        plan,
        &calls,
        ["src/six.rs"],
        "See `src/three.rs:24` and `src/six.rs`.",
        Some(root),
    );
    assert_eq!(with_citation.chars, 6);
    assert_eq!(with_citation.build_ms, 3);
    assert_eq!(with_citation.hit_read_count, 2);
    assert_eq!(with_citation.hit_target_count, 2);
    assert!(with_citation.hit_at_5);
    assert_eq!(with_citation.precision_at_k, 2.0 / 6.0);
    assert_eq!(with_citation.precision_at_5, Some(0.2));
    assert_eq!(with_citation.pre_edit_tool_calls, 4);
}

fn owned(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|p| (*p).to_owned()).collect()
}

#[test]
fn turn_outcome_scores_recall_against_all_changed_targets() {
    // Duplicate prediction must not inflate the top five.
    let predicted = owned(&["a.rs", "a.rs", "b.rs", "c.rs", "d.rs", "e.rs", "f.rs"]);
    let targets: BTreeSet<String> =
        ["a.rs", "f.rs", "t1.rs", "t2.rs", "t3.rs", "t4.rs", "t5.rs"].map(str::to_owned).into();
    let calls = [
        json!({"kind":"execute","input":{"cmd":"rg EntryPoint"}}),
        json!({"kind":"read","input":{"path":"a.rs"}}),
        json!({"kind":"execute","input":{"cmd":"git status --short"}}),
        json!({"kind":"execute","input":{"cmd":"git commit -m x"}}),
        json!({"kind":"edit","input":{"path":"a.rs"}}),
        json!({"kind":"execute","input":{"cmd":"cargo test"}}),
    ];
    let m = score_turn_outcome(Some(&predicted), &calls, Some(&targets), TargetBasis::TurnDiff);
    assert_eq!(m.target_basis, TargetBasis::TurnDiff);
    assert_eq!(m.eligible_target_count, Some(7));
    assert_eq!(m.top_five_count, Some(5));
    // f.rs is sixth distinct prediction, so only a.rs counts.
    assert_eq!(m.top_five_hits, Some(1));
    assert_eq!(m.recall_at_5, Some(1.0 / 7.0));
    assert_eq!(m.precision_at_5, Some(0.2));
    assert_eq!(m.navigation_calls, 3);
    assert_eq!(m.total_calls, 6);
    assert_eq!(m.calls_before_edit, Some(4));

    let two: BTreeSet<String> = ["b.rs", "c.rs", "x.rs", "y.rs", "z.rs", "w.rs", "v.rs"]
        .map(str::to_owned)
        .into();
    let m = score_turn_outcome(Some(&predicted), &[], Some(&two), TargetBasis::TurnDiff);
    assert_eq!(m.top_five_hits, Some(2));
    assert_eq!(m.recall_at_5, Some(2.0 / 7.0));
    assert_eq!(m.precision_at_5, Some(0.4));
    assert_eq!(m.calls_before_edit, None);
}

#[test]
fn turn_outcome_keeps_unknown_empty_control_and_reviewer_cases_out_of_edit_metrics() {
    let predicted = owned(&["a.rs", "b.rs"]);
    let empty = BTreeSet::new();
    let no_edit = score_turn_outcome(Some(&predicted), &[], Some(&empty), TargetBasis::TurnDiff);
    assert_eq!(no_edit.eligible_target_count, Some(0));
    assert_eq!((no_edit.recall_at_5, no_edit.precision_at_5, no_edit.top_five_hits), (None, None, None));
    assert_eq!(no_edit.top_five_count, Some(2));

    let missing = score_turn_outcome(Some(&predicted), &[], None, TargetBasis::TurnDiff);
    assert_eq!(missing.target_basis, TargetBasis::Unknown);
    assert_eq!(missing.eligible_target_count, None);
    assert_eq!(missing.recall_at_5, None);

    let targets: BTreeSet<String> = ["a.rs".to_owned()].into();
    let reviewer =
        score_turn_outcome(Some(&predicted), &[], Some(&targets), TargetBasis::NotApplicable);
    assert_eq!(reviewer.target_basis, TargetBasis::NotApplicable);
    assert_eq!((reviewer.eligible_target_count, reviewer.recall_at_5), (None, None));

    // Control has no candidate but still records targets and calls.
    let control = score_turn_outcome(None, &[json!({"kind":"search"})], Some(&targets), TargetBasis::TurnDiff);
    assert_eq!(control.eligible_target_count, Some(1));
    assert_eq!((control.top_five_count, control.top_five_hits, control.recall_at_5), (None, None, None));
    assert_eq!(control.navigation_calls, 1);
}

fn experiment_cfg(id: &str, control_pct: u8, shadow_pct: u8) -> EntryPointsConfig {
    EntryPointsConfig {
        experiment: crate::config::EntryPointsExperimentConfig {
            id: id.into(),
            control_pct,
            shadow_pct,
        },
        ..EntryPointsConfig::default()
    }
}

#[test]
fn entry_point_experiment_buckets_have_fixed_vectors() {
    // Vectors computed independently from SHA-256 over big-endian u64
    // byte-length-prefixed UTF-8 strings:
    // "entry-points-v1", experiment ID, project ID, conversation ID.
    let cases = [
        ("card-v1", "demo-0123456789ab", "conv-1", 13),
        ("card-v1", "demo-0123456789ab", "conv-2", 13),
        ("card-v1", "demo-0123456789ab", "conv-3", 14),
        ("card-v1", "demo-0123456789ab", "conv-4", 38),
        ("card-v1", "demo-0123456789ab", "conv-5", 96),
        ("card-v1", "other-0123456789ab", "conv-1", 21),
        ("exp-β", "proj-日本語", "conv-🚀", 56),
        ("", "demo-0123456789ab", "conv-1", 53),
    ];
    for (experiment_id, project_id, conversation_id, expected) in cases {
        assert_eq!(
            entry_point_experiment_bucket(experiment_id, project_id, conversation_id),
            expected,
            "{experiment_id}/{project_id}/{conversation_id}"
        );
    }
}

#[test]
fn entry_point_experiment_assignment_uses_fixed_vectors_and_boundaries() {
    let project = "demo-0123456789ab";
    let cfg = experiment_cfg("card-v1", 20, 30);
    assert_eq!(
        assign_entry_point_experiment(&cfg, project, "conv-1"),
        EntryPointExperimentArm::Control
    );
    assert_eq!(
        assign_entry_point_experiment(&cfg, project, "conv-3"),
        EntryPointExperimentArm::Control
    );
    assert_eq!(
        assign_entry_point_experiment(&cfg, project, "conv-4"),
        EntryPointExperimentArm::Shadow
    );
    assert_eq!(
        assign_entry_point_experiment(&cfg, project, "conv-5"),
        EntryPointExperimentArm::Active
    );
    assert_eq!(
        assign_entry_point_experiment(&cfg, "other-0123456789ab", "conv-1"),
        EntryPointExperimentArm::Shadow
    );
    assert_eq!(
        assign_entry_point_experiment(&experiment_cfg("exp-β", 20, 30), "proj-日本語", "conv-🚀"),
        EntryPointExperimentArm::Active
    );

    // Boundary: bucket 13 is control when control_pct = 14, shadow when
    // control_pct = 13 and shadow_pct >= 1, and active when control+shadow <= 13.
    let control = assign_entry_point_experiment(&experiment_cfg("card-v1", 14, 0), project, "conv-1");
    assert_eq!(control, EntryPointExperimentArm::Control);
    let shadow = assign_entry_point_experiment(&experiment_cfg("card-v1", 13, 1), project, "conv-1");
    assert_eq!(shadow, EntryPointExperimentArm::Shadow);
    let active = assign_entry_point_experiment(&experiment_cfg("card-v1", 13, 0), project, "conv-1");
    assert_eq!(active, EntryPointExperimentArm::Active);

    // Full allocation boundaries.
    assert_eq!(
        assign_entry_point_experiment(&experiment_cfg("card-v1", 100, 0), project, "conv-5"),
        EntryPointExperimentArm::Control
    );
    assert_eq!(
        assign_entry_point_experiment(&experiment_cfg("card-v1", 0, 100), project, "conv-1"),
        EntryPointExperimentArm::Shadow
    );
    assert_eq!(
        assign_entry_point_experiment(&experiment_cfg("card-v1", 0, 0), project, "conv-1"),
        EntryPointExperimentArm::Active
    );
}

#[test]
fn entry_point_experiment_assignment_disabled_wins_over_experiment() {
    let proc = "demo-0123456789ab";
    let mut cfg = experiment_cfg("card-v1", 100, 0);
    cfg.enabled = false;
    assert_eq!(
        assign_entry_point_experiment(&cfg, proc, "conv-1"),
        EntryPointExperimentArm::Disabled
    );

    // Invalid experiment settings fail closed instead of assigning an arm.
    for invalid in [experiment_cfg("card-v1", 60, 50), experiment_cfg("", 10, 0)] {
        assert_eq!(
            assign_entry_point_experiment(&invalid, proc, "conv-1"),
            EntryPointExperimentArm::Disabled
        );
    }

    // Default configuration stays on the active arm.
    assert_eq!(
        assign_entry_point_experiment(&EntryPointsConfig::default(), proc, "conv-377"),
        EntryPointExperimentArm::Active
    );
}

#[test]
fn review_strategy_resolution_prefers_override_then_declared_order() {
    use crate::models::{ReviewSlot, ReviewStrategy as S};
    let slot = |index, size| Some(ReviewSlot { index, size });
    assert_eq!(S::resolve(Some(S::Impact), false, None), S::Impact);
    assert_eq!(S::resolve(Some(S::Current), true, slot(0, 3)), S::Current);
    assert_eq!(S::resolve(None, false, slot(1, 3)), S::Current);
    let group: Vec<_> = (0..4).map(|i| S::resolve(None, true, slot(i, 4))).collect();
    assert_eq!(group, [S::Correctness, S::Impact, S::Independent, S::Correctness]);
    assert_eq!(S::resolve(None, true, slot(0, 1)), S::Correctness);
    assert_eq!(S::resolve(None, true, None), S::Correctness);
    assert!(S::Correctness.wants_impact_summary(None));
    assert!(S::Correctness.wants_impact_summary(slot(0, 1)));
    assert!(!S::Correctness.wants_impact_summary(slot(0, 2)));
    assert!(!S::Impact.wants_impact_summary(None));
    // Unknown values are rejected rather than silently defaulted.
    assert!(serde_json::from_value::<S>(json!("bogus")).is_err());
    assert_eq!(serde_json::to_value(S::Independent).unwrap(), json!("independent"));
}

fn review_files() -> Vec<ReviewEntryFile> {
    vec![
        ReviewEntryFile {
            path: "src/config.rs".into(),
            additions: 10,
            deletions: 4,
            symbols: vec![SymbolSpan { name: "load_config".into(), start_line: 3, end_line: 9, is_test: false }],
            removed_symbols: vec!["legacy_default".into()],
        },
        ReviewEntryFile {
            path: "src/api.rs".into(),
            additions: 2,
            deletions: 0,
            symbols: vec![
                SymbolSpan { name: "update".into(), start_line: 1, end_line: 4, is_test: false },
                SymbolSpan { name: "update_test".into(), start_line: 5, end_line: 8, is_test: true },
            ],
            removed_symbols: vec![],
        },
    ]
}

#[test]
fn review_strategy_cards_differ_only_in_hints_and_respect_budget() {
    use crate::models::ReviewStrategy as S;
    let cfg = EntryPointsConfig::default();
    let query = PromptQuery::default();
    let current = build_strategy_review_card(review_files(), &query, &cfg, S::Current, false, None);
    let legacy = build_review_card(review_files(), &query, &cfg);
    assert_eq!(current.markdown, legacy.markdown);
    assert_eq!(current.predicted_files, ["src/config.rs", "src/api.rs"]);

    let correctness = build_strategy_review_card(review_files(), &query, &cfg, S::Correctness, false, None);
    assert!(correctness.markdown.contains("correctness"));
    assert!(correctness.markdown.contains("removed `legacy_default`"));
    assert!(!correctness.markdown.contains("Also check"));
    assert_eq!(correctness.predicted_files, current.predicted_files);
    let lone = build_strategy_review_card(review_files(), &query, &cfg, S::Correctness, true, None);
    assert!(lone.markdown.ends_with(
        "Also check unchanged consumers of: `load_config`, `legacy_default`, `update`"
    ));

    let impact = build_strategy_review_card(review_files(), &query, &cfg, S::Impact, false, None);
    assert_eq!(impact.mode, EntryPointMode::ReviewerDiff);
    assert!(impact.predicted_files.is_empty(), "impact must not claim locations");
    assert!(impact.markdown.contains("Changed identifiers: `load_config`, `legacy_default`, `update`"));
    assert!(!impact.markdown.contains("update_test"));
    assert!(!impact.markdown.contains("src/"));

    let independent = build_strategy_review_card(review_files(), &query, &cfg, S::Independent, true, None);
    assert!(independent.predicted_files.is_empty());
    assert!(!independent.markdown.contains("src/"));
    assert!(!independent.markdown.contains("load_config"));

    for max_chars in [40, 120, 260] {
        let tiny = EntryPointsConfig { max_chars, ..EntryPointsConfig::default() };
        for strategy in [S::Current, S::Correctness, S::Impact, S::Independent] {
            let plan = build_strategy_review_card(review_files(), &query, &tiny, strategy, true, None);
            assert!(plan.markdown.chars().count() <= max_chars, "{strategy:?} {max_chars}");
            assert_eq!(plan.mode == EntryPointMode::Abstained, plan.markdown.is_empty());
        }
    }
}

fn consumer_result() -> ImpactResult {
    ImpactResult {
        rows: [
            ("cli.rs", RelationKind::Import),
            ("tests/a.rs", RelationKind::TestReference),
            ("app.rs", RelationKind::Lexical),
        ]
        .into_iter()
        .map(|(path, kind)| ImpactRow {
            path: path.into(),
            line: 1,
            symbol: "update".into(),
            kind,
        })
        .collect(),
        ambiguous: vec!["update".into()],
        overflowed: vec!["load_config".into()],
        omitted: 2,
        complete: false,
    }
}

#[test]
fn consumer_card_budget_and_correctness_trailer() {
    use crate::models::ReviewStrategy as S;
    let result = consumer_result();
    let render = |strategy, max_chars, impact| {
        build_strategy_review_card(
            review_files(),
            &PromptQuery::default(),
            &EntryPointsConfig {
                max_chars,
                ..Default::default()
            },
            strategy,
            true,
            impact,
        )
    };
    for budget in [80, 160, 400, 1400] {
        let plan = render(S::Impact, budget, Some(&result));
        assert!(plan.markdown.chars().count() <= budget);
        assert!(plan.markdown.contains("- `cli.rs` L1 — import of `update`"));
        assert_eq!(plan.predicted_files[0], "cli.rs");
        if budget <= 160 {
            assert!(!plan.markdown.contains("Which unchanged"));
            assert!(!plan.markdown.contains("Changed identifiers"));
        } else {
            assert_eq!(plan.predicted_files, ["cli.rs", "tests/a.rs", "app.rs"]);
            assert!(plan.markdown.contains("(+2 more)"));
            assert!(plan.markdown.contains("Limits: `update` defined in several files; `load_config` too common to list fully; index incomplete"));
        }
    }
    let lone = render(S::Correctness, 1400, Some(&result));
    assert!(lone.markdown.ends_with(
        "Also check unchanged consumers: `cli.rs` L1 (`update`), `tests/a.rs` L1 (`update`)"
    ));
    let empty = ImpactResult::default();
    assert!(render(S::Impact, 1400, Some(&empty))
        .markdown
        .contains("Consumer locations: none found in index"));
    assert_eq!(
        render(S::Correctness, 1400, Some(&empty)).markdown,
        render(S::Correctness, 1400, None).markdown
    );
    assert_eq!(
        render(S::Current, 1400, Some(&result)).markdown,
        build_review_card(
            review_files(),
            &PromptQuery::default(),
            &EntryPointsConfig::default()
        )
        .markdown
    );
    assert_eq!(render(S::Independent,1400,Some(&result)).markdown,"## Independent Review\nNo suggested entry points or investigation order by design. Derive your own plan from the task, explicit references and the live diff.");
}

#[test]
fn worker_relations_preserve_anchors_and_trim_commits_first() {
    let anchors = "## Suggested Entry Points\n- `api.rs` — `fn update` (L1)";
    let commits = "\nRecent related commits:\n- `1234567` `update api`";
    let mut cfg = EntryPointsConfig::default();
    let result = consumer_result();
    for mode in [EntryPointMode::ThreadWorkingSet, EntryPointMode::Turn0Index] {
        let plan = EntryPointPlan {
            mode,
            markdown: format!("{anchors}{commits}"),
            predicted_files: vec!["api.rs".into()],
            build_ms: 0,
        };
        cfg.include_relation_rows = false;
        cfg.max_chars = 1400;
        assert_eq!(
            append_relation_rows(plan.clone(), &result, &cfg).markdown,
            plan.markdown
        );
        cfg.include_relation_rows = true;
        let full = append_relation_rows(plan.clone(), &result, &cfg);
        assert!(full
            .markdown
            .starts_with(&format!("{anchors}\nRelated (one hop, unverified):")));
        assert!(full.markdown.ends_with(commits));
        assert_eq!(
            full.predicted_files,
            ["api.rs", "cli.rs", "tests/a.rs", "app.rs"]
        );
        cfg.max_chars = full.markdown.chars().count() - 1;
        let trimmed = append_relation_rows(plan, &result, &cfg);
        assert_eq!(
            trimmed.markdown,
            full.markdown.strip_suffix(commits).unwrap()
        );
        assert!(trimmed.markdown.chars().count() <= cfg.max_chars);
        assert_eq!(trimmed.predicted_files, full.predicted_files);
    }
}

#[test]
fn context_lookup_counts_as_navigation_by_name_or_title() {
    let calls = [
        json!({"name":"mcp__args0__context_lookup"}),
        json!({"title":"args0.context_lookup (MCP)"}),
        json!({"input":{"cmd":"echo context_lookup"}}),
    ];
    let metrics = score_turn_outcome(None, &calls, None, TargetBasis::Unknown);
    assert_eq!(metrics.context_lookup_calls, 2);
    assert_eq!(metrics.navigation_calls, 2);
}
