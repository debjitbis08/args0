#![allow(dead_code)]

use args0_core::config::WorkflowConfig;
use args0_core::interaction::{EscalationRequest, SliceContract, SliceKind, SliceRisk};
use args0_core::models::{ModelTier, Verdict};
use args0_core::policy::glob_match;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriageDecision {
    pub tier: ModelTier,
    pub reason: &'static str,
}

/// Deterministic server triage (`Section 4.1`): decides whether a Slice Contract routes to
/// `Light`, `Standard`, or `Heavy` without LLM guesswork.
pub fn triage_slice_tier(
    contract: &SliceContract,
    wf: &WorkflowConfig,
    has_configured_checks: bool,
) -> TriageDecision {
    if contract.slice_kind == SliceKind::Tricky
        || contract.risk == SliceRisk::High
        || contract
            .allowed_files
            .iter()
            .any(|f| wf.critical_paths.iter().any(|pat| glob_match(pat, f)))
    {
        return TriageDecision {
            tier: ModelTier::Heavy,
            reason: "critical-or-tricky",
        };
    }
    if contract.slice_kind == SliceKind::Craft {
        return TriageDecision {
            tier: ModelTier::Standard,
            reason: "craft-slice",
        };
    }
    if !has_configured_checks && wf.require_checks_for_light {
        return TriageDecision {
            tier: ModelTier::Standard,
            reason: "missing-required-checks",
        };
    }
    TriageDecision {
        tier: ModelTier::Light,
        reason: "mechanical-slice-with-checks",
    }
}

pub struct Gate0Input<'a> {
    pub workflow: &'a WorkflowConfig,
    pub contract: &'a SliceContract,
    pub changed_files: &'a [String],
    pub diff_additions: u64,
    pub diff_deletions: u64,
    pub diff_patch: Option<&'a str>,
    pub checks_ready: Option<bool>,
    pub light_retries_used: usize,
    pub escalation_request: Option<&'a EscalationRequest>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate0Outcome {
    Passed,
    RetryLight {
        reason: String,
    },
    Escalate {
        next_tier: ModelTier,
        rollback: bool,
        reason: String,
    },
}

/// Heuristic detection of test-weakening patterns in added diff lines (`+...`).
pub fn detect_test_weakening(diff_patch: &str) -> Option<&'static str> {
    for line in diff_patch.lines() {
        if !line.starts_with('+') || line.starts_with("+++") {
            continue;
        }
        let body = &line[1..];
        if body.contains("#[ignore]") {
            return Some("added `#[ignore]` attribute");
        }
        if body.contains("it.skip(") || body.contains("test.skip(") || body.contains("describe.skip(")
        {
            return Some("added skipped JS/TS test");
        }
        if body.contains("assert!(true)") {
            return Some("added trivial `assert!(true)`");
        }
    }
    None
}

