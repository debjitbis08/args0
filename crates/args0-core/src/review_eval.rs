//! Paired review evaluation (P1). Scores only adjudicated fixture labels or
//! explicit human dispositions; a path mention never counts as a confirmed defect.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::models::ReviewStrategy;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedDefect {
    pub id: String,
    pub category: String,
    pub difficulty: String,
}

/// One reviewer's adjudicated outcome on a task and tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewerDisposition {
    pub reviewer: String,
    pub strategy: ReviewStrategy,
    /// Defect IDs confirmed by adjudication.
    pub confirmed: BTreeSet<String>,
    /// Findings adjudicated as not defects.
    pub false_positives: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewerScore {
    pub reviewer: String,
    pub strategy: ReviewStrategy,
    pub confirmed: usize,
    /// Expected defects only this reviewer found (marginal discoveries).
    pub unique: Vec<String>,
    pub false_positives: usize,
    /// Confirmed findings outside the answer key; reported, never scored as recall.
    pub unlabeled_confirmed: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CategoryMisses {
    pub expected: usize,
    pub joint_missed: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairedReviewMetrics {
    pub expected: usize,
    pub union_found: usize,
    pub joint_misses: Vec<String>,
    pub reviewers: Vec<ReviewerScore>,
    /// Keyed by `category/difficulty` so comparisons stay within comparable defects.
    pub by_category: BTreeMap<String, CategoryMisses>,
}

/// `None` when no reviews were adjudicated (unknown, not a miss).
pub fn paired_review_metrics(
    expected: &[ExpectedDefect],
    reviews: &[ReviewerDisposition],
) -> Option<PairedReviewMetrics> {
    if reviews.is_empty() {
        return None;
    }
    let keyed: BTreeSet<&str> = expected.iter().map(|d| d.id.as_str()).collect();
    let found_by = |id: &str| reviews.iter().filter(|r| r.confirmed.contains(id)).count();
    let joint_misses: Vec<String> = expected
        .iter()
        .filter(|d| found_by(&d.id) == 0)
        .map(|d| d.id.clone())
        .collect();
    let mut by_category = BTreeMap::<String, CategoryMisses>::new();
    for defect in expected {
        let row = by_category
            .entry(format!("{}/{}", defect.category, defect.difficulty))
            .or_default();
        row.expected += 1;
        row.joint_missed += usize::from(found_by(&defect.id) == 0);
    }
    let reviewers = reviews
        .iter()
        .map(|review| ReviewerScore {
            reviewer: review.reviewer.clone(),
            strategy: review.strategy,
            confirmed: review
                .confirmed
                .iter()
                .filter(|id| keyed.contains(id.as_str()))
                .count(),
            unique: review
                .confirmed
                .iter()
                .filter(|id| keyed.contains(id.as_str()) && found_by(id) == 1)
                .cloned()
                .collect(),
            false_positives: review.false_positives,
            unlabeled_confirmed: review
                .confirmed
                .iter()
                .filter(|id| !keyed.contains(id.as_str()))
                .count(),
        })
        .collect();
    Some(PairedReviewMetrics {
        expected: expected.len(),
        union_found: expected.len() - joint_misses.len(),
        joint_misses,
        reviewers,
        by_category,
    })
}

/// Jaccard overlap of observed unchanged reads, excluding mandatory evidence
/// (e.g. the changed files every reviewer must open). `None` when unknown.
pub fn read_overlap(
    a: Option<&BTreeSet<String>>,
    b: Option<&BTreeSet<String>>,
    mandatory: &BTreeSet<String>,
) -> Option<f32> {
    let a: BTreeSet<_> = a?.difference(mandatory).collect();
    let b: BTreeSet<_> = b?.difference(mandatory).collect();
    let union = a.union(&b).count();
    (union > 0).then(|| a.intersection(&b).count() as f32 / union as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defect(id: &str, category: &str) -> ExpectedDefect {
        ExpectedDefect {
            id: id.into(),
            category: category.into(),
            difficulty: "medium".into(),
        }
    }

    fn review(
        name: &str,
        strategy: ReviewStrategy,
        ids: &[&str],
        fp: usize,
    ) -> ReviewerDisposition {
        ReviewerDisposition {
            reviewer: name.into(),
            strategy,
            confirmed: ids.iter().map(|s| (*s).to_owned()).collect(),
            false_positives: fp,
        }
    }

    #[test]
    fn paired_metrics_count_unique_joint_misses_and_categories() {
        let expected = [
            defect("A", "serialization"),
            defect("B", "deleted-api"),
            defect("C", "serialization"),
        ];
        let reviews = [
            review("r1", ReviewStrategy::Correctness, &["A", "B"], 1),
            review("r2", ReviewStrategy::Impact, &["A", "X"], 0),
        ];
        let m = paired_review_metrics(&expected, &reviews).unwrap();
        assert_eq!((m.expected, m.union_found), (3, 2));
        assert_eq!(m.joint_misses, ["C"]);
        assert_eq!(m.reviewers[0].unique, ["B"]);
        assert!(m.reviewers[1].unique.is_empty());
        assert_eq!(m.reviewers[1].confirmed, 1);
        assert_eq!(m.reviewers[1].unlabeled_confirmed, 1);
        assert_eq!(m.reviewers[0].false_positives, 1);
        assert_eq!(
            m.by_category["serialization/medium"],
            CategoryMisses {
                expected: 2,
                joint_missed: 1
            }
        );
        assert_eq!(
            m.by_category["deleted-api/medium"],
            CategoryMisses {
                expected: 1,
                joint_missed: 0
            }
        );
    }

    #[test]
    fn clean_controls_and_missing_data_are_explicit() {
        let clean =
            paired_review_metrics(&[], &[review("r1", ReviewStrategy::Current, &[], 2)]).unwrap();
        assert_eq!(
            (
                clean.expected,
                clean.union_found,
                clean.reviewers[0].false_positives
            ),
            (0, 0, 2)
        );
        assert!(paired_review_metrics(&[defect("A", "x")], &[]).is_none());

        let set = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect::<BTreeSet<_>>();
        let mandatory = set(&["changed.rs"]);
        assert_eq!(read_overlap(None, Some(&set(&["a"])), &mandatory), None);
        assert_eq!(
            read_overlap(
                Some(&set(&["changed.rs"])),
                Some(&set(&["changed.rs"])),
                &mandatory
            ),
            None
        );
        let overlap = read_overlap(
            Some(&set(&["a", "b", "changed.rs"])),
            Some(&set(&["b", "c"])),
            &mandatory,
        );
        assert_eq!(overlap, Some(1.0 / 3.0));
    }
}
