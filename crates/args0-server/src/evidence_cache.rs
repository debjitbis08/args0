use crate::{
    repo_index::{config_hashes, AnalysisPathPolicy},
    state::AppState,
};
use args0_core::{
    config::{project_id, ProjectConfig},
    entry_points::{evidence_reads, policy_fingerprint, FileAnchor, RELATION_EXTRACTOR_VERSION},
    evidence::{validate_evidence, EvidencePointer, EvidenceState},
    models::{Message, Role, RoleClass},
};
use serde_json::Value;
use std::{collections::BTreeSet, path::Path};

const HEADING: &str = "## Evidence from earlier turns (re-validated now)";

pub fn allowed(cfg: &ProjectConfig, role: &Role, isolated: bool) -> bool {
    let ep = &cfg.optimizer.entry_points;
    ep.enabled && ep.evidence_reuse && role.role_class == RoleClass::Worker && !isolated
}

fn fingerprint(cfg: &ProjectConfig) -> String {
    policy_fingerprint(&config_hashes(cfg).0, &cfg.optimizer.entry_points)
}

pub fn capture(
    state: &AppState,
    cfg: &ProjectConfig,
    result: &Message,
    root: &Path,
    tree: Option<&str>,
) -> anyhow::Result<()> {
    let ep = &cfg.optimizer.entry_points;
    let policy = AnalysisPathPolicy::new(&cfg.ignore_paths, ep);
    let fp = fingerprint(cfg);
    let rows = |key: &str| {
        result
            .meta
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
    };
    let edits = rows("diff_files").filter_map(|row| {
        Some(FileAnchor {
            path: row.as_str().or_else(|| row["path"].as_str())?.into(),
            lines: None,
        })
    });
    let reads = rows("tool_calls").flat_map(|call| evidence_reads(call, root));
    let mut seen = BTreeSet::new();
    let pointers: Vec<_> = edits
        .chain(reads)
        .filter_map(|a| {
            if a.path.contains('`') || a.path.chars().any(char::is_control) {
                return None;
            }
            let text = policy.read(root, &a.path)?;
            let p =
                EvidencePointer::capture(a.path, a.lines, &text, &fp, RELATION_EXTRACTOR_VERSION)?;
            seen.insert((p.path.clone(), p.lines)).then_some(p)
        })
        .take(200)
        .collect();
    if !pointers.is_empty() {
        state.store.save_evidence(
            &project_id(&state.project_root),
            result,
            tree,
            &pointers,
            ep.evidence_cache_max_bytes,
        )?;
    }
    Ok(())
}

#[derive(Default, Debug, Clone, serde::Serialize)]
pub struct Counts {
    pointers: usize,
    unchanged: usize,
    relocated: usize,
    changed: usize,
    deleted: usize,
    unknown: usize,
    chars: usize,
}

#[derive(Default)]
struct Block {
    counts: Counts,
    groups: [Vec<String>; 4],
}

impl Block {
    fn push(&mut self, p: &EvidencePointer, status: EvidenceState) {
        use EvidenceState::*;
        let c = &mut self.counts;
        c.pointers += 1;
        let path = format!("`{}`", p.path);
        let span = format!("{path} L{}-{}", p.lines.start_line, p.lines.end_line);
        match status {
            Changed => {
                c.changed += 1;
                self.groups[0].push(span)
            }
            Relocated(r) => {
                c.relocated += 1;
                self.groups[1].push(format!("{span} → L{}-{}", r.start_line, r.end_line))
            }
            Deleted => {
                c.deleted += 1;
                self.groups[2].push(path)
            }
            Unchanged => {
                c.unchanged += 1;
                self.groups[3].push(span)
            }
            Unknown => c.unknown += 1,
        }
    }

    fn render(self, budget: usize) -> (String, Counts) {
        let mut counts = self.counts;
        let mut text = String::new();
        let budget = budget.min(1200);
        if counts.pointers > 0 && budget >= HEADING.len() {
            text.push_str(HEADING);
            for (label, items) in ["Changed since read", "Moved", "Gone", "Unchanged"]
                .into_iter()
                .zip(self.groups)
            {
                let mut prefix = format!("\n{label}: ");
                for item in items {
                    if text.len() + prefix.len() + item.len() <= budget {
                        text.push_str(&prefix);
                        text.push_str(&item);
                        prefix = ", ".into();
                    }
                }
            }
        }
        counts.chars = text.chars().count();
        (text, counts)
    }
}

pub fn validate(
    state: &AppState,
    cfg: &ProjectConfig,
    conversation: &str,
    root: &Path,
    budget: usize,
) -> anyhow::Result<(String, Counts)> {
    let rows = state
        .store
        .evidence(&project_id(&state.project_root), conversation)?;
    let policy = AnalysisPathPolicy::new(&cfg.ignore_paths, &cfg.optimizer.entry_points);
    let fp = fingerprint(cfg);
    let mut block = Block::default();
    let mut touched = Vec::new();
    let mut invalid = Vec::new();
    for (id, p) in rows {
        let status =
            if p.policy_fingerprint != fp || p.extractor_version != RELATION_EXTRACTOR_VERSION {
                invalid.push(id);
                EvidenceState::Unknown
            } else {
                touched.push(id);
                match policy.read(root, &p.path) {
                    Some(text) => validate_evidence(&p, Some(&text)),
                    None if !policy.allows(&p.path)
                        || matches!(root.join(&p.path).try_exists(), Ok(false)) =>
                    {
                        EvidenceState::Deleted
                    }
                    None => EvidenceState::Unknown,
                }
            };
        block.push(&p, status);
    }
    state.store.finish_evidence_validation(&touched, &invalid)?;
    Ok(block.render(budget))
}

#[test]
fn trim_in_priority_order() {
    use EvidenceState::*;
    let p = EvidencePointer::capture("active.rs".into(), None, "test", "fp", 1).unwrap();
    for (n, label) in [(1, "Unchanged:"), (100, "Changed since read:")] {
        let mut b = Block::default();
        for _ in 0..n {
            for s in [Unchanged, Deleted, Relocated(p.lines), Changed] {
                b.push(&p, s)
            }
        }
        let (text, counts) = b.render(5000);
        assert!(counts.chars <= 1200 && text.starts_with(HEADING) && text.contains(label));
        if n == 100 {
            assert!(!text.contains("Unchanged:"));
        }
    }
    let mut b = Block::default();
    for s in [Unchanged, Deleted, Relocated(p.lines), Changed] {
        b.push(&p, s)
    }
    let (text, _) = b.render(HEADING.len() + 85);
    assert!(text.contains("Moved:") && !text.contains("Gone:") && !text.contains("Unchanged:"));
}
