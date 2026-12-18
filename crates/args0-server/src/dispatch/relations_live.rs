use super::{AnalysisPathPolicy, AppState, BTreeMap, BTreeSet, Path, RepoAnalysisSnapshot};
use args0_core::entry_points::{
    extract_symbols, is_test_file, policy_fingerprint, ImpactResult, RelationIndex,
    RELATION_EXTRACTOR_VERSION,
};

#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RelationStatus {
    #[default]
    NotRequested,
    Used,
    Missing,
    Stale,
    Unavailable,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub(super) struct RelationObservation {
    pub status: RelationStatus,
    rows: usize,
    omitted: usize,
    ambiguous: usize,
    overflowed: usize,
    complete: bool,
}

impl RelationObservation {
    pub fn used(result: &ImpactResult) -> Self {
        Self {
            status: RelationStatus::Used,
            rows: result.rows.len(),
            omitted: result.omitted,
            ambiguous: result.ambiguous.len(),
            overflowed: result.overflowed.len(),
            complete: result.complete,
        }
    }
}

pub(super) async fn dirty_paths(state: &AppState, root: &Path) -> BTreeSet<String> {
    state
        .worktrees
        .porcelain_status_in(root)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(_, path)| path)
        .collect()
}

pub(super) async fn changed_paths_since(
    state: &AppState,
    root: &Path,
    head_sha: &str,
) -> Option<BTreeSet<String>> {
    let mut changed = dirty_paths(state, root).await;
    if !head_sha.is_empty() && head_sha != "non-git" {
        let diff = tokio::process::Command::from(crate::repo_index::git(root))
            .args([
                "diff",
                "--name-only",
                "--no-renames",
                "--no-ext-diff",
                "-z",
                head_sha,
                "--",
            ])
            .output()
            .await
            .ok()?;
        if !diff.status.success() {
            return None;
        }
        changed.extend(
            diff.stdout
                .split(|&b| b == 0)
                .filter(|raw| !raw.is_empty())
                .filter_map(|raw| std::str::from_utf8(raw).ok().map(str::to_owned)),
        );
    }
    Some(changed)
}

pub(crate) async fn live_relations(
    state: &AppState,
    policy: &AnalysisPathPolicy<'_>,
    snapshot: &RepoAnalysisSnapshot,
    root: &Path,
) -> Result<RelationIndex, RelationStatus> {
    let index = snapshot.relations.as_ref().ok_or(RelationStatus::Missing)?;
    if index.extractor_version != RELATION_EXTRACTOR_VERSION
        || index.policy_fingerprint != policy_fingerprint(&snapshot.ignore_paths_hash, policy.cfg)
    {
        return Err(RelationStatus::Stale);
    }
    let paths = changed_paths_since(state, root, &snapshot.head_sha)
        .await
        .ok_or(RelationStatus::Stale)?;
    let mut changes = BTreeMap::new();
    let mut complete = true;
    let mut indexed = 0;
    for path in paths.into_iter().filter(|p| policy.allows(p)) {
        if matches!(root.join(&path).symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            changes.insert(path, None);
            continue;
        }
        if indexed < policy.cfg.max_indexed_files {
            if let Some(text) = policy.read(root, &path) {
                let symbols = extract_symbols(&path, &text);
                let test = is_test_file(&path);
                changes.insert(path, Some((text, symbols, test)));
                indexed += 1;
                continue;
            }
        }
        complete = false;
    }
    let mut live = index.with_overlay(&changes);
    live.complete &= complete;
    Ok(live)
}
