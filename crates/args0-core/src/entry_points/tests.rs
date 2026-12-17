use super::*;
use crate::models::Message;
use serde_json::json;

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
            ("impl Shape", 9, 9, false), ("fn draw", 10, 10, false),
        ]),
        ("src/a.tsx", "export default async function Page() {\n    const internal = () => ({ value: '}' });\n    return internal();\n}\nexport interface Mode { name: string }\nexport type Kind = Mode;\nexport const run = () => 42;\nclass Router {}\n", vec![
            ("function Page", 1, 4, false), ("interface Mode", 5, 5, false),
            ("type Kind", 6, 6, false), ("const run", 7, 7, false), ("class Router", 8, 8, false),
        ]),
        ("src/a.py", "async def run():\n    return 1\n\nclass Suite:\n    def test_case(self):\n        return 1\n    def helper(self):\n        return 2\n", vec![
            ("def run", 1, 3, false), ("class Suite", 4, 4, false),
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
