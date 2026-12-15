//! Integration test for the host folder browser endpoint (`GET /api/projects/browse`).

mod common;

use axum::http::{Method, StatusCode};
use common::{start, Opts};
use serde_json::json;

fn encode_query_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

#[tokio::test]
async fn browse_lists_host_directories_marks_projects_and_respects_hidden() {
    let d = start(Opts::default()).await;
    let alpha_id = d.project_ids().await[0].0.clone();
    let expected_default = d.projects[0].parent().unwrap().canonicalize().unwrap();

    // Default browse starts at the default project's parent directory.
    let r = d.admin(Method::GET, "/api/projects/browse", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let body = r.json();
    assert_eq!(body["path"], expected_default.to_string_lossy().as_ref());
    assert!(body["parent"].is_string());
    assert!(!body["breadcrumbs"].as_array().unwrap().is_empty());

    let entries = body["entries"].as_array().unwrap();
    let alpha_entry = entries
        .iter()
        .find(|e| e["name"] == "alpha")
        .expect("alpha directory should appear in default listing");
    assert_eq!(alpha_entry["is_loaded"], true);
    assert_eq!(alpha_entry["is_args0_project"], true);
    assert_eq!(alpha_entry["is_git_repo"], true);
    assert_eq!(alpha_entry["loaded_project_id"], alpha_id.as_str());

    // Create a workspace parent containing a visible git repo, a hidden directory, and a plain file.
    let scratch = expected_default.join("workspace-folder");
    let repo = scratch.join("new-repo");
    let hidden = scratch.join(".secret");
    let plain_file = scratch.join("notes.txt");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(&hidden).unwrap();
    std::fs::write(&plain_file, "ignored by folder browser").unwrap();

    let encoded_scratch = encode_query_component(scratch.to_str().unwrap());
    let r = d
        .admin(
            Method::GET,
            &format!("/api/projects/browse?path={encoded_scratch}"),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let sub_body = r.json();
    assert_eq!(sub_body["hidden_count"], 1);
    let sub_entries = sub_body["entries"].as_array().unwrap();
    assert_eq!(sub_entries.len(), 1);
    assert_eq!(sub_entries[0]["name"], "new-repo");
    assert_eq!(sub_entries[0]["is_git_repo"], true);
    assert_eq!(sub_entries[0]["is_loaded"], false);
    assert!(sub_entries[0].get("loaded_project_id").is_none());

    // show_hidden=true reveals dot-directories.
    let r = d
        .admin(
            Method::GET,
            &format!("/api/projects/browse?path={encoded_scratch}&show_hidden=true"),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hidden_body = r.json();
    let hidden_names: Vec<&str> = hidden_body["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(hidden_names, vec![".secret", "new-repo"]);

    // Error handling: nonexistent path -> 404, plain file -> 400.
    let missing = encode_query_component(scratch.join("missing").to_str().unwrap());
    let r = d
        .admin(
            Method::GET,
            &format!("/api/projects/browse?path={missing}"),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);

    let file_q = encode_query_component(plain_file.to_str().unwrap());
    let r = d
        .admin(
            Method::GET,
            &format!("/api/projects/browse?path={file_q}"),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);

    // Adding the subdirectory via POST /api/projects marks it as loaded on subsequent browse.
    let r = d
        .admin(
            Method::POST,
            "/api/projects",
            Some(json!({ "path": repo.to_str().unwrap() })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let created_id = r.json()["id"].as_str().unwrap().to_string();

    let r = d
        .admin(
            Method::GET,
            &format!("/api/projects/browse?path={encoded_scratch}"),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let updated_entries = r.json()["entries"].as_array().unwrap().clone();
    assert_eq!(updated_entries[0]["name"], "new-repo");
    assert_eq!(updated_entries[0]["is_loaded"], true);
    assert_eq!(updated_entries[0]["loaded_project_id"], created_id.as_str());
}
