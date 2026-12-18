//! P6 — Evaluation and promotion.
//!
//! Provides:
//! - Percentile latency (`p50`, `p95`)
//! - Conversation-clustered 95% confidence intervals
//! - Comparable-cohort promotion-gate evaluation (`Promote` / `Hold` / `Block`)
//! - Time-bounded, leak-free historical task replay against an original base commit

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::config::EntryPointsConfig;
use crate::entry_points::{extract_prompt_query, RepoAnalysisSnapshot};

/// Compute linear-interpolated percentile `p` in `[0.0, 100.0]`.
/// Returns `None` if `values` is empty or contains only non-finite numbers.
pub fn percentile(values: &[f64], p: f64) -> Option<f64> {
    let mut finite: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
    if finite.is_empty() {
        return None;
    }
    finite.sort_by(|a, b| a.total_cmp(b));
    let clamped = p.clamp(0.0, 100.0);
    if finite.len() == 1 {
        return Some(finite[0]);
    }
    let rank = (clamped / 100.0) * (finite.len() - 1) as f64;
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    let frac = rank - lo as f64;
    Some(finite[lo] + frac * (finite[hi] - finite[lo]))
}

/// Conversation-clustered mean and 95% confidence interval.
///
/// Each conversation contributes one cluster mean so repeated turns in the same
/// conversation do not artificially shrink uncertainty.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfidenceInterval {
    pub mean: f64,
    /// Lower 95% CI bound (`None` when `n_clusters < 2`).
    pub lower: Option<f64>,
    /// Upper 95% CI bound (`None` when `n_clusters < 2`).
    pub upper: Option<f64>,
    pub n_clusters: usize,
}

/// Compute a 95% confidence interval clustered by conversation ID.
pub fn clustered_ci(by_conversation: &BTreeMap<String, Vec<f64>>) -> Option<ConfidenceInterval> {
    let mut cluster_means = Vec::new();
    for vals in by_conversation.values() {
        let finite: Vec<f64> = vals.iter().copied().filter(|v| v.is_finite()).collect();
        if !finite.is_empty() {
            let sum: f64 = finite.iter().sum();
            cluster_means.push(sum / finite.len() as f64);
        }
    }
    let n = cluster_means.len();
    if n == 0 {
        return None;
    }
    let mean = cluster_means.iter().sum::<f64>() / n as f64;
    if n < 2 {
        return Some(ConfidenceInterval {
            mean,
            lower: None,
            upper: None,
            n_clusters: n,
        });
    }
    let var = cluster_means
        .iter()
        .map(|m| (m - mean).powi(2))
        .sum::<f64>()
        / (n - 1) as f64;
    let se = (var / n as f64).sqrt();
    let half = 1.96 * se;
    Some(ConfidenceInterval {
        mean,
        lower: Some(mean - half),
        upper: Some(mean + half),
        n_clusters: n,
    })
}

/// One observed turn fed into promotion evaluation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CohortObservation {
    pub conversation_id: String,
    pub experiment_id: String,
    pub arm: String,
    pub role_class: String,
    pub cold: Option<bool>,
    pub candidate_mode: Option<String>,
    pub navigation_calls: Option<f64>,
    pub input_tokens: Option<f64>,
    pub cost_usd: Option<f64>,
    pub acquisition_ms: Option<f64>,
    pub recall_at_5: Option<f64>,
    /// `Some(true)` = verified/accepted, `Some(false)` = failed/unverified, `None` = unknown.
    pub verified_outcome: Option<bool>,
    /// `Some(true)` = first check passed, `Some(false)` = failed, `None` = unknown.
    pub first_check_passed: Option<bool>,
    /// Number of retry/corrective turns through acceptance (`None` if unknown).
    pub rework_turns: Option<u64>,
}

/// Adjudicated review & isolation safety signals for promotion gating.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReviewSafetySummary {
    pub isolation_failures: u64,
    pub lost_critical_defects: u64,
    pub confirmed_defect_recall: Option<f64>,
    pub control_defect_recall: Option<f64>,
    pub clean_control_false_positives: u64,
    pub control_false_positives: u64,
    pub joint_misses: u64,
    pub control_joint_misses: u64,
}