/// Server-enforced Gate 0 evaluation for `Light` slice execution (`Section 4.1`).
pub fn evaluate_gate0(input: &Gate0Input<'_>) -> Gate0Outcome {
    let wf = input.workflow;
    let contract = input.contract;

    if let Some(esc) = input.escalation_request {
        let next = match esc.suggested_tier {
            ModelTier::Light => ModelTier::Standard,
            other => other,
        };
        return Gate0Outcome::Escalate {
            next_tier: next,
            rollback: wf.auto_rollback_on_light_escalation && esc.revert_worktree,
            reason: format!("worker requested escalation: {}", esc.reason),
        };
    }

    if wf.enforce_slice_file_fence && !contract.allowed_files.is_empty() {
        let out_of_scope: Vec<&String> = input
            .changed_files
            .iter()
            .filter(|f| {
                !contract
                    .allowed_files
                    .iter()
                    .any(|pat| glob_match(pat, f))
            })
            .collect();
        if !out_of_scope.is_empty() {
            let sample: Vec<&str> = out_of_scope.iter().take(3).map(|s| s.as_str()).collect();
            return Gate0Outcome::Escalate {
                next_tier: ModelTier::Standard,
                rollback: wf.auto_rollback_on_light_escalation,
                reason: format!(
                    "allowed_files fence violated ({})",
                    sample.join(", ")
                ),
            };
        }
    }

    if let Some(patch) = input.diff_patch {
        if let Some(weak) = detect_test_weakening(patch) {
            return Gate0Outcome::Escalate {
                next_tier: ModelTier::Standard,
                rollback: wf.auto_rollback_on_light_escalation,
                reason: format!("test-weakening detected: {weak}"),
            };
        }
    }

    if let Some(expected) = contract.expected_diff_lines {
        if expected > 0 {
            let actual = input.diff_additions.saturating_add(input.diff_deletions);
            let limit = (expected as f64) * wf.max_light_bloat_ratio;
            if (actual as f64) > limit {
                return Gate0Outcome::Escalate {
                    next_tier: ModelTier::Standard,
                    rollback: wf.auto_rollback_on_light_escalation,
                    reason: format!(
                        "diff bloat ({actual} lines > {:.0} max for expected {expected})",
                        limit
                    ),
                };
            }
        }
    }

    if input.checks_ready == Some(false) {
        let max_retries = contract.max_light_retries.unwrap_or(wf.max_light_retries);
        if input.light_retries_used < max_retries {
            return Gate0Outcome::RetryLight {
                reason: "required checks failed; retrying within light budget".to_string(),
            };
        }
        return Gate0Outcome::Escalate {
            next_tier: ModelTier::Standard,
            rollback: wf.auto_rollback_on_light_escalation,
            reason: "required checks failed after light retry budget".to_string(),
        };
    }

    Gate0Outcome::Passed
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewTierDecision {
    pub tier: ModelTier,
    pub reason: &'static str,
}

/// Server review router (`Section 4.1`): selects routine `@Reviewer:standard` vs.
/// critical/adversarial `@Reviewer:heavy`.
pub fn select_review_tier(
    wf: &WorkflowConfig,
    contract: Option<&SliceContract>,
    changed_files: &[String],
    diff_lines: usize,
    escalated: bool,
) -> ReviewTierDecision {
    if escalated {
        return ReviewTierDecision {
            tier: ModelTier::Heavy,
            reason: "slice-escalated",
        };
    }
    if contract.is_some_and(|c| c.risk == SliceRisk::High) {
        return ReviewTierDecision {
            tier: ModelTier::Heavy,
            reason: "high-risk-slice",
        };
    }
    if wf.critical_diff_lines > 0 && diff_lines > wf.critical_diff_lines {
        return ReviewTierDecision {
            tier: ModelTier::Heavy,
            reason: "critical-diff-lines",
        };
    }
    if wf.critical_diff_files > 0 && changed_files.len() > wf.critical_diff_files {
        return ReviewTierDecision {
            tier: ModelTier::Heavy,
            reason: "critical-diff-files",
        };
    }
    if changed_files
        .iter()
        .any(|f| wf.critical_paths.iter().any(|pat| glob_match(pat, f)))
    {
        return ReviewTierDecision {
            tier: ModelTier::Heavy,
            reason: "critical-path-touched",
        };
    }
    ReviewTierDecision {
        tier: ModelTier::Standard,
        reason: "routine-review",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewRejectionAction {
    Approved,
    /// Taste/simplification rejection when checks are already green: polish on `@Coder:standard`
    /// keeping the passing diff (never rollback, never retry on `Light`).
    PolishOnStandardNoRollback,
    FixOnTier(ModelTier),
}

/// Routes a `@Reviewer` verdict: taste rejections on green checks escalate directly to
/// `@Coder:standard` without rolling back the passing diff.
pub fn route_review_rejection(verdict: &Verdict, checks_green: bool) -> ReviewRejectionAction {
    if verdict.verdict.is_passing() {
        return ReviewRejectionAction::Approved;
    }
    let has_critical = verdict
        .findings
        .iter()
        .any(|f| matches!(f.severity.to_ascii_lowercase().as_str(), "critical" | "blocker" | "security"));
    if checks_green && !has_critical {
        let is_taste_only = verdict.findings.iter().all(|f| {
            let msg = f.message.to_ascii_lowercase();
            let sev = f.severity.to_ascii_lowercase();
            sev == "minor"
                || sev == "nit"
                || sev == "suggestion"
                || msg.contains("simplify")
                || msg.contains("idiom")
                || msg.contains("taste")
                || msg.contains("bloat")
                || msg.contains("abstraction")
        });
        if is_taste_only {
            return ReviewRejectionAction::PolishOnStandardNoRollback;
        }
    }
    if has_critical {
        ReviewRejectionAction::FixOnTier(ModelTier::Heavy)
    } else {
        ReviewRejectionAction::FixOnTier(ModelTier::Standard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use args0_core::interaction::EscalationCategory;
    use args0_core::models::{ReviewFinding, VerdictKind};

    fn sample_contract() -> SliceContract {
        SliceContract {
            slice_id: "S1".into(),
            goal: "Add helper".into(),
            slice_kind: SliceKind::Mechanical,
            risk: SliceRisk::Low,
            allowed_files: vec!["crates/args0-core/src/config.rs".into()],
            symbols_and_invariants: vec![],
            exemplars: vec![],
            expected_diff_lines: Some(40),
            acceptance_checks: vec!["cargo-test".into()],
            formal_invariants: vec![],
            test_first_notes: None,
            max_light_retries: None,
        }
    }

    #[test]
    fn triage_routes_craft_tricky_critical_and_missing_checks() {
        let mut wf = WorkflowConfig::default();
        wf.critical_paths = vec!["crates/args0-server/src/auth.rs".into()];

        let mech = sample_contract();
        assert_eq!(triage_slice_tier(&mech, &wf, true).tier, ModelTier::Light);
        assert_eq!(triage_slice_tier(&mech, &wf, false).tier, ModelTier::Standard);

        let mut craft = sample_contract();
        craft.slice_kind = SliceKind::Craft;
        assert_eq!(triage_slice_tier(&craft, &wf, true).tier, ModelTier::Standard);

        let mut tricky = sample_contract();
        tricky.slice_kind = SliceKind::Tricky;
        assert_eq!(triage_slice_tier(&tricky, &wf, true).tier, ModelTier::Heavy);

        let mut crit = sample_contract();
        crit.allowed_files = vec!["crates/args0-server/src/auth.rs".into()];
        assert_eq!(triage_slice_tier(&crit, &wf, true).tier, ModelTier::Heavy);
    }

    #[test]
    fn gate0_enforces_fence_bloat_test_weakening_retries_and_escalation() {
        let wf = WorkflowConfig::default();
        let contract = sample_contract();
        let in_scope = vec!["crates/args0-core/src/config.rs".to_string()];

        // 1. Out-of-scope file fence violation -> Escalate + rollback
        let bad_files = vec!["crates/args0-server/src/api.rs".to_string()];
        let out = evaluate_gate0(&Gate0Input {
            workflow: &wf,
            contract: &contract,
            changed_files: &bad_files,
            diff_additions: 10,
            diff_deletions: 2,
            diff_patch: None,
            checks_ready: Some(true),
            light_retries_used: 0,
            escalation_request: None,
        });
        assert!(matches!(
            out,
            Gate0Outcome::Escalate {
                next_tier: ModelTier::Standard,
                rollback: true,
                ..
            }
        ));

        // 2. Diff bloat (> 40 * 2.5 = 100) -> Escalate + rollback
        let bloat = evaluate_gate0(&Gate0Input {
            workflow: &wf,
            contract: &contract,
            changed_files: &in_scope,
            diff_additions: 90,
            diff_deletions: 20,
            diff_patch: None,
            checks_ready: Some(true),
            light_retries_used: 0,
            escalation_request: None,
        });
        assert!(matches!(bloat, Gate0Outcome::Escalate { rollback: true, .. }));

        // 3. Test-weakening -> Escalate + rollback
        let weak = evaluate_gate0(&Gate0Input {
            workflow: &wf,
            contract: &contract,
            changed_files: &in_scope,
            diff_additions: 1,
            diff_deletions: 0,
            diff_patch: Some("+#[ignore]\nfn flaky() {}"),
            checks_ready: Some(true),
            light_retries_used: 0,
            escalation_request: None,
        });
        assert!(matches!(weak, Gate0Outcome::Escalate { rollback: true, .. }));

        // 4. Failed check within retry budget -> RetryLight, then Escalate
        let retry = evaluate_gate0(&Gate0Input {
            workflow: &wf,
            contract: &contract,
            changed_files: &in_scope,
            diff_additions: 10,
            diff_deletions: 2,
            diff_patch: None,
            checks_ready: Some(false),
            light_retries_used: 0,
            escalation_request: None,
        });
        assert!(matches!(retry, Gate0Outcome::RetryLight { .. }));
        let exhausted = evaluate_gate0(&Gate0Input {
            workflow: &wf,
            contract: &contract,
            changed_files: &in_scope,
            diff_additions: 10,
            diff_deletions: 2,
            diff_patch: None,
            checks_ready: Some(false),
            light_retries_used: 1,
            escalation_request: None,
        });
        assert!(matches!(exhausted, Gate0Outcome::Escalate { rollback: true, .. }));

        // 5. Worker request_escalation -> immediate Escalate
        let esc = EscalationRequest {
            reason: "spec mismatch".into(),
            category: EscalationCategory::SpecContradiction,
            suggested_tier: ModelTier::Heavy,
            revert_worktree: true,
        };
        let bailed = evaluate_gate0(&Gate0Input {
            workflow: &wf,
            contract: &contract,
            changed_files: &in_scope,
            diff_additions: 5,
            diff_deletions: 0,
            diff_patch: None,
            checks_ready: None,
            light_retries_used: 0,
            escalation_request: Some(&esc),
        });
        assert!(matches!(
            bailed,
            Gate0Outcome::Escalate {
                next_tier: ModelTier::Heavy,
                rollback: true,
                ..
            }
        ));
    }

    #[test]
    fn review_router_handles_routine_critical_and_taste_rejections() {
        let mut wf = WorkflowConfig::default();
        wf.critical_paths = vec!["**/migrations/**".into()];
        let c = sample_contract();

        assert_eq!(
            select_review_tier(&wf, Some(&c), &["crates/args0-core/src/config.rs".into()], 40, false).tier,
            ModelTier::Standard
        );
        assert_eq!(
            select_review_tier(&wf, Some(&c), &["crates/args0-store/migrations/01.sql".into()], 20, false).tier,
            ModelTier::Heavy
        );
        assert_eq!(
            select_review_tier(&wf, Some(&c), &["a.rs".into()], 350, false).tier,
            ModelTier::Heavy
        );
        assert_eq!(
            select_review_tier(&wf, Some(&c), &["a.rs".into()], 10, true).tier,
            ModelTier::Heavy
        );

        let taste_verdict = Verdict {
            verdict: VerdictKind::RequestChanges,
            schema: None,
            null_test: String::new(),
            null_result: String::new(),
            evidence: String::new(),
            reasoning: String::new(),
            summary: "Simplify helper".into(),
            checks_run: vec![],
            findings: vec![ReviewFinding {
                severity: "nit".into(),
                file: None,
                line: None,
                message: "Can simplify this abstraction".into(),
            }],
            risks: String::new(),
        };
        assert_eq!(
            route_review_rejection(&taste_verdict, true),
            ReviewRejectionAction::PolishOnStandardNoRollback
        );
    }
}
