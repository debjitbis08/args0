//! Read-only repository facts scoped to the authenticated turn. No ledger access.
use super::{lsp_client, AppState, McpTurnContext, Role};
use crate::dispatch::relations_live::{live_relations, RelationStatus};
use crate::repo_index::{git, AnalysisPathPolicy};
use args0_core::config::ProjectConfig;
use args0_core::entry_points::{
    bare_symbol_name, extract_symbols, is_test_file, ChangeSide, ChangedSymbol, RelationIndex,
    RelationKind,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub(crate) fn context_lookup_allowed(cfg: &ProjectConfig, role: &Role) -> bool {
    let ep = &cfg.optimizer.entry_points;
    ep.enabled
        && ep.context_lookup_roles.iter().any(|name| {
            let name = name.trim();
            name == "*" || name.eq_ignore_ascii_case(&role.name)
        })
}

pub(crate) fn context_lookup_tool_spec() -> Value {
    json!({
        "name":"context_lookup",
        "description":"Look up live worktree facts. Use a symbol for definitions, references or impact. Tests take a path or symbol. Read a symbol (optional path) or a path with inclusive lines (up to 400).",
        "inputSchema":{"type":"object","required":["queries"],"additionalProperties":false,"properties":{
            "queries":{"type":"array","minItems":1,"maxItems":8,"items":{
                "type":"object","required":["op"],"additionalProperties":false,"properties":{
                    "op":{"enum":["definitions","references","impact","tests","read"],"type":"string"},
                    "symbol":{"type":"string"},"path":{"type":"string"},
                    "start_line":{"type":"integer","minimum":1},"end_line":{"type":"integer","minimum":1}
                }}},
            "max_chars":{"type":"integer","default":4000}
        }}
    })
}

pub(super) async fn execute(
    state: &AppState,
    cfg: &ProjectConfig,
    turn: &McpTurnContext,
    args: &Value,
) -> Result<Value, String> {
    let queries = args["queries"]
        .as_array()
        .filter(|q| (1..=8).contains(&q.len()))
        .ok_or("context_lookup accepts 1 to 8 queries")?;
    let mut budget = args["max_chars"].as_i64().unwrap_or(4000).clamp(256, 12000) as usize;
    if cfg.optimizer.max_tool_output_chars > 0 {
        budget = budget.min(cfg.optimizer.max_tool_output_chars);
    }
    let mut response = json!({"revision":null,"dirty":false,"index":"unavailable","budget":budget,"truncated":false,"results":[]});
    let root = if turn.target_node == "local" {
        turn.worktree_path
            .canonicalize()
            .ok()
            .filter(|p| p.is_dir())
    } else {
        None
    };
    let results: Vec<Value> = if let Some(root) = root {
        let policy = AnalysisPathPolicy::new(&cfg.ignore_paths, &cfg.optimizer.entry_points);
        if let Ok(out) = tokio::process::Command::from(git(&root))
            .args(["rev-parse", "HEAD"])
            .output()
            .await
        {
            if out.status.success() {
                response["revision"] = json!(String::from_utf8_lossy(&out.stdout).trim());
            }
        }
        response["dirty"] = json!(state
            .worktrees
            .porcelain_status_in(&root)
            .await
            .is_ok_and(|rows| !rows.is_empty()));
        let index = match state.repo_analysis.snapshot(cfg) {
            Some(snapshot) => live_relations(state, &policy, &snapshot, &root).await,
            None => Err(RelationStatus::Missing),
        };
        response["index"] = json!(index
            .as_ref()
            .err()
            .copied()
            .unwrap_or(RelationStatus::Used));
        let mut results = Vec::with_capacity(queries.len());
        for q in queries {
            results.push(query(q, &root, &policy, index.as_ref().map_err(|s| *s)).await);
        }
        results
    } else {
        let reason = if turn.target_node != "local" {
            "remote worktree cannot be verified by the hub"
        } else {
            "worktree unavailable"
        };
        queries
            .iter()
            .map(|q| failure(q, "unavailable", reason))
            .collect()
    };
    Ok(bounded(response, results, budget))
}

fn failure(q: &Value, status: &str, reason: &str) -> Value {
    json!({"op":q["op"].as_str(),"status":status,"reason":reason,"matches":[],"omitted":0})
}

fn identifier(s: &str) -> Option<&str> {
    // The relation extractor also filters stopwords and short names. Those are
    // syntactically valid queries even when they have no postings.
    let name = bare_symbol_name(s).unwrap_or(s);
    let mut bytes = name.bytes();
    (bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    .then_some(name)
}

async fn semantic_rows(
    root: &Path,
    policy: &AnalysisPathPolicy<'_>,
    op: &str,
    name: &str,
    path: &str,
    line: usize,
) -> Option<Vec<Value>> {
    let ext = Path::new(path).extension()?.to_str()?;
    let cfg = policy.cfg.lsp_servers.values().find(|server| {
        server
            .extensions
            .iter()
            .any(|e| e.strip_prefix('.').unwrap_or(e).eq_ignore_ascii_case(ext))
    })?;
    let text = policy.read(root, path)?;
    let source = text.lines().nth(line.checked_sub(1)?)?;
    let part = |c: char| c.is_alphanumeric() || c == '_';
    let offset = source.match_indices(name).find_map(|(i, _)| {
        (!source[..i].ends_with(part) && !source[i + name.len()..].starts_with(part)).then_some(i)
    })?;
    let anchor = lsp_client::Anchor {
        path,
        text: &text,
        line,
        character: source[..offset].encode_utf16().count(),
    };
    let hits = lsp_client::lookup(cfg, root, policy, anchor, op == "definitions")
        .await
        .ok()?;
    Some(
        hits.into_iter()
            .filter(|(p, _)| op != "impact" || p != path)
            .map(|(path, line)| {
                let kind = if is_test_file(&path) {
                    "test_reference"
                } else {
                    "semantic"
                };
                json!({"path":path,"line":line,"kind":kind,"symbol":name})
            })
            .collect(),
    )
}

async fn query(
    q: &Value,
    root: &Path,
    policy: &AnalysisPathPolicy<'_>,
    index: Result<&RelationIndex, RelationStatus>,
) -> Value {
    let invalid = |reason| failure(q, "invalid", reason);
    let denied = || failure(q, "denied_path", "path is not available");
    let op = q["op"].as_str().unwrap_or("");
    let symbol = match q.get("symbol") {
        None => None,
        Some(v) => match v.as_str().and_then(identifier) {
            Some(s) => Some(s),
            None => return invalid("invalid symbol"),
        },
    };
    let file = match q.get("path") {
        None => None,
        Some(v) => {
            let Some(path) = v.as_str() else {
                return invalid("invalid path");
            };
            let Some(text) = policy.read(root, path) else {
                return denied();
            };
            Some((path, text))
        }
    };
    let span = q.get("start_line").is_some() || q.get("end_line").is_some();
    if op == "read" && symbol.is_none() {
        let (Some((path, text)), Some(start), Some(end)) =
            (file, q["start_line"].as_u64(), q["end_line"].as_u64())
        else {
            return invalid("expected path, start_line and end_line");
        };
        if start == 0 || end < start || end - start >= 400 {
            return invalid("expected 1 to 400 lines");
        }
        return excerpt(q, path, &text, start as usize, end as usize, None);
    }
    if span {
        return invalid("line numbers require a path-only read");
    }
    match op {
        "definitions" | "references" | "impact" if symbol.is_some() && file.is_none() => {}
        "tests" if symbol.is_some() != file.is_some() => {}
        "read" if symbol.is_some() => {}
        _ => return invalid("unknown operation or invalid arguments"),
    }
    let idx = match index {
        Ok(i) => i,
        Err(RelationStatus::Missing) => {
            return failure(q, "index_missing", "relation index missing")
        }
        Err(_) => return failure(q, "index_stale", "relation index stale"),
    };
    let name = symbol.unwrap_or_default();
    let mut result = json!({"op":op,"status":"ok","reason":null,"omitted":0,"coverage":{"index_complete":idx.complete,"overflowed":idx.overflow.contains(name)}});
    let postings = |s: &str| {
        idx.postings.get(s).into_iter().flatten().filter_map(|p| {
            let path = idx.files.get(p.file as usize)?;
            policy
                .allows(path)
                .then_some((path.as_str(), p.line as usize, p.kind))
        })
    };
    let definitions = postings(name).filter(|(_, _, kind)| *kind == RelationKind::Definition);
    if !policy.cfg.lsp_servers.is_empty()
        && matches!(op, "definitions" | "references" | "impact")
        && !idx.overflow.contains(name)
    {
        let mut anchors = definitions.clone();
        if let (Some((path, line, _)), None) = (anchors.next(), anchors.next()) {
            if let Some(rows) = semantic_rows(root, policy, op, name, path, line).await {
                result["provider"] = json!("lsp");
                if rows.is_empty() {
                    result["status"] = json!("not_found");
                }
                result["matches"] = Value::Array(rows);
                return result;
            }
        }
    }
    let mut rows = Vec::new();
    match op {
        "impact" | "references" => {
            let mut excluded = BTreeSet::new();
            if op == "impact" {
                excluded.extend(definitions.map(|(path, _, _)| path.to_owned()));
            }
            let impact = idx.impact(
                &[ChangedSymbol {
                    name: name.into(),
                    side: ChangeSide::New,
                }],
                &excluded,
                50,
            );
            result["ambiguous"] = json!(!impact.ambiguous.is_empty());
            result["omitted"] = json!(impact.omitted);
            rows.extend(
                impact
                    .rows
                    .iter()
                    .filter(|r| policy.allows(&r.path))
                    .map(|r| json!(r)),
            );
        }
        "tests" => {
            let mut tests = BTreeMap::new();
            let mut names = BTreeSet::new();
            if let Some((path, text)) = file {
                for s in extract_symbols(path, &text) {
                    if s.is_test {
                        tests.insert((path,s.start_line),json!({"path":path,"line":s.start_line,"end_line":s.end_line,"kind":"test","symbol":s.name}));
                    } else if let Some(n) = bare_symbol_name(&s.name) {
                        names.insert(n.to_owned());
                    }
                }
            } else {
                names.insert(name.to_owned());
            }
            for n in names {
                if idx.overflow.contains(&n) {
                    result["coverage"]["overflowed"] = json!(true);
                }
                for (path, line, kind) in
                    postings(&n).filter(|(_, _, k)| *k == RelationKind::TestReference)
                {
                    tests
                        .entry((path, line))
                        .or_insert_with(|| json!({"path":path,"line":line,"kind":kind,"symbol":n}));
                }
            }
            rows.extend(tests.into_values());
        }
        _ => {
            let mut source = None;
            for (path, line, kind) in definitions {
                if file.as_ref().is_some_and(|(p, _)| *p != path) {
                    continue;
                }
                let text = match &file {
                    Some((_, text)) => text.clone(),
                    None => match policy.read(root, path) {
                        Some(t) => t,
                        None => return denied(),
                    },
                };
                let mut row = json!({"path":path,"line":line,"kind":kind,"symbol":name});
                let found = extract_symbols(path, &text)
                    .into_iter()
                    .filter(|s| {
                        bare_symbol_name(&s.name) == Some(name) && s.start_line.abs_diff(line) <= 3
                    })
                    .min_by_key(|s| s.start_line.abs_diff(line));
                if let Some(s) = found {
                    row["line"] = json!(s.start_line);
                    row["end_line"] = json!(s.end_line);
                    source = Some((path, text, s.start_line, s.end_line));
                } else {
                    row["status"] = json!("stale");
                }
                rows.push(row);
            }
            if rows.len() > 1 {
                result["status"] = json!("ambiguous");
            } else if op == "read" {
                if let Some((path, text, start, end)) = source {
                    let mut read = excerpt(q, path, &text, start, end, Some(name));
                    read["coverage"] = result["coverage"].take();
                    return read;
                }
                result["status"] = json!("stale_span");
            }
        }
    }
    if rows.is_empty() {
        result["status"] = json!("not_found");
    }
    result["matches"] = Value::Array(rows);
    result
}

fn excerpt(
    q: &Value,
    path: &str,
    text: &str,
    start: usize,
    end: usize,
    symbol: Option<&str>,
) -> Value {
    let count = text.lines().count();
    if end > count {
        let mut stale = failure(q, "stale_span", "span exceeds current file");
        stale["line_count"] = json!(count);
        return stale;
    }
    let last = end.min(start + 399);
    let body: String = text
        .split_inclusive('\n')
        .skip(start - 1)
        .take(last - start + 1)
        .collect();
    let mut row = json!({"path":path,"line":start,"start_line":start,"end_line":last,"symbol":symbol,"excerpt":body});
    if last < end {
        row["excerpt_truncated"] = json!(true);
    }
    json!({"op":"read","status":if last<end{"truncated"}else{"ok"},"matches":[row],"omitted":0,"reason":null})
}

fn chars(v: &Value) -> usize {
    v.to_string().chars().count()
}

fn bounded(mut response: Value, mut results: Vec<Value>, budget: usize) -> Value {
    let n = results.len();
    let sizes: Vec<_> = results.iter().map(chars).collect();
    if results.iter().any(|r| r["status"] == "truncated") {
        response["truncated"] = json!(true);
    }
    // Empty brackets already counted. Reserve the commas between results.
    let available = budget.saturating_sub(chars(&response) + n - 1);
    if sizes.iter().sum::<usize>() > available {
        response["truncated"] = json!(true);
        let share = available / n;
        let mut surplus = available - sizes.iter().map(|s| share.min(*s)).sum::<usize>();
        for (r, size) in results.iter_mut().zip(sizes) {
            if size <= share {
                continue;
            }
            let allowance = size.min(share + surplus);
            if size > allowance {
                trim_result(r, allowance);
            }
            surplus = (share + surplus).saturating_sub(chars(r));
        }
    }
    response["results"] = Value::Array(results);
    if chars(&response) <= budget {
        return response;
    }
    // Even per-query metadata can exceed the limit for eight queries at 256.
    let minimal =
        json!({"budget":budget,"truncated":true,"results":vec![json!({"status":"truncated"});n]});
    if chars(&minimal) <= budget {
        return minimal;
    }
    for fallback in [
        json!({"budget":budget,"truncated":true}),
        json!({}),
        json!(0),
    ] {
        if chars(&fallback) <= budget {
            return fallback;
        }
    }
    unreachable!("effective budget is positive")
}

fn trim_result(r: &mut Value, limit: usize) {
    r["status"] = json!("truncated");
    if let Some(text) = r["matches"][0]["excerpt"].as_str() {
        let text = text.to_owned();
        r["matches"][0]["excerpt"] = json!("");
        r["matches"][0]["excerpt_truncated"] = json!(true);
        let mut remaining = limit.saturating_sub(chars(r));
        let mut bytes = 0;
        for ch in text.chars() {
            let cost = match ch {
                '"' | '\\' | '\n' | '\r' | '\t' | '\x08' | '\x0c' => 2,
                '\x00'..='\x1f' => 6,
                _ => 1,
            };
            if cost > remaining {
                break;
            }
            remaining -= cost;
            bytes += ch.len_utf8();
        }
        let prefix = &text[..bytes];
        let body = prefix.rfind('\n').map_or(prefix, |i| &prefix[..=i]);
        if !body.is_empty() {
            let row = &mut r["matches"][0];
            row["end_line"] =
                json!(row["start_line"].as_u64().unwrap() + body.lines().count() as u64 - 1);
            row["excerpt"] = json!(body);
            return;
        }
    }
    let mut matches = r["matches"].take().as_array().cloned().unwrap_or_default();
    let mut omitted = r["omitted"].as_u64().unwrap_or_default() + matches.len() as u64;
    r["matches"] = json!([]);
    r["omitted"] = json!(omitted);
    let mut space = limit.saturating_sub(chars(r));
    let mut keep = 0;
    for row in &matches {
        let cost = chars(row) + usize::from(keep > 0);
        if cost > space {
            break;
        }
        space -= cost;
        keep += 1;
        omitted -= 1;
    }
    matches.truncate(keep);
    r["matches"] = Value::Array(matches);
    r["omitted"] = json!(omitted);
    if chars(r) > limit {
        *r = json!({"op":r["op"],"status":"truncated","matches":[],"omitted":omitted});
    }
    if chars(r) > limit {
        *r = json!({"status":"truncated"});
    }
}