/// Configurable thresholds for promotion decisions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromotionThresholds {
    pub min_conversations_per_arm: usize,
    /// Proposed experimental goal: 30% fewer cold navigation calls.
    pub target_nav_call_reduction_pct: f64,
    /// Proposed experimental goal: 25% fewer acquisition/input tokens.
    pub target_token_reduction_pct: f64,
    /// Proposed experimental goal: 15% lower cost per verified outcome.
    pub target_cost_reduction_pct: f64,
}

impl Default for PromotionThresholds {
    fn default() -> Self {
        Self {
            min_conversations_per_arm: 5,
            target_nav_call_reduction_pct: 30.0,
            target_token_reduction_pct: 25.0,
            target_cost_reduction_pct: 15.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromotionVerdict {
    Promote,
    Hold,
    Block,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArmMetricsSummary {
    pub arm: String,
    pub turns: u64,
    pub conversations: usize,
    pub p50_acquisition_ms: Option<f64>,
    pub p95_acquisition_ms: Option<f64>,
    pub navigation_calls_ci: Option<ConfidenceInterval>,
    pub input_tokens_ci: Option<ConfidenceInterval>,
    pub cost_usd_ci: Option<ConfidenceInterval>,
    pub recall_at_5_ci: Option<ConfidenceInterval>,
    pub verified_outcomes: u64,
    pub unknown_outcomes: u64,
    pub cost_per_verified_outcome_usd: Option<f64>,
    pub first_check_pass_rate: Option<f64>,
    pub avg_rework_turns: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromotionGoalsStatus {
    pub nav_calls_goal_met: Option<bool>,
    pub tokens_goal_met: Option<bool>,
    pub cost_goal_met: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CohortPromotionComparison {
    pub experiment_id: String,
    pub role_class: String,
    pub cold: Option<bool>,
    pub candidate_mode: Option<String>,
    pub verdict: PromotionVerdict,
    pub reasons: Vec<String>,
    pub active: ArmMetricsSummary,
    pub control: ArmMetricsSummary,
    pub nav_call_reduction_pct: Option<f64>,
    pub token_reduction_pct: Option<f64>,
    pub cost_per_verified_reduction_pct: Option<f64>,
    pub goals: PromotionGoalsStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromotionReport {
    pub overall_verdict: PromotionVerdict,
    pub comparisons: Vec<CohortPromotionComparison>,
    pub safety: ReviewSafetySummary,
    pub thresholds: PromotionThresholds,
}

fn summarize_arm(arm: &str, rows: &[&CohortObservation]) -> ArmMetricsSummary {
    let mut convs = BTreeSet::new();
    let mut acq_ms = Vec::new();
    let mut nav_by_conv: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut tok_by_conv: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut cost_by_conv: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut recall_by_conv: BTreeMap<String, Vec<f64>> = BTreeMap::new();

    let mut verified_outcomes = 0u64;
    let mut unknown_outcomes = 0u64;
    let mut total_cost_for_known = 0.0f64;
    let mut any_cost = false;

    let mut check_known = 0u64;
    let mut check_passed = 0u64;
    let mut rework_sum = 0u64;
    let mut rework_known = 0u64;

    for row in rows {
        convs.insert(row.conversation_id.clone());
        if let Some(ms) = row.acquisition_ms {
            acq_ms.push(ms);
        }
        if let Some(v) = row.navigation_calls {
            nav_by_conv
                .entry(row.conversation_id.clone())
                .or_default()
                .push(v);
        }
        if let Some(v) = row.input_tokens {
            tok_by_conv
                .entry(row.conversation_id.clone())
                .or_default()
                .push(v);
        }
        if let Some(v) = row.cost_usd {
            cost_by_conv
                .entry(row.conversation_id.clone())
                .or_default()
                .push(v);
            total_cost_for_known += v;
            any_cost = true;
        }
        if let Some(v) = row.recall_at_5 {
            recall_by_conv
                .entry(row.conversation_id.clone())
                .or_default()
                .push(v);
        }
        match row.verified_outcome {
            Some(true) => verified_outcomes += 1,
            Some(false) => {}
            None => unknown_outcomes += 1,
        }
        if let Some(passed) = row.first_check_passed {
            check_known += 1;
            if passed {
                check_passed += 1;
            }
        }
        if let Some(rework) = row.rework_turns {
            rework_known += 1;
            rework_sum += rework;
        }
    }

    let cost_per_verified_outcome_usd = if any_cost && verified_outcomes > 0 {
        Some(total_cost_for_known / verified_outcomes as f64)
    } else {
        None
    };

    ArmMetricsSummary {
        arm: arm.to_string(),
        turns: rows.len() as u64,
        conversations: convs.len(),
        p50_acquisition_ms: percentile(&acq_ms, 50.0),
        p95_acquisition_ms: percentile(&acq_ms, 95.0),
        navigation_calls_ci: clustered_ci(&nav_by_conv),
        input_tokens_ci: clustered_ci(&tok_by_conv),
        cost_usd_ci: clustered_ci(&cost_by_conv),
        recall_at_5_ci: clustered_ci(&recall_by_conv),
        verified_outcomes,
        unknown_outcomes,
        cost_per_verified_outcome_usd,
        first_check_pass_rate: (check_known > 0).then(|| check_passed as f64 / check_known as f64),
        avg_rework_turns: (rework_known > 0).then(|| rework_sum as f64 / rework_known as f64),
    }
}

fn reduction_pct(control: Option<f64>, active: Option<f64>) -> Option<f64> {
    let c = control?;
    let a = active?;
    if c <= 0.0 {
        return None;
    }
    Some(((c - a) / c) * 100.0)
}

/// Evaluate promotion readiness across comparable cohorts (`active` vs `control`).
pub fn evaluate_promotion(
    observations: &[CohortObservation],
    safety: ReviewSafetySummary,
    thresholds: PromotionThresholds,
) -> PromotionReport {
    type CohortKey = (String, String, Option<bool>, Option<String>);
    let mut grouped: BTreeMap<CohortKey, Vec<&CohortObservation>> = BTreeMap::new();
    for obs in observations {
        if obs.arm != "active" && obs.arm != "control" {
            continue;
        }
        grouped
            .entry((
                obs.experiment_id.clone(),
                obs.role_class.clone(),
                obs.cold,
                obs.candidate_mode.clone(),
            ))
            .or_default()
            .push(obs);
    }

    let mut comparisons = Vec::new();
    for ((experiment_id, role_class, cold, candidate_mode), rows) in grouped {
        let active_rows: Vec<&CohortObservation> =
            rows.iter().copied().filter(|r| r.arm == "active").collect();
        let control_rows: Vec<&CohortObservation> = rows
            .iter()
            .copied()
            .filter(|r| r.arm == "control")
            .collect();
        if active_rows.is_empty() && control_rows.is_empty() {
            continue;
        }

        let active = summarize_arm("active", &active_rows);
        let control = summarize_arm("control", &control_rows);

        let nav_red = reduction_pct(
            control.navigation_calls_ci.as_ref().map(|c| c.mean),
            active.navigation_calls_ci.as_ref().map(|c| c.mean),
        );
        let tok_red = reduction_pct(
            control.input_tokens_ci.as_ref().map(|c| c.mean),
            active.input_tokens_ci.as_ref().map(|c| c.mean),
        );
        let cost_red = reduction_pct(
            control.cost_per_verified_outcome_usd,
            active.cost_per_verified_outcome_usd,
        );

        let goals = PromotionGoalsStatus {
            nav_calls_goal_met: nav_red.map(|v| v >= thresholds.target_nav_call_reduction_pct),
            tokens_goal_met: tok_red.map(|v| v >= thresholds.target_token_reduction_pct),
            cost_goal_met: cost_red.map(|v| v >= thresholds.target_cost_reduction_pct),
        };

        let mut reasons = Vec::new();
        let mut blocked = false;
        let mut hold = false;

        if safety.isolation_failures > 0 {
            blocked = true;
            reasons.push(format!(
                "isolation failures must be 0 (found {})",
                safety.isolation_failures
            ));
        }
        if safety.lost_critical_defects > 0 {
            blocked = true;
            reasons.push(format!(
                "lost known critical defects must be 0 (found {})",
                safety.lost_critical_defects
            ));
        }
        if let (Some(a_recall), Some(c_recall)) = (
            safety.confirmed_defect_recall,
            safety.control_defect_recall,
        ) {
            if a_recall + 1e-6 < c_recall {
                blocked = true;
                reasons.push(format!(
                    "confirmed defect recall regressed ({:.1}% vs {:.1}% control)",
                    a_recall * 100.0,
                    c_recall * 100.0
                ));
            }
        }
        if safety.clean_control_false_positives > safety.control_false_positives {
            blocked = true;
            reasons.push(format!(
                "clean-control false positives increased ({} vs {} control)",
                safety.clean_control_false_positives, safety.control_false_positives
            ));
        }
        if safety.joint_misses > safety.control_joint_misses {
            blocked = true;
            reasons.push(format!(
                "joint misses increased ({} vs {} control)",
                safety.joint_misses, safety.control_joint_misses
            ));
        }
        if let (Some(a_pass), Some(c_pass)) =
            (active.first_check_pass_rate, control.first_check_pass_rate)
        {
            if a_pass + 1e-6 < c_pass {
                blocked = true;
                reasons.push(format!(
                    "first-check pass rate regressed ({:.1}% vs {:.1}% control)",
                    a_pass * 100.0,
                    c_pass * 100.0
                ));
            }
        }
        if let (Some(a_rework), Some(c_rework)) =
            (active.avg_rework_turns, control.avg_rework_turns)
        {
            if a_rework > c_rework + 1e-6 {
                blocked = true;
                reasons.push(format!(
                    "rework turns increased ({a_rework:.2} vs {c_rework:.2} control)"
                ));
            }
        }

        if active.conversations < thresholds.min_conversations_per_arm
            || control.conversations < thresholds.min_conversations_per_arm
        {
            hold = true;
            reasons.push(format!(
                "insufficient conversation clusters (active={}, control={}, min={})",
                active.conversations, control.conversations, thresholds.min_conversations_per_arm
            ));
        }

        let verdict = if blocked {
            PromotionVerdict::Block
        } else if hold {
            PromotionVerdict::Hold
        } else {
            PromotionVerdict::Promote
        };

        comparisons.push(CohortPromotionComparison {
            experiment_id,
            role_class,
            cold,
            candidate_mode,
            verdict,
            reasons,
            active,
            control,
            nav_call_reduction_pct: nav_red,
            token_reduction_pct: tok_red,
            cost_per_verified_reduction_pct: cost_red,
            goals,
        });
    }

    let overall_verdict = if safety.isolation_failures > 0
        || safety.lost_critical_defects > 0
        || comparisons
            .iter()
            .any(|c| c.verdict == PromotionVerdict::Block)
    {
        PromotionVerdict::Block
    } else if comparisons.is_empty()
        || comparisons
            .iter()
            .any(|c| c.verdict == PromotionVerdict::Hold)
    {
        PromotionVerdict::Hold
    } else {
        PromotionVerdict::Promote
    };

    PromotionReport {
        overall_verdict,
        comparisons,
        safety,
        thresholds,
    }
}

/// Specification for replaying a historical task against its original base.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoricalTaskSpec {
    pub task_id: String,
    pub conversation_id: String,
    pub base_commit: String,
    pub created_at: i64,
    pub prompt: String,
    pub explicit_refs: Vec<String>,
    pub target_paths: Vec<String>,
}

/// Configuration for leak-free historical replay splits and exclusions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayConfig {
    /// Task IDs used for calibration; always excluded from evaluation.
    pub calibration_task_ids: BTreeSet<String>,
    /// Relative paths (e.g. answer keys) excluded from targets and ranking.
    pub excluded_paths: BTreeSet<String>,
    /// Optional timestamp cutoff separating train (`< cutoff`) from eval (`>= cutoff`).
    pub time_split_cutoff: Option<i64>,
    /// Conversations held out for evaluation regardless of timestamp.
    pub held_out_conversations: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplaySplit {
    Train,
    Eval,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ReplayOutcome {
    Evaluated {
        task_id: String,
        split: ReplaySplit,
        recall_at_5: Option<f64>,
        precision_at_5: Option<f64>,
        candidate_count: usize,
        acquisition_ms: u64,
    },
    Skipped {
        task_id: String,
        reason: String,
    },
}

/// Replay a historical task against a pre-built snapshot of its original base commit.
///
/// Verifies that `base_commit` exists in `repo_root` (so unreconstructable bases are
/// reported as `Skipped`), excludes calibration tasks and answer-key paths, assigns
/// the train/eval split by conversation and time, and scores deterministic top-5
/// entry-point recall/precision without reading future commits.
pub fn replay_historical_task(
    repo_root: &Path,
    task: &HistoricalTaskSpec,
    replay_cfg: &ReplayConfig,
    ep_cfg: &EntryPointsConfig,
    base_snapshot: Option<&RepoAnalysisSnapshot>,
) -> ReplayOutcome {
    if replay_cfg.calibration_task_ids.contains(&task.task_id) {
        return ReplayOutcome::Skipped {
            task_id: task.task_id.clone(),
            reason: "calibration example excluded from evaluation".into(),
        };
    }

    let verify = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("{}^{{commit}}", task.base_commit))
        .output();
    match verify {
        Ok(out) if out.status.success() => {}
        _ => {
            return ReplayOutcome::Skipped {
                task_id: task.task_id.clone(),
                reason: format!("base commit '{}' cannot be reconstructed", task.base_commit),
            };
        }
    }

    let Some(snapshot) = base_snapshot else {
        return ReplayOutcome::Skipped {
            task_id: task.task_id.clone(),
            reason: "base snapshot unavailable".into(),
        };
    };

    let split = if replay_cfg
        .held_out_conversations
        .contains(&task.conversation_id)
        || replay_cfg
            .time_split_cutoff
            .is_some_and(|cutoff| task.created_at >= cutoff)
    {
        ReplaySplit::Eval
    } else {
        ReplaySplit::Train
    };

    let eligible_targets: BTreeSet<&str> = task
        .target_paths
        .iter()
        .map(String::as_str)
        .filter(|p| !replay_cfg.excluded_paths.contains(*p))
        .collect();

    let started = Instant::now();
    let cited_refs: Vec<&str> = task.explicit_refs.iter().map(String::as_str).collect();
    let known_files: Vec<&str> = snapshot
        .indexed_files
        .iter()
        .map(|f| f.path.as_str())
        .filter(|p| !replay_cfg.excluded_paths.contains(*p))
        .collect();
    let query = extract_prompt_query(&task.prompt, &cited_refs, &known_files);
    let candidates = snapshot.rank(&query, ep_cfg);
    let acquisition_ms = started.elapsed().as_millis() as u64;

    let top5: Vec<&str> = candidates
        .iter()
        .map(|c| c.path.as_str())
        .filter(|p| !replay_cfg.excluded_paths.contains(*p))
        .take(5)
        .collect();

    let (recall_at_5, precision_at_5) = if eligible_targets.is_empty() {
        (None, None)
    } else {
        let hits = top5
            .iter()
            .filter(|p| eligible_targets.contains(**p))
            .collect::<BTreeSet<_>>()
            .len();
        let recall = hits as f64 / eligible_targets.len() as f64;
        let precision = if top5.is_empty() {
            0.0
        } else {
            hits as f64 / top5.len() as f64
        };
        (Some(recall), Some(precision))
    };

    ReplayOutcome::Evaluated {
        task_id: task.task_id.clone(),
        split,
        recall_at_5,
        precision_at_5,
        candidate_count: candidates.len(),
        acquisition_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_computes_p50_and_p95() {
        assert_eq!(percentile(&[], 50.0), None);
        assert_eq!(percentile(&[42.0], 95.0), Some(42.0));
        let vals = vec![10.0, 20.0, 30.0, 40.0, 100.0];
        assert_eq!(percentile(&vals, 50.0), Some(30.0));
        let p95 = percentile(&vals, 95.0).unwrap();
        assert!((p95 - 88.0).abs() < 1e-6, "p95={p95}");
    }

    #[test]
    fn clustered_ci_uses_conversation_as_cluster_unit() {
        let mut by_conv = BTreeMap::new();
        by_conv.insert("c1".into(), vec![10.0, 10.0, 10.0]);
        by_conv.insert("c2".into(), vec![20.0]);
        let ci = clustered_ci(&by_conv).unwrap();
        assert_eq!(ci.n_clusters, 2);
        assert!((ci.mean - 15.0).abs() < 1e-6);
        assert!(ci.lower.unwrap() < ci.mean);
        assert!(ci.upper.unwrap() > ci.mean);

        let mut single = BTreeMap::new();
        single.insert("c1".into(), vec![10.0, 20.0]);
        let ci1 = clustered_ci(&single).unwrap();
        assert_eq!(ci1.n_clusters, 1);
        assert!((ci1.mean - 15.0).abs() < 1e-6);
        assert_eq!(ci1.lower, None);
        assert_eq!(ci1.upper, None);
    }

    fn make_obs(conv: &str, arm: &str, nav: f64, tok: f64, cost: f64) -> CohortObservation {
        CohortObservation {
            conversation_id: conv.into(),
            experiment_id: "exp-1".into(),
            arm: arm.into(),
            role_class: "worker".into(),
            cold: Some(true),
            candidate_mode: Some("lexical".into()),
            navigation_calls: Some(nav),
            input_tokens: Some(tok),
            cost_usd: Some(cost),
            acquisition_ms: Some(12.0),
            recall_at_5: Some(0.8),
            verified_outcome: Some(true),
            first_check_passed: Some(true),
            rework_turns: Some(0),
        }
    }

    #[test]
    fn promotion_holds_when_samples_insufficient_and_promotes_when_gates_pass() {
        let obs = vec![
            make_obs("c1", "control", 10.0, 1000.0, 0.20),
            make_obs("c2", "active", 6.0, 700.0, 0.14),
        ];
        let report = evaluate_promotion(&obs, ReviewSafetySummary::default(), Default::default());
        assert_eq!(report.overall_verdict, PromotionVerdict::Hold);

        let thresholds = PromotionThresholds {
            min_conversations_per_arm: 1,
            ..Default::default()
        };
        let report_ok = evaluate_promotion(&obs, ReviewSafetySummary::default(), thresholds);
        assert_eq!(report_ok.overall_verdict, PromotionVerdict::Promote);
        let cmp = &report_ok.comparisons[0];
        assert_eq!(cmp.goals.nav_calls_goal_met, Some(true));
        assert_eq!(cmp.goals.tokens_goal_met, Some(true));
        assert_eq!(cmp.goals.cost_goal_met, Some(true));
    }

    #[test]
    fn promotion_blocks_on_isolation_failure_or_quality_regression() {
        let obs = vec![
            make_obs("c1", "control", 10.0, 1000.0, 0.20),
            make_obs("c2", "active", 6.0, 700.0, 0.14),
        ];
        let thresholds = PromotionThresholds {
            min_conversations_per_arm: 1,
            ..Default::default()
        };
        let safety = ReviewSafetySummary {
            isolation_failures: 1,
            ..Default::default()
        };
        let report = evaluate_promotion(&obs, safety, thresholds);
        assert_eq!(report.overall_verdict, PromotionVerdict::Block);
    }

    #[test]
    fn replay_skips_calibration_and_missing_base_commit() {
        let task = HistoricalTaskSpec {
            task_id: "t-cal".into(),
            conversation_id: "c1".into(),
            base_commit: "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".into(),
            created_at: 1000,
            prompt: "fix config".into(),
            explicit_refs: vec![],
            target_paths: vec!["src/lib.rs".into()],
        };
        let mut cfg = ReplayConfig::default();
        cfg.calibration_task_ids.insert("t-cal".into());
        let out = replay_historical_task(
            Path::new("."),
            &task,
            &cfg,
            &EntryPointsConfig::default(),
            None,
        );
        assert!(matches!(out, ReplayOutcome::Skipped { .. }));

        cfg.calibration_task_ids.clear();
        let out2 = replay_historical_task(
            Path::new("."),
            &task,
            &cfg,
            &EntryPointsConfig::default(),
            None,
        );
        assert!(matches!(
            out2,
            ReplayOutcome::Skipped { reason, .. } if reason.contains("cannot be reconstructed")
        ));
    }
}
