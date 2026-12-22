use crate::state::WarmBindingInfo;
use args0_acp::client::{ProviderQuota, QuotaMeter, QuotaPool};
use args0_core::config::SessionOptimizerConfig;
use args0_core::models::{
    AcpProvider, CrossFamilyReviewPolicy, ModelTier, QuotaRoutingMode, Role, RoleClass,
    RoleModelBinding, RoleRoutingPolicy, SessionMode,
};
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum QuotaHealthState {
    Healthy,
    Pressured,
    /// Primary plan pool is exhausted, but an available sibling credit/extra-usage pool
    /// allows the binding to continue as a lower-priority overflow fallback.
    Overflow,
    Exhausted,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct BindingQuotaHealth {
    pub state: QuotaHealthState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overflow_pool_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pacing_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiring_surplus_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    pub stale: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SelectionReason {
    ExplicitBinding,
    WarmSessionAffinity,
    ThreadBindingAffinity,
    RequestedTier,
    DefaultPriority,
    QuotaHeadroom,
    QuotaFailover,
    CrossFamilyReview,
    TierFallback,
}

impl SelectionReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ExplicitBinding => "explicit-binding",
            Self::WarmSessionAffinity => "warm-session-affinity",
            Self::ThreadBindingAffinity => "thread-binding-affinity",
            Self::RequestedTier => "requested-tier",
            Self::DefaultPriority => "default-priority",
            Self::QuotaHeadroom => "quota-headroom",
            Self::QuotaFailover => "quota-failover",
            Self::CrossFamilyReview => "cross-family-review",
            Self::TierFallback => "tier-fallback",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RouteRequest {
    pub explicit_binding_id: Option<String>,
    pub requested_tier: Option<ModelTier>,
    pub effective_mode: SessionMode,
    pub allow_failover_on_explicit: bool,
    pub slice_id: Option<String>,
    pub is_new_slice: bool,
    pub warm_bindings: Vec<WarmBindingInfo>,
    pub thread_binding_ids: Vec<String>,
    pub author_families: Vec<String>,
    /// Active transient rate-limit cooldowns keyed by lowercase `binding.id` -> `expires_at_ms`.
    pub cooled_down_bindings: HashMap<String, i64>,
    /// Bindings explicitly excluded from this route resolution (e.g. a binding that just
    /// failed with a zero-progress rate-limit error during auto-failover).
    pub exclude_binding_ids: Vec<String>,
    pub now_ms: i64,
    /// Tier that must not be selected (set for peer-guarded worker delegations so tier
    /// fallback or affinity can't land on the delegating caller's own tier).
    pub excluded_tier: Option<ModelTier>,
}

pub fn collect_thread_binding_ids(
    warm_bindings: &[WarmBindingInfo],
    saved_sessions: &[args0_store::db::SavedAgentSession],
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for wb in warm_bindings {
        let bid = wb.binding_id.trim();
        if !bid.is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(bid)) {
            out.push(bid.to_string());
        }
    }
    for saved in saved_sessions {
        let bid = saved.binding_id.trim();
        if !bid.is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(bid)) {
            out.push(bid.to_string());
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct RouteCandidate {
    pub binding: RoleModelBinding,
    pub config_index: usize,
    pub effective_family: String,
    pub quota_health: BindingQuotaHealth,
    #[allow(dead_code)]
    pub warm: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateTelemetry {
    pub binding_id: String,
    pub tier: ModelTier,
    pub family: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pacing_ratio: Option<f64>,
    pub warm: bool,
    pub eligible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutingDecisionLog {
    pub decision_id: String,
    pub role: String,
    pub chosen_binding_id: String,
    pub selection_reason: SelectionReason,
    pub propensity: f64,
    pub candidates: Vec<CandidateTelemetry>,
}

#[derive(Debug, Clone)]
pub struct ResolvedBinding {
    pub binding: RoleModelBinding,
    pub effective_family: String,
    #[allow(dead_code)]
    pub quota_health: BindingQuotaHealth,
    pub selection_reason: SelectionReason,
    pub warnings: Vec<String>,
    #[allow(dead_code)]
    pub refresh_quota_providers: Vec<String>,
    pub decision_log: RoutingDecisionLog,
}

/// Pluggable ranking seam over already-filtered eligible candidates (`Section 7.1`).
/// Returns indices into `candidates` paired with selection propensities, ordered best-first.
pub trait RouteScorer {
    fn score_candidates(
        &self,
        policy: &RoleRoutingPolicy,
        candidates: &[RouteCandidate],
    ) -> Vec<(usize, f64)>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct DeterministicScorer;

impl RouteScorer for DeterministicScorer {
    fn score_candidates(
        &self,
        policy: &RoleRoutingPolicy,
        candidates: &[RouteCandidate],
    ) -> Vec<(usize, f64)> {
        let mut indices: Vec<usize> = (0..candidates.len()).collect();
        indices.sort_by_key(|&idx| {
            let c = &candidates[idx];
            let headroom_bucket_10pct = c
                .quota_health
                .used_percent
                .map(|u| (u.clamp(0.0, 100.0) / 10.0).floor() as i32)
                .unwrap_or(5);
            let pacing_bucket = c
                .quota_health
                .pacing_ratio
                .map(|p| (p.clamp(0.0, 10.0) / 0.25).floor() as i32)
                .unwrap_or(4);
            let is_overflow = c.quota_health.state == QuotaHealthState::Overflow;
            let base_pressured = c.quota_health.state == QuotaHealthState::Pressured;
            let pressured = match policy.quota_mode {
                QuotaRoutingMode::PriorityThenHeadroom | QuotaRoutingMode::BalancedPacing => {
                    base_pressured
                        || c.quota_health
                            .pacing_ratio
                            .is_some_and(|p| p < 0.75)
                }
                _ => base_pressured,
            };
            let expiring_bucket = if !pressured {
                c.quota_health
                    .expiring_surplus_ratio
                    .map(|p| (p.clamp(0.0, 10.0) / 0.25).floor() as i32)
            } else {
                None
            };
            match policy.quota_mode {
                QuotaRoutingMode::PriorityThenHeadroom => (
                    is_overflow,
                    pressured,
                    false,
                    if pressured { headroom_bucket_10pct } else { 0 },
                    0i32,
                    c.binding.priority,
                    c.config_index,
                ),
                QuotaRoutingMode::PacingAware => (
                    is_overflow,
                    pressured,
                    false,
                    -pacing_bucket,
                    headroom_bucket_10pct,
                    c.binding.priority,
                    c.config_index,
                ),
                QuotaRoutingMode::BalancedPacing => (
                    is_overflow,
                    pressured,
                    expiring_bucket.is_none(),
                    expiring_bucket.map_or(0i32, |b| -b),
                    headroom_bucket_10pct,
                    c.binding.priority,
                    c.config_index,
                ),
                QuotaRoutingMode::PreferHeadroom => (
                    is_overflow,
                    pressured,
                    false,
                    headroom_bucket_10pct,
                    0i32,
                    c.binding.priority,
                    c.config_index,
                ),
                QuotaRoutingMode::StrictPriority => (
                    is_overflow,
                    pressured,
                    false,
                    0i32,
                    0i32,
                    c.binding.priority,
                    c.config_index,
                ),
                QuotaRoutingMode::IgnoreQuota => (
                    false,
                    false,
                    false,
                    0i32,
                    0i32,
                    c.binding.priority,
                    c.config_index,
                ),
            }
        });
        indices.into_iter().map(|i| (i, 1.0)).collect()
    }
}

fn slugify_label(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_dash = false;
    for ch in s.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn window_sort_rank(window: Option<&str>) -> usize {
    match window.map(str::trim).unwrap_or("") {
        "PT5H" => 0,
        "P1D" => 1,
        "P7D" => 2,
        "P1M" => 3,
        _ => 4,
    }
}

fn window_duration_ms(window: Option<&str>) -> Option<i64> {
    match window.map(str::trim) {
        Some("PT5H") => Some(18_000_000),
        Some("P1D") => Some(86_400_000),
        Some("P7D") => Some(604_800_000),
        Some("P1M") => Some(2_592_000_000),
        _ => None,
    }
}

fn meter_used_percent(m: &QuotaMeter) -> Option<f64> {
    if let Some(u) = m.used_percent {
        return Some(u.clamp(0.0, 100.0));
    }
    if let (Some(used), Some(limit)) = (m.used, m.limit) {
        if limit > 0.0 {
            return Some(((used / limit) * 100.0).clamp(0.0, 100.0));
        }
    }
    if let (Some(rem), Some(limit)) = (m.remaining, m.limit) {
        if limit > 0.0 {
            return Some((((limit - rem) / limit) * 100.0).clamp(0.0, 100.0));
        }
    }
    None
}

fn match_quota_pool<'a>(
    binding: &RoleModelBinding,
    effective_family: &str,
    pools: &'a [QuotaPool],
) -> (Option<&'a QuotaPool>, Option<String>) {
    if let Some(needle) = binding
        .quota_pool
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let needle_slug = slugify_label(needle);
        let found = pools
            .iter()
            .find(|p| p.pool_id.eq_ignore_ascii_case(needle))
            .or_else(|| {
                pools.iter().find(|p| {
                    p.label
                        .as_deref()
                        .is_some_and(|l| slugify_label(l) == needle_slug)
                })
            });
        if let Some(pool) = found {
            return (Some(pool), None);
        }
        let available_list = pools
            .iter()
            .map(|p| p.pool_id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return (
            None,
            Some(format!(
                "Binding `{}` references unknown quota pool `{}` (available: {}); treating quota health as unknown",
                binding.id, needle, available_list
            )),
        );
    }
    if pools.len() == 1 {
        return (Some(&pools[0]), None);
    }
    let mut tokens: Vec<String> = Vec::new();
    if let Some(ref m) = binding.model {
        for part in m
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|s| s.len() >= 3)
        {
            tokens.push(part.to_ascii_lowercase());
        }
    }
    if !effective_family.is_empty() {
        tokens.push(effective_family.to_ascii_lowercase());
        if effective_family.eq_ignore_ascii_case("openai") {
            tokens.push("gpt".to_string());
        }
    }
    let pool_tokens = |p: &QuotaPool| -> Vec<String> {
        let mut out = Vec::new();
        for part in p
            .pool_id
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|s| !s.is_empty())
        {
            out.push(part.to_ascii_lowercase());
        }
        if let Some(ref lbl) = p.label {
            for part in lbl
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|s| !s.is_empty())
            {
                out.push(part.to_ascii_lowercase());
            }
        }
        out
    };
    let exact_matches: Vec<&QuotaPool> = pools
        .iter()
        .filter(|p| {
            let p_words = pool_tokens(p);
            tokens.iter().any(|t| p_words.iter().any(|w| w == t))
        })
        .collect();
    let matches: Vec<&QuotaPool> = if !exact_matches.is_empty() {
        exact_matches
    } else {
        pools
            .iter()
            .filter(|p| {
                let pid = p.pool_id.to_ascii_lowercase();
                let lbl = p
                    .label
                    .as_deref()
                    .map(|l| l.to_ascii_lowercase())
                    .unwrap_or_default();
                tokens.iter().any(|t| pid.contains(t) || lbl.contains(t))
            })
            .collect()
    };
    if matches.len() == 1 {
        return (Some(matches[0]), None);
    }
    if matches.is_empty() {
        let default_match = match &binding.provider {
            AcpProvider::ClaudeCode => pools.iter().find(|p| {
                p.pool_id.eq_ignore_ascii_case("plan")
                    || p.label
                        .as_deref()
                        .is_some_and(|l| slugify_label(l) == "plan-usage")
            }),
            AcpProvider::Codex => pools.iter().find(|p| p.pool_id.eq_ignore_ascii_case("codex")),
            AcpProvider::Custom(name) => {
                let target = name.trim();
                (!target.is_empty())
                    .then(|| pools.iter().find(|p| p.pool_id.eq_ignore_ascii_case(target)))
                    .flatten()
            }
            AcpProvider::Agy => None,
        };
        if let Some(pool) = default_match {
            return (Some(pool), None);
        }
    }
    (
        None,
        Some(format!(
            "Binding `{}` has ambiguous quota pool across {} provider pools; treating quota health as unknown",
            binding.id,
            pools.len()
        )),
    )
}

fn is_overflow_credit_pool(pool: &QuotaPool) -> bool {
    let pid = slugify_label(&pool.pool_id);
    if matches!(
        pid.as_str(),
        "extra-usage" | "credits" | "credit" | "overage" | "payg"
    ) {
        return true;
    }
    pool.label.as_deref().is_some_and(|l| {
        matches!(
            slugify_label(l).as_str(),
            "extra-usage" | "credits" | "credit" | "overage" | "payg"
        )
    })
}

fn overflow_pool_is_available(pool: &QuotaPool, policy: &RoleRoutingPolicy) -> bool {
    if pool.state.as_deref().is_some_and(|s| {
        s.eq_ignore_ascii_case("exhausted")
            || s.eq_ignore_ascii_case("unavailable")
            || s.eq_ignore_ascii_case("disabled")
    }) {
        return false;
    }
    if pool.meters.is_empty() {
        return pool
            .state
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("available"));
    }
    for m in &pool.meters {
        if m.status
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("exceeded"))
        {
            return false;
        }
        if meter_used_percent(m).is_some_and(|u| u >= policy.hard_block_percent) {
            return false;
        }
        if m.remaining.is_some_and(|rem| !rem.is_finite() || rem <= 0.0) {
            return false;
        }
    }
    true
}

fn find_available_overflow_pool<'a>(
    primary_pool_id: &str,
    pools: &'a [QuotaPool],
    policy: &RoleRoutingPolicy,
) -> Option<&'a QuotaPool> {
    pools.iter().find(|p| {
        !p.pool_id.eq_ignore_ascii_case(primary_pool_id)
            && is_overflow_credit_pool(p)
            && overflow_pool_is_available(p, policy)
    })
}

pub fn evaluate_binding_quota_health(
    binding: &RoleModelBinding,
    effective_family: &str,
    policy: &RoleRoutingPolicy,
    provider_quotas: &HashMap<String, ProviderQuota>,
    now_ms: i64,
) -> (BindingQuotaHealth, Option<String>) {
    let Some(pq) = provider_quotas.get(binding.provider.as_str()) else {
        return (BindingQuotaHealth::default(), None);
    };
    if !pq.supported || !pq.fetched || pq.pools.is_empty() {
        return (BindingQuotaHealth::default(), None);
    }

    let mut stale = pq
        .updated_at_ms
        .is_some_and(|ts| now_ms.saturating_sub(ts) > (policy.quota_stale_secs as i64) * 1000);

    let (pool_opt, pool_warn) = match_quota_pool(binding, effective_family, &pq.pools);
    let Some(pool) = pool_opt else {
        return (
            BindingQuotaHealth {
                stale,
                ..Default::default()
            },
            pool_warn,
        );
    };

    let mut exceeded_meters: Vec<(&QuotaMeter, Option<i64>)> = Vec::new();
    let mut any_warning = false;
    let mut max_used_pct: Option<f64> = None;
    let mut primary_rank = usize::MAX;
    let mut primary_used_pct: Option<f64> = None;
    let mut min_pacing: Option<f64> = None;
    let mut earliest_reset: Option<(i64, String)> = None;
    let max_known_window_ms: i64 = pool
        .meters
        .iter()
        .filter_map(|m| window_duration_ms(m.window.as_deref()))
        .max()
        .unwrap_or(0);
    let mut longest_window_min_ratio: Option<f64> = None;
    let mut longest_window_near_reset = false;

    for m in &pool.meters {
        let used_pct = meter_used_percent(m);
        if let Some(u) = used_pct {
            max_used_pct = Some(max_used_pct.map_or(u, |cur| cur.max(u)));
            let rank = window_sort_rank(m.window.as_deref());
            if rank < primary_rank {
                primary_rank = rank;
                primary_used_pct = Some(u);
            }
        }
        let reset_ms = m
            .resets_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.timestamp_millis());

        if let (Some(u), Some(w_ms), Some(r_ms)) = (
            used_pct,
            window_duration_ms(m.window.as_deref()),
            reset_ms,
        ) {
            if r_ms > now_ms && w_ms > 0 {
                let remaining_fraction = ((100.0 - u).clamp(0.0, 100.0)) / 100.0;
                let remaining_window_fraction =
                    ((r_ms - now_ms) as f64 / w_ms as f64).clamp(0.01, 1.0);
                let ratio = remaining_fraction / remaining_window_fraction;
                min_pacing = Some(min_pacing.map_or(ratio, |cur| cur.min(ratio)));
                if w_ms == max_known_window_ms {
                    longest_window_min_ratio =
                        Some(longest_window_min_ratio.map_or(ratio, |cur| cur.min(ratio)));
                    if remaining_window_fraction <= 0.25 {
                        longest_window_near_reset = true;
                    }
                }
            }
        }

        let is_exceeded = m
            .status
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("exceeded"))
            || used_pct.is_some_and(|u| u >= policy.hard_block_percent);
        if is_exceeded {
            exceeded_meters.push((m, reset_ms));
            if let (Some(r_ms), Some(ref r_str)) = (reset_ms, &m.resets_at) {
                if earliest_reset.as_ref().is_none_or(|(cur, _)| r_ms < *cur) {
                    earliest_reset = Some((r_ms, r_str.clone()));
                }
            }
        } else if m
            .status
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("warning"))
            || used_pct.is_some_and(|u| u >= policy.soft_warn_percent)
        {
            any_warning = true;
        }
    }

    let pool_exhausted = pool
        .state
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("exhausted"));

    // Reset-time guard: if every exceeded meter has a parseable `resets_at` strictly in the past,
    // downgrade stale Exhausted -> Unknown and trigger background refresh.
    let all_exceeded_expired = !exceeded_meters.is_empty()
        && exceeded_meters
            .iter()
            .all(|(_, r_ms)| r_ms.is_some_and(|ts| ts < now_ms));

    let effective_used = match (primary_used_pct, max_used_pct) {
        (Some(p), Some(mx)) => Some(p.max(mx)),
        (Some(p), None) => Some(p),
        (None, Some(mx)) => Some(mx),
        (None, None) => None,
    };

    let mut overflow_pool_id: Option<String> = None;
    let state = if all_exceeded_expired {
        stale = true;
        QuotaHealthState::Unknown
    } else if pool_exhausted || !exceeded_meters.is_empty() {
        if policy.allow_credit_overflow {
            if let Some(ov) = find_available_overflow_pool(&pool.pool_id, &pq.pools, policy) {
                overflow_pool_id = Some(ov.pool_id.clone());
                QuotaHealthState::Overflow
            } else {
                QuotaHealthState::Exhausted
            }
        } else {
            QuotaHealthState::Exhausted
        }
    } else if any_warning {
        QuotaHealthState::Pressured
    } else {
        QuotaHealthState::Healthy
    };

    let expiring_surplus_ratio = if state == QuotaHealthState::Healthy
        && longest_window_near_reset
        && min_pacing.is_none_or(|p| p >= 0.75)
    {
        longest_window_min_ratio.filter(|&r| r >= 2.0)
    } else {
        None
    };

    (
        BindingQuotaHealth {
            state,
            pool_id: Some(pool.pool_id.clone()),
            overflow_pool_id,
            used_percent: effective_used,
            pacing_ratio: min_pacing,
            expiring_surplus_ratio,
            resets_at: earliest_reset.map(|(_, s)| s),
            stale,
        },
        None,
    )
}

fn adjacent_tiers(tier: ModelTier) -> [ModelTier; 2] {
    match tier {
        ModelTier::Heavy => [ModelTier::Standard, ModelTier::Light],
        ModelTier::Standard => [ModelTier::Heavy, ModelTier::Light],
        ModelTier::Light => [ModelTier::Standard, ModelTier::Heavy],
    }
}

fn push_refresh_provider(list: &mut Vec<String>, provider: &str) {
    if !list.iter().any(|p| p == provider) {
        list.push(provider.to_string());
    }
}

pub fn resolve_role_binding<F, S>(
    role: &Role,
    req: &RouteRequest,
    provider_available: F,
    provider_quotas: &HashMap<String, ProviderQuota>,
    session_cfg: &SessionOptimizerConfig,
    scorer: &S,
) -> Result<ResolvedBinding, String>
where
    F: Fn(&AcpProvider, Option<&str>) -> bool,
    S: RouteScorer,
{
    let bindings = role.effective_bindings();
    let policy = &role.routing;
    let mut warnings = Vec::new();
    let mut refresh_quota_providers = Vec::new();
    let decision_id = Uuid::new_v4().to_string();

    struct Evaluated {
        binding: RoleModelBinding,
        config_index: usize,
        family: String,
        available: bool,
        excluded: bool,
        cooldown_expires_at_ms: Option<i64>,
        health: BindingQuotaHealth,
        warm: bool,
        skip_reason: Option<String>,
    }

    let mut evaluated = Vec::with_capacity(bindings.len());
    for (idx, b) in bindings.into_iter().enumerate() {
        let family = b.effective_family();
        let available = b.enabled && provider_available(&b.provider, b.runner_node.as_deref());
        let excluded = req
            .exclude_binding_ids
            .iter()
            .any(|id| id.eq_ignore_ascii_case(&b.id));
        let cooldown_expires_at_ms = req
            .cooled_down_bindings
            .get(&b.id.to_ascii_lowercase())
            .copied()
            .filter(|&exp| exp > req.now_ms);
        let (health, warn) = if b.enabled && available {
            evaluate_binding_quota_health(&b, &family, policy, provider_quotas, req.now_ms)
        } else {
            (BindingQuotaHealth::default(), None)
        };
        if let Some(w) = warn {
            warnings.push(w);
        }
        if health.stale {
            push_refresh_provider(&mut refresh_quota_providers, b.provider.as_str());
        }
        let warm = req
            .warm_bindings
            .iter()
            .any(|wb| wb.binding_id.eq_ignore_ascii_case(&b.id));
        let skip_reason = if !b.enabled {
            Some("disabled".to_string())
        } else if !available {
            Some("provider-unavailable".to_string())
        } else if excluded {
            Some("excluded".to_string())
        } else if health.state == QuotaHealthState::Exhausted {
            Some("quota-exhausted".to_string())
        } else if cooldown_expires_at_ms.is_some() {
            Some("rate-limit-cooldown".to_string())
        } else if req.excluded_tier == Some(b.tier) {
            Some("peer-tier-excluded".to_string())
        } else {
            None
        };
        evaluated.push(Evaluated {
            binding: b,
            config_index: idx,
            family,
            available,
            excluded,
            cooldown_expires_at_ms,
            health,
            warm,
            skip_reason,
        });
    }

    let build_telemetry = |eligible_ids: Option<&[String]>| -> Vec<CandidateTelemetry> {
        evaluated
            .iter()
            .map(|e| {
                let in_eligible = eligible_ids
                    .is_none_or(|ids| ids.iter().any(|id| id.eq_ignore_ascii_case(&e.binding.id)));
                CandidateTelemetry {
                    binding_id: e.binding.id.clone(),
                    tier: e.binding.tier,
                    family: e.family.clone(),
                    used_percent: e.health.used_percent,
                    pacing_ratio: e.health.pacing_ratio,
                    warm: e.warm,
                    eligible: e.skip_reason.is_none() && in_eligible,
                    skip_reason: e.skip_reason.clone(),
                }
            })
            .collect()
    };

    let push_overflow_warning = |ev: &Evaluated, warnings: &mut Vec<String>| {
        if ev.health.state == QuotaHealthState::Overflow {
            let primary = ev.health.pool_id.as_deref().unwrap_or("plan");
            let overflow = ev.health.overflow_pool_id.as_deref().unwrap_or("credits");
            warnings.push(format!(
                "Binding `{}` primary quota pool `{primary}` is exhausted; continuing via overflow pool `{overflow}`",
                ev.binding.id
            ));
        }
    };

    // Step 1 — Explicit binding_id override.
    if let Some(ref explicit_id) = req.explicit_binding_id {
        let needle = explicit_id.trim();
        let Some(found) = evaluated
            .iter()
            .find(|e| e.binding.id.eq_ignore_ascii_case(needle))
        else {
            let valid: Vec<String> = evaluated.iter().map(|e| e.binding.id.clone()).collect();
            return Err(format!(
                "Unknown model binding `{needle}` for @{}. Available bindings: {}",
                role.name,
                valid.join(", ")
            ));
        };
        if !found.binding.enabled {
            return Err(format!(
                "Model binding `{}` on @{} is disabled",
                found.binding.id, role.name
            ));
        }
        if !found.available {
            return Err(format!(
                "Provider `{}` for @{} binding `{}` is unavailable",
                found.binding.provider.as_str(),
                role.name,
                found.binding.id
            ));
        }
        if found.health.state == QuotaHealthState::Exhausted && !req.allow_failover_on_explicit {
            let alts: Vec<String> = evaluated
                .iter()
                .filter(|e| {
                    e.skip_reason.is_none() && !e.binding.id.eq_ignore_ascii_case(&found.binding.id)
                })
                .map(|e| e.binding.id.clone())
                .collect();
            let pool = found
                .health
                .pool_id
                .as_deref()
                .unwrap_or("default");
            let resets = found
                .health
                .resets_at
                .as_deref()
                .unwrap_or("unknown reset time");
            let alt_hint = if alts.is_empty() {
                String::new()
            } else {
                format!(". Alternatives: {}", alts.join(", "))
            };
            return Err(format!(
                "Explicit binding `{}` on @{} is quota-exhausted (pool `{pool}`, resets at {resets}){alt_hint}",
                found.binding.id, role.name
            ));
        }
        let explicit_cooled = found.cooldown_expires_at_ms.is_some();
        if found.health.state != QuotaHealthState::Exhausted
            && (!explicit_cooled || !req.allow_failover_on_explicit)
        {
            if let Some(exp_ms) = found.cooldown_expires_at_ms {
                let rem_secs = (exp_ms - req.now_ms).max(1) / 1000;
                warnings.push(format!(
                    "Explicit binding `{}` is in transient rate-limit cooldown (~{rem_secs}s remaining)",
                    found.binding.id
                ));
            }
            push_overflow_warning(found, &mut warnings);
            let telemetry = build_telemetry(None);
            return Ok(ResolvedBinding {
                binding: found.binding.clone(),
                effective_family: found.family.clone(),
                quota_health: found.health.clone(),
                selection_reason: SelectionReason::ExplicitBinding,
                warnings,
                refresh_quota_providers,
                decision_log: RoutingDecisionLog {
                    decision_id,
                    role: role.name.clone(),
                    chosen_binding_id: found.binding.id.clone(),
                    selection_reason: SelectionReason::ExplicitBinding,
                    propensity: 1.0,
                    candidates: telemetry,
                },
            });
        }
        if found.health.state == QuotaHealthState::Exhausted {
            warnings.push(format!(
                "Explicit binding `{}` is exhausted; failing over to healthy peer",
                found.binding.id
            ));
        } else {
            warnings.push(format!(
                "Explicit binding `{}` is in transient rate-limit cooldown; failing over to healthy peer",
                found.binding.id
            ));
        }
    }

    let mut exhausted_warned: HashSet<String> = HashSet::new();

    // Affinity policy (deliberate asymmetry):
    // - Within the provider cache TTL (Step 2a) only exhaustion breaks warm affinity: the
    //   prompt cache is still warm, so moving off a merely Pressured binding re-prefills
    //   the whole context, which costs more quota than it saves.
    // - Past the TTL (Step 2b) the cache is cold anyway, so a Pressured thread binding also
    //   yields to a Healthy same-tier peer.
    let pressured_with_healthy_peer = |ev: &Evaluated| {
        ev.health.state == QuotaHealthState::Pressured
            && evaluated.iter().any(|peer| {
                !peer.binding.id.eq_ignore_ascii_case(&ev.binding.id)
                    && peer.skip_reason.is_none()
                    && peer.binding.tier == ev.binding.tier
                    && peer.health.state == QuotaHealthState::Healthy
            })
    };

    let overflow_with_non_overflow_peer = |ev: &Evaluated| {
        ev.health.state == QuotaHealthState::Overflow
            && evaluated.iter().any(|peer| {
                !peer.binding.id.eq_ignore_ascii_case(&ev.binding.id)
                    && peer.skip_reason.is_none()
                    && peer.binding.tier == ev.binding.tier
                    && peer.health.state != QuotaHealthState::Overflow
            })
    };

    // Step 2a — Warm-session affinity (Continue, within provider cache TTL).
    if req.effective_mode == SessionMode::Continue {
        for wb in &req.warm_bindings {
            let Some(ev) = evaluated
                .iter()
                .find(|e| e.binding.id.eq_ignore_ascii_case(&wb.binding_id))
            else {
                continue;
            };
            if !ev.binding.enabled
                || !ev.available
                || ev.excluded
                || req.excluded_tier == Some(ev.binding.tier)
            {
                continue;
            }
            if req.requested_tier.is_some_and(|t| ev.binding.tier != t) {
                continue;
            }
            if policy.slice_fresh_for_light && ev.binding.tier == ModelTier::Light {
                let same_slice = !req.is_new_slice
                    && req.slice_id.is_some()
                    && req.slice_id == wb.last_slice_id;
                if !same_slice {
                    continue;
                }
            }
            let ttl_ms = session_cfg.cache_ttl_ms(ev.binding.provider.as_str());
            let within_ttl = wb.last_turn_finished_at_ms > 0
                && req.now_ms.saturating_sub(wb.last_turn_finished_at_ms) <= ttl_ms;
            if !within_ttl {
                continue;
            }
            if ev.health.state == QuotaHealthState::Exhausted {
                exhausted_warned.insert(ev.binding.id.to_ascii_lowercase());
                warnings.push(format!(
                    "Warm session `{}` for @{} is quota-exhausted; failing over",
                    ev.binding.id, role.name
                ));
                continue;
            }
            if ev.cooldown_expires_at_ms.is_some() {
                warnings.push(format!(
                    "Warm session `{}` for @{} is in transient rate-limit cooldown; failing over",
                    ev.binding.id, role.name
                ));
                continue;
            }
            if overflow_with_non_overflow_peer(ev) {
                warnings.push(format!(
                    "Warm session `{}` for @{} is on credit overflow; failing over to non-overflow peer",
                    ev.binding.id, role.name
                ));
                continue;
            }
            push_overflow_warning(ev, &mut warnings);
            let telemetry = build_telemetry(None);
            return Ok(ResolvedBinding {
                binding: ev.binding.clone(),
                effective_family: ev.family.clone(),
                quota_health: ev.health.clone(),
                selection_reason: SelectionReason::WarmSessionAffinity,
                warnings,
                refresh_quota_providers,
                decision_log: RoutingDecisionLog {
                    decision_id,
                    role: role.name.clone(),
                    chosen_binding_id: ev.binding.id.clone(),
                    selection_reason: SelectionReason::WarmSessionAffinity,
                    propensity: 1.0,
                    candidates: telemetry,
                },
            });
        }

        // Step 2b — Thread binding affinity (Continue past cache TTL or after server restart).
        let target_tier = req.requested_tier.unwrap_or(policy.default_tier);
        for binding_id in &req.thread_binding_ids {
            let Some(ev) = evaluated
                .iter()
                .find(|e| e.binding.id.eq_ignore_ascii_case(binding_id))
            else {
                continue;
            };
            if !ev.binding.enabled || !ev.available || req.excluded_tier == Some(ev.binding.tier) {
                continue;
            }
            if ev.binding.tier != target_tier {
                continue;
            }
            if policy.slice_fresh_for_light && ev.binding.tier == ModelTier::Light {
                let last_slice_id = req
                    .warm_bindings
                    .iter()
                    .find(|wb| wb.binding_id.eq_ignore_ascii_case(&ev.binding.id))
                    .and_then(|wb| wb.last_slice_id.as_ref());
                let same_slice = !req.is_new_slice
                    && req.slice_id.is_some()
                    && req.slice_id.as_ref() == last_slice_id;
                if !same_slice {
                    continue;
                }
            }
            if ev.health.state == QuotaHealthState::Exhausted {
                if exhausted_warned.insert(ev.binding.id.to_ascii_lowercase()) {
                    warnings.push(format!(
                        "Thread binding `{}` for @{} is quota-exhausted; failing over",
                        ev.binding.id, role.name
                    ));
                }
                continue;
            }
            if pressured_with_healthy_peer(ev) || overflow_with_non_overflow_peer(ev) {
                continue;
            }
            push_overflow_warning(ev, &mut warnings);
            let telemetry = build_telemetry(None);
            return Ok(ResolvedBinding {
                binding: ev.binding.clone(),
                effective_family: ev.family.clone(),
                quota_health: ev.health.clone(),
                selection_reason: SelectionReason::ThreadBindingAffinity,
                warnings,
                refresh_quota_providers,
                decision_log: RoutingDecisionLog {
                    decision_id,
                    role: role.name.clone(),
                    chosen_binding_id: ev.binding.id.clone(),
                    selection_reason: SelectionReason::ThreadBindingAffinity,
                    propensity: 1.0,
                    candidates: telemetry,
                },
            });
        }
    }

    // Helper for Steps 3 & 4 on a specific tier (optionally including lower tiers under Heavy pressure).
    let select_from_tiers =
        |tiers: &[ModelTier], warnings: &mut Vec<String>| -> Result<Option<(usize, SelectionReason, f64)>, String> {
            let mut candidates: Vec<RouteCandidate> = evaluated
                .iter()
                .filter(|e| e.skip_reason.is_none() && tiers.contains(&e.binding.tier))
                .map(|e| RouteCandidate {
                    binding: e.binding.clone(),
                    config_index: e.config_index,
                    effective_family: e.family.clone(),
                    quota_health: e.health.clone(),
                    warm: e.warm,
                })
                .collect();

            if candidates.is_empty() {
                return Ok(None);
            }

            let mut cross_family_overrode = false;
            if role.role_class == RoleClass::Reviewer
                && policy.cross_family_review != CrossFamilyReviewPolicy::Disabled
                && !req.author_families.is_empty()
            {
                let top_priority_same_family = candidates
                    .iter()
                    .min_by_key(|c| (c.binding.priority, c.config_index))
                    .is_some_and(|c| {
                        req.author_families
                            .iter()
                            .any(|af| af.eq_ignore_ascii_case(&c.effective_family))
                    });
                let cross: Vec<RouteCandidate> = candidates
                    .iter()
                    .filter(|c| {
                        !req.author_families
                            .iter()
                            .any(|af| af.eq_ignore_ascii_case(&c.effective_family))
                    })
                    .cloned()
                    .collect();
                if !cross.is_empty() {
                    candidates = cross;
                    cross_family_overrode = top_priority_same_family;
                } else if policy.cross_family_review == CrossFamilyReviewPolicy::RequireDifferentFamily
                {
                    return Err(format!(
                        "No healthy cross-family @{} binding available (author families: {})",
                        role.name,
                        req.author_families.join(", ")
                    ));
                } else {
                    warnings.push(format!(
                        "No healthy cross-family @{} binding available for author families ({}); falling back to same-family reviewer",
                        role.name,
                        req.author_families.join(", ")
                    ));
                }
            }

            let ranked = scorer.score_candidates(policy, &candidates);
            let Some((best_cand_idx, propensity)) = ranked.into_iter().next() else {
                return Ok(None);
            };
            let chosen = &candidates[best_cand_idx];
            let chosen_eval_idx = evaluated
                .iter()
                .position(|e| e.config_index == chosen.config_index)
                .unwrap();

            // Determine selection reason.
            let any_exhausted_in_tiers = evaluated
                .iter()
                .any(|e| tiers.contains(&e.binding.tier) && e.health.state == QuotaHealthState::Exhausted);
            let any_cooled_in_tiers = evaluated
                .iter()
                .any(|e| tiers.contains(&e.binding.tier) && e.cooldown_expires_at_ms.is_some());
            let default_by_priority = candidates
                .iter()
                .min_by_key(|c| (c.binding.priority, c.config_index))
                .map(|c| c.config_index);
            let reason = if cross_family_overrode {
                SelectionReason::CrossFamilyReview
            } else if any_cooled_in_tiers
                || (any_exhausted_in_tiers
                    && default_by_priority.is_some_and(|dp| dp != chosen.config_index))
            {
                SelectionReason::QuotaFailover
            } else if default_by_priority.is_some_and(|dp| dp != chosen.config_index) {
                SelectionReason::QuotaHeadroom
            } else if req.requested_tier.is_some() {
                SelectionReason::RequestedTier
            } else {
                SelectionReason::DefaultPriority
            };

            Ok(Some((chosen_eval_idx, reason, propensity)))
        };

    // Step 3 & 4 — Target tier.
    let target_tier = req.requested_tier.unwrap_or(policy.default_tier);
    let mut primary_tiers = vec![target_tier];
    if req.requested_tier.is_none()
        && policy.allow_tier_downgrade_under_pressure
        && target_tier == ModelTier::Heavy
    {
        let heavy_evals: Vec<&Evaluated> = evaluated
            .iter()
            .filter(|e| e.skip_reason.is_none() && e.binding.tier == ModelTier::Heavy)
            .collect();
        if !heavy_evals.is_empty()
            && heavy_evals
                .iter()
                .all(|e| e.health.state == QuotaHealthState::Pressured)
        {
            primary_tiers.push(ModelTier::Standard);
            primary_tiers.push(ModelTier::Light);
            warnings.push(format!(
                "All Heavy bindings for @{} are pressured; considering Standard/Light peers",
                role.name
            ));
        }
    }

    if let Some((eval_idx, reason, propensity)) = select_from_tiers(&primary_tiers, &mut warnings)? {
        let ev = &evaluated[eval_idx];
        push_overflow_warning(ev, &mut warnings);
        let telemetry = build_telemetry(None);
        return Ok(ResolvedBinding {
            binding: ev.binding.clone(),
            effective_family: ev.family.clone(),
            quota_health: ev.health.clone(),
            selection_reason: reason,
            warnings,
            refresh_quota_providers,
            decision_log: RoutingDecisionLog {
                decision_id,
                role: role.name.clone(),
                chosen_binding_id: ev.binding.id.clone(),
                selection_reason: reason,
                propensity,
                candidates: telemetry,
            },
        });
    }

    // Step 5 — Adjacent-tier fallback.
    if policy.allow_tier_fallback_on_exhaustion {
        let had_exhausted = evaluated.iter().any(|e| {
            e.binding.tier == target_tier
                && (e.health.state == QuotaHealthState::Exhausted
                    || e.cooldown_expires_at_ms.is_some())
        });
        for fb_tier in adjacent_tiers(target_tier) {
            if let Some((eval_idx, _, propensity)) = select_from_tiers(&[fb_tier], &mut warnings)? {
                let ev = &evaluated[eval_idx];
                let reason = if had_exhausted {
                    SelectionReason::QuotaFailover
                } else {
                    SelectionReason::TierFallback
                };
                warnings.push(format!(
                    "No healthy `{}` binding for @{}; falling back to `{}` binding `{}`",
                    target_tier.as_str(),
                    role.name,
                    fb_tier.as_str(),
                    ev.binding.id
                ));
                push_overflow_warning(ev, &mut warnings);
                let telemetry = build_telemetry(None);
                return Ok(ResolvedBinding {
                    binding: ev.binding.clone(),
                    effective_family: ev.family.clone(),
                    quota_health: ev.health.clone(),
                    selection_reason: reason,
                    warnings,
                    refresh_quota_providers,
                    decision_log: RoutingDecisionLog {
                        decision_id,
                        role: role.name.clone(),
                        chosen_binding_id: ev.binding.id.clone(),
                        selection_reason: reason,
                        propensity,
                        candidates: telemetry,
                    },
                });
            }
        }
    }

    // Step 6 — Cooldown safety net: if every otherwise-healthy candidate across allowed tiers
    // is in transient rate-limit cooldown, pick the earliest-expiring non-excluded binding
    // instead of hard-failing the turn.
    let mut allowed_tiers = vec![target_tier];
    if policy.allow_tier_fallback_on_exhaustion {
        allowed_tiers.extend(adjacent_tiers(target_tier));
    }
    if let Some(ev) = evaluated
        .iter()
        .filter(|e| {
            e.binding.enabled
                && e.available
                && !e.excluded
                && e.health.state != QuotaHealthState::Exhausted
                && e.cooldown_expires_at_ms.is_some()
                && allowed_tiers.contains(&e.binding.tier)
        })
        .min_by_key(|e| {
            (
                e.cooldown_expires_at_ms.unwrap_or(i64::MAX),
                e.binding.tier != target_tier,
                e.binding.priority,
                e.config_index,
            )
        })
    {
        warnings.push(format!(
            "All eligible bindings for @{} are in transient rate-limit cooldown; retrying earliest-expiring binding `{}`",
            role.name, ev.binding.id
        ));
        let telemetry = build_telemetry(None);
        return Ok(ResolvedBinding {
            binding: ev.binding.clone(),
            effective_family: ev.family.clone(),
            quota_health: ev.health.clone(),
            selection_reason: SelectionReason::QuotaFailover,
            warnings,
            refresh_quota_providers,
            decision_log: RoutingDecisionLog {
                decision_id,
                role: role.name.clone(),
                chosen_binding_id: ev.binding.id.clone(),
                selection_reason: SelectionReason::QuotaFailover,
                propensity: 1.0,
                candidates: telemetry,
            },
        });
    }

    let details: Vec<String> = evaluated
        .iter()
        .map(|e| {
            let reason = e.skip_reason.as_deref().unwrap_or("filtered");
            if let Some(ref resets) = e.health.resets_at {
                format!("{} ({reason}, resets {resets})", e.binding.id)
            } else {
                format!("{} ({reason})", e.binding.id)
            }
        })
        .collect();
    Err(format!(
        "No eligible model binding available for @{}: {}",
        role.name,
        details.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use args0_core::models::{GitPolicy, RoleRoutingPolicy};
    use chrono::Utc;

    fn make_binding(
        id: &str,
        tier: ModelTier,
        provider: AcpProvider,
        model: &str,
        priority: i32,
    ) -> RoleModelBinding {
        RoleModelBinding {
            id: id.to_string(),
            provider,
            model: Some(model.to_string()),
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            tier,
            family: None,
            quota_pool: None,
            runner_node: None,
            priority,
            enabled: true,
            description: None,
        }
    }

    fn make_role(class: RoleClass, bindings: Vec<RoleModelBinding>, routing: RoleRoutingPolicy) -> Role {
        Role {
            name: if class == RoleClass::Reviewer {
                "Reviewer".into()
            } else {
                "Coder".into()
            },
            provider: AcpProvider::Agy,
            model: None,
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            role_class: class.clone(),
            default_mode: if class == RoleClass::Reviewer {
                SessionMode::Fresh
            } else {
                SessionMode::Continue
            },
            git_policy: if class == RoleClass::Reviewer {
                GitPolicy::Scratch
            } else {
                GitPolicy::ReviewGated
            },
            worktree_scope: None,
            default_lease: None,
            kernel_access: false,
            want_verdict: class == RoleClass::Reviewer,
            verdict_schema: None,
            can_record: false,
            can_search_records: false,
            can_delegate: false,
            auto_approve_permissions: None,
            runner_node: None,
            standing_discipline: String::new(),
            packs: Vec::new(),
            tool_isolation: None,
            models: bindings,
            routing,
            review_strategy: None,
        }
    }

    fn make_quota(provider: &str, pool_id: &str, used_pct: f64, window: Option<&str>, resets_at: Option<String>, state: Option<&str>, status: Option<&str>, updated_at_ms: i64) -> ProviderQuota {
        ProviderQuota {
            provider: provider.to_string(),
            display_name: provider.to_string(),
            available: true,
            supported: true,
            source: "acp".to_string(),
            loading: false,
            fetched: true,
            updated_at_ms: Some(updated_at_ms),
            error: None,
            pools: vec![QuotaPool {
                pool_id: pool_id.to_string(),
                label: Some(pool_id.to_string()),
                description: None,
                url: None,
                state: state.map(ToString::to_string),
                meters: vec![QuotaMeter {
                    meter_id: "m1".to_string(),
                    label: None,
                    used_percent: Some(used_pct),
                    used: None,
                    limit: None,
                    remaining: None,
                    unit: None,
                    window: window.map(ToString::to_string),
                    resets_at,
                    status: status.map(ToString::to_string),
                }],
            }],
        }
    }

    fn base_req(now_ms: i64) -> RouteRequest {
        RouteRequest {
            explicit_binding_id: None,
            requested_tier: None,
            effective_mode: SessionMode::Continue,
            allow_failover_on_explicit: false,
            slice_id: None,
            is_new_slice: false,
            warm_bindings: Vec::new(),
            thread_binding_ids: Vec::new(),
            author_families: Vec::new(),
            cooled_down_bindings: HashMap::new(),
            exclude_binding_ids: Vec::new(),
            now_ms,
            excluded_tier: None,
        }
    }

    #[test]
    fn explicit_override_selects_or_rejects_exhausted() {
        let now_ms = Utc::now().timestamp_millis();
        let role = make_role(
            RoleClass::Worker,
            vec![
                make_binding("hydrogen", ModelTier::Light, AcpProvider::Agy, "gemini-4-hydrogen", 0),
                make_binding("opus", ModelTier::Standard, AcpProvider::ClaudeCode, "opus", 0),
            ],
            RoleRoutingPolicy::default(),
        );
        let mut quotas = HashMap::new();
        quotas.insert(
            "claude-code".to_string(),
            make_quota("claude-code", "pro", 99.0, Some("PT5H"), Some("2099-01-01T00:00:00Z".into()), Some("exhausted"), Some("exceeded"), now_ms),
        );

        let mut req = base_req(now_ms);
        req.explicit_binding_id = Some("hydrogen".into());
        let res = resolve_role_binding(&role, &req, |_, _| true, &quotas, &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap();
        assert_eq!(res.binding.id, "hydrogen");
        assert_eq!(res.selection_reason, SelectionReason::ExplicitBinding);

        req.explicit_binding_id = Some("opus".into());
        let err = resolve_role_binding(&role, &req, |_, _| true, &quotas, &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap_err();
        assert!(err.contains("quota-exhausted"), "{err}");
        assert!(err.contains("hydrogen"), "{err}");

        req.explicit_binding_id = Some("missing".into());
        let err2 = resolve_role_binding(&role, &req, |_, _| true, &quotas, &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap_err();
        assert!(err2.contains("Unknown model binding"), "{err2}");
    }

    #[test]
    fn warm_session_affinity_beats_pressured_pool_until_ttl_expires() {
        let now_ms = 1_000_000_000i64;
        let role = make_role(
            RoleClass::Worker,
            vec![
                make_binding("opus", ModelTier::Standard, AcpProvider::ClaudeCode, "opus", 0),
                make_binding("neon", ModelTier::Standard, AcpProvider::Agy, "gemini-4-neon", 1),
            ],
            RoleRoutingPolicy::default(),
        );
        let mut quotas = HashMap::new();
        quotas.insert(
            "claude-code".to_string(),
            make_quota("claude-code", "default", 90.0, Some("PT5H"), None, None, Some("warning"), now_ms),
        );
        quotas.insert(
            "agy".to_string(),
            make_quota("agy", "default", 10.0, Some("PT5H"), None, None, None, now_ms),
        );

        let mut req = base_req(now_ms);
        req.warm_bindings = vec![WarmBindingInfo {
            binding_id: "opus".into(),
            provider: "claude-code".into(),
            last_used_at_ms: now_ms - 60_000,
            last_turn_finished_at_ms: now_ms - 60_000,
            last_input_tokens: 40_000,
            turn_count: 3,
            last_slice_id: None,
        }];

        // Within 300s TTL: keeps warm `opus` even though pressured (90% vs 10%).
        let res = resolve_role_binding(&role, &req, |_, _| true, &quotas, &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap();
        assert_eq!(res.binding.id, "opus");
        assert_eq!(res.selection_reason, SelectionReason::WarmSessionAffinity);

        // Past 300s TTL: cold, so PriorityThenHeadroom shifts away from pressured `opus` to healthy `neon`.
        req.warm_bindings[0].last_turn_finished_at_ms = now_ms - 400_000;
        let cold = resolve_role_binding(&role, &req, |_, _| true, &quotas, &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap();
        assert_eq!(cold.binding.id, "neon");
        assert_eq!(cold.selection_reason, SelectionReason::QuotaHeadroom);
    }

    #[test]
    fn stale_resets_at_recovers_exhausted_pool_and_requests_refresh() {
        let now_ms = DateTime::parse_from_rfc3339("2026-12-16T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let role = make_role(
            RoleClass::Worker,
            vec![make_binding("opus", ModelTier::Standard, AcpProvider::ClaudeCode, "opus", 0)],
            RoleRoutingPolicy::default(),
        );
        let mut quotas = HashMap::new();
        quotas.insert(
            "claude-code".to_string(),
            make_quota(
                "claude-code",
                "default",
                100.0,
                Some("PT5H"),
                Some("2026-12-16T11:00:00Z".into()),
                None,
                Some("exceeded"),
                now_ms - 60_000,
            ),
        );
        let res = resolve_role_binding(&role, &base_req(now_ms), |_, _| true, &quotas, &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap();
        assert_eq!(res.binding.id, "opus");
        assert_eq!(res.quota_health.state, QuotaHealthState::Unknown);
        assert!(res.refresh_quota_providers.contains(&"claude-code".to_string()));
    }

    #[test]
    fn pacing_aware_prefers_abundant_soon_to_reset_pool_over_scarce_7d_pool() {
        let now_ms = DateTime::parse_from_rfc3339("2026-12-16T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let mut policy = RoleRoutingPolicy::default();
        policy.quota_mode = QuotaRoutingMode::PacingAware;
        let role = make_role(
            RoleClass::Worker,
            vec![
                // Pool A (7-day window): 55% used (45% left) with ~95% of 7-day window remaining -> pacing ~ 0.47 (scarce)
                make_binding("opus", ModelTier::Standard, AcpProvider::ClaudeCode, "opus", 0),
                // Pool B (5-hour window): 80% used (20% left) with 5% of 5h window (15m) remaining -> pacing = 4.0 (abundant)
                make_binding("neon", ModelTier::Standard, AcpProvider::Agy, "gemini-4-neon", 1),
            ],
            policy,
        );
        let resets_7d = DateTime::from_timestamp_millis(now_ms + 574_560_000)
            .unwrap()
            .to_rfc3339();
        let resets_5h = DateTime::from_timestamp_millis(now_ms + 900_000)
            .unwrap()
            .to_rfc3339();
        let mut quotas = HashMap::new();
        quotas.insert(
            "claude-code".to_string(),
            make_quota("claude-code", "default", 55.0, Some("P7D"), Some(resets_7d), None, None, now_ms),
        );
        quotas.insert(
            "agy".to_string(),
            make_quota("agy", "default", 80.0, Some("PT5H"), Some(resets_5h), None, None, now_ms),
        );

        let res = resolve_role_binding(&role, &base_req(now_ms), |_, _| true, &quotas, &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap();
        assert_eq!(res.binding.id, "neon");
    }

    #[test]
    fn cross_family_review_prefers_or_requires_different_family() {
        let now_ms = 1_000_000_000i64;
        let bindings = vec![
            make_binding("opus", ModelTier::Standard, AcpProvider::ClaudeCode, "opus", 0),
            make_binding("neon", ModelTier::Standard, AcpProvider::Agy, "gemini-4-neon", 1),
        ];
        let mut req = base_req(now_ms);
        req.effective_mode = SessionMode::Fresh;
        req.author_families = vec!["claude".into()];

        let prefer_role = make_role(RoleClass::Reviewer, bindings.clone(), RoleRoutingPolicy::default());
        let res = resolve_role_binding(&prefer_role, &req, |_, _| true, &HashMap::new(), &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap();
        assert_eq!(res.binding.id, "neon");
        assert_eq!(res.selection_reason, SelectionReason::CrossFamilyReview);

        // When author used both claude and gemini, PreferDifferentFamily warns & falls back; RequireDifferentFamily fails closed.
        req.author_families = vec!["claude".into(), "gemini".into()];
        let fallback_res = resolve_role_binding(&prefer_role, &req, |_, _| true, &HashMap::new(), &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap();
        assert_eq!(fallback_res.binding.id, "opus");
        assert!(!fallback_res.warnings.is_empty());

        let mut req_policy = RoleRoutingPolicy::default();
        req_policy.cross_family_review = CrossFamilyReviewPolicy::RequireDifferentFamily;
        let require_role = make_role(RoleClass::Reviewer, bindings, req_policy);
        let err = resolve_role_binding(&require_role, &req, |_, _| true, &HashMap::new(), &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap_err();
        assert!(err.contains("cross-family"), "{err}");
    }

    #[test]
    fn adjacent_tier_fallback_and_unknown_quota_fail_open() {
        let now_ms = 1_000_000_000i64;
        let mut policy = RoleRoutingPolicy::default();
        policy.default_tier = ModelTier::Light;
        let role = make_role(
            RoleClass::Worker,
            vec![
                make_binding("hydrogen", ModelTier::Light, AcpProvider::Agy, "gemini-4-hydrogen", 0),
                make_binding("opus", ModelTier::Standard, AcpProvider::ClaudeCode, "opus", 0),
            ],
            policy,
        );
        let mut quotas = HashMap::new();
        quotas.insert(
            "agy".to_string(),
            make_quota("agy", "default", 99.0, Some("PT5H"), None, Some("exhausted"), Some("exceeded"), now_ms),
        );
        // claude-code has NO quota entry -> Unknown -> fail-open.
        let res = resolve_role_binding(&role, &base_req(now_ms), |_, _| true, &quotas, &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap();
        assert_eq!(res.binding.id, "opus");
        assert_eq!(res.selection_reason, SelectionReason::QuotaFailover);
        assert_eq!(res.quota_health.state, QuotaHealthState::Unknown);
    }

    #[test]
    fn slice_fresh_for_light_isolates_new_slices_and_reuses_in_slice_retries() {
        let now_ms = 1_000_000_000i64;
        let mut policy = RoleRoutingPolicy::default();
        policy.default_tier = ModelTier::Light;
        policy.slice_fresh_for_light = true;
        let role = make_role(
            RoleClass::Worker,
            vec![
                make_binding("hydrogen", ModelTier::Light, AcpProvider::Agy, "gemini-4-hydrogen", 0),
                make_binding("sonnet", ModelTier::Light, AcpProvider::ClaudeCode, "sonnet", 1),
            ],
            policy,
        );

        let mut quotas = HashMap::new();
        quotas.insert(
            "agy".to_string(),
            make_quota("agy", "default", 90.0, Some("PT5H"), None, None, Some("warning"), now_ms),
        );
        quotas.insert(
            "claude-code".to_string(),
            make_quota("claude-code", "default", 10.0, Some("PT5H"), None, None, None, now_ms),
        );

        let warm = WarmBindingInfo {
            binding_id: "hydrogen".into(),
            provider: "agy".into(),
            last_used_at_ms: now_ms - 30_000,
            last_turn_finished_at_ms: now_ms - 30_000,
            last_input_tokens: 10_000,
            turn_count: 1,
            last_slice_id: Some("S1".into()),
        };

        // In-slice retry (`is_new_slice = false`, matching `slice_id = S1`) reuses warm `hydrogen` even though pressured.
        let mut retry_req = base_req(now_ms);
        retry_req.slice_id = Some("S1".into());
        retry_req.is_new_slice = false;
        retry_req.warm_bindings = vec![warm.clone()];
        let retry_res = resolve_role_binding(&role, &retry_req, |_, _| true, &quotas, &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap();
        assert_eq!(retry_res.binding.id, "hydrogen");
        assert_eq!(retry_res.selection_reason, SelectionReason::WarmSessionAffinity);

        // New slice (`is_new_slice = true` or different `slice_id`) breaks warm affinity on Light,
        // allowing PriorityThenHeadroom to pick healthy `sonnet`.
        let mut new_slice_req = base_req(now_ms);
        new_slice_req.slice_id = Some("S2".into());
        new_slice_req.is_new_slice = true;
        new_slice_req.warm_bindings = vec![warm];
        let new_res = resolve_role_binding(&role, &new_slice_req, |_, _| true, &quotas, &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap();
        assert_eq!(new_res.binding.id, "sonnet");
        assert_eq!(new_res.selection_reason, SelectionReason::QuotaHeadroom);
    }

    fn make_multi_pool_quota(provider: &str, pools: Vec<QuotaPool>, now_ms: i64) -> ProviderQuota {
        ProviderQuota {
            provider: provider.to_string(),
            display_name: provider.to_string(),
            available: true,
            supported: true,
            source: "acp".to_string(),
            loading: false,
            fetched: true,
            updated_at_ms: Some(now_ms),
            error: None,
            pools,
        }
    }

    fn simple_pool(pool_id: &str, label: Option<&str>, used_pct: f64, state: Option<&str>, status: Option<&str>) -> QuotaPool {
        QuotaPool {
            pool_id: pool_id.to_string(),
            label: label.map(ToString::to_string),
            description: None,
            url: None,
            state: state.map(ToString::to_string),
            meters: vec![QuotaMeter {
                meter_id: "m1".to_string(),
                label: None,
                used_percent: Some(used_pct),
                used: None,
                limit: None,
                remaining: None,
                unit: None,
                window: Some("PT5H".to_string()),
                resets_at: Some("2099-01-01T00:00:00Z".to_string()),
                status: status.map(ToString::to_string),
            }],
        }
    }

    #[test]
    fn match_quota_pool_uses_primary_defaults_and_multi_family_tokens() {
        let now_ms = 1_000_000_000i64;
        let policy = RoleRoutingPolicy::default();

        // 1. claude-code with ["plan", "extra_usage"] defaults to "plan" without warnings.
        let mut claude_quotas = HashMap::new();
        claude_quotas.insert(
            "claude-code".to_string(),
            make_multi_pool_quota(
                "claude-code",
                vec![
                    simple_pool("plan", Some("Plan usage"), 100.0, Some("exhausted"), Some("exceeded")),
                    simple_pool("extra_usage", Some("Extra usage"), 16.0, Some("available"), None),
                ],
                now_ms,
            ),
        );
        let opus_auto = make_binding("opus", ModelTier::Standard, AcpProvider::ClaudeCode, "opus", 0);
        let (health_plan, warn_plan) =
            evaluate_binding_quota_health(&opus_auto, "claude", &policy, &claude_quotas, now_ms);
        assert_eq!(warn_plan, None);
        assert_eq!(health_plan.pool_id.as_deref(), Some("plan"));
        assert_eq!(health_plan.state, QuotaHealthState::Overflow);
        assert_eq!(health_plan.overflow_pool_id.as_deref(), Some("extra_usage"));

        // With credit overflow disabled, exhausted plan stays Exhausted.
        let mut no_overflow_policy = policy.clone();
        no_overflow_policy.allow_credit_overflow = false;
        let (health_no_ov, _) = evaluate_binding_quota_health(
            &opus_auto,
            "claude",
            &no_overflow_policy,
            &claude_quotas,
            now_ms,
        );
        assert_eq!(health_no_ov.state, QuotaHealthState::Exhausted);
        assert_eq!(health_no_ov.overflow_pool_id, None);

        // Explicit override to "extra_usage" selects that pool instead.
        let mut opus_extra = opus_auto.clone();
        opus_extra.quota_pool = Some("extra_usage".into());
        let (health_extra, warn_extra) =
            evaluate_binding_quota_health(&opus_extra, "claude", &policy, &claude_quotas, now_ms);
        assert_eq!(warn_extra, None);
        assert_eq!(health_extra.pool_id.as_deref(), Some("extra_usage"));
        assert_eq!(health_extra.state, QuotaHealthState::Healthy);

        // 2. codex with ["codex", "credits"] defaults to "codex" without warnings.
        let mut codex_quotas = HashMap::new();
        codex_quotas.insert(
            "codex".to_string(),
            make_multi_pool_quota(
                "codex",
                vec![
                    simple_pool("codex", Some("Codex"), 90.0, Some("available"), Some("warning")),
                    simple_pool("credits", Some("Credits"), 0.0, Some("available"), None),
                ],
                now_ms,
            ),
        );
        let astra_auto = make_binding("astra", ModelTier::Heavy, AcpProvider::Codex, "gpt-6.3-astra", 0);
        let (health_codex, warn_codex) =
            evaluate_binding_quota_health(&astra_auto, "openai", &policy, &codex_quotas, now_ms);
        assert_eq!(warn_codex, None);
        assert_eq!(health_codex.pool_id.as_deref(), Some("codex"));
        assert_eq!(health_codex.state, QuotaHealthState::Pressured);

        // 3. agy with ["gemini_models", "claude_and_gpt_models"] matches both Gemini and OpenAI/o3-mini.
        let mut agy_quotas = HashMap::new();
        agy_quotas.insert(
            "agy".to_string(),
            make_multi_pool_quota(
                "agy",
                vec![
                    simple_pool("gemini_models", Some("Gemini Models"), 20.0, Some("available"), None),
                    simple_pool("claude_and_gpt_models", Some("Claude and GPT models"), 92.0, Some("available"), Some("warning")),
                ],
                now_ms,
            ),
        );
        let carbon = make_binding("carbon", ModelTier::Heavy, AcpProvider::Agy, "gemini-4-carbon", 0);
        let (health_gem, warn_gem) =
            evaluate_binding_quota_health(&carbon, "gemini", &policy, &agy_quotas, now_ms);
        assert_eq!(warn_gem, None);
        assert_eq!(health_gem.pool_id.as_deref(), Some("gemini_models"));

        let o3 = make_binding("o3", ModelTier::Standard, AcpProvider::Agy, "o3-mini", 1);
        let (health_o3, warn_o3) =
            evaluate_binding_quota_health(&o3, "openai", &policy, &agy_quotas, now_ms);
        assert_eq!(warn_o3, None);
        assert_eq!(health_o3.pool_id.as_deref(), Some("claude_and_gpt_models"));
        assert_eq!(health_o3.state, QuotaHealthState::Pressured);

        // 4. Truly ambiguous pools fail open with warning, and unknown explicit quota_pool warns.
        let mut ambig_quotas = HashMap::new();
        ambig_quotas.insert(
            "agy".to_string(),
            make_multi_pool_quota(
                "agy",
                vec![
                    simple_pool("pool_a", Some("Pool A"), 10.0, None, None),
                    simple_pool("pool_b", Some("Pool B"), 20.0, None, None),
                ],
                now_ms,
            ),
        );
        let (health_ambig, warn_ambig) =
            evaluate_binding_quota_health(&carbon, "gemini", &policy, &ambig_quotas, now_ms);
        assert_eq!(health_ambig.state, QuotaHealthState::Unknown);
        assert!(warn_ambig.is_some_and(|w| w.contains("ambiguous quota pool")));

        let mut bad_explicit = opus_auto;
        bad_explicit.quota_pool = Some("nonexistent".into());
        let (health_bad, warn_bad) =
            evaluate_binding_quota_health(&bad_explicit, "claude", &policy, &claude_quotas, now_ms);
        assert_eq!(health_bad.state, QuotaHealthState::Unknown);
        assert!(warn_bad.is_some_and(|w| w.contains("unknown quota pool `nonexistent`")));
    }

    #[test]
    fn thread_binding_affinity_keeps_healthy_binding_with_low_pacing_past_ttl() {
        let now_ms = DateTime::parse_from_rfc3339("2026-12-16T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let role = make_role(
            RoleClass::Worker,
            vec![
                make_binding("neon", ModelTier::Standard, AcpProvider::Agy, "gemini-4-neon", 0),
                make_binding("opus", ModelTier::Standard, AcpProvider::ClaudeCode, "opus", 1),
            ],
            RoleRoutingPolicy::default(),
        );
        // `neon` is Healthy (55% < soft_warn 85%), but 7-day window just started so pacing_ratio < 0.75.
        let resets_7d = DateTime::from_timestamp_millis(now_ms + 574_560_000)
            .unwrap()
            .to_rfc3339();
        let resets_5h = DateTime::from_timestamp_millis(now_ms + 900_000)
            .unwrap()
            .to_rfc3339();
        let mut quotas = HashMap::new();
        quotas.insert(
            "agy".to_string(),
            make_quota("agy", "default", 55.0, Some("P7D"), Some(resets_7d), None, None, now_ms),
        );
        quotas.insert(
            "claude-code".to_string(),
            make_quota("claude-code", "default", 80.0, Some("PT5H"), Some(resets_5h), None, None, now_ms),
        );

        // Fresh thread (no thread_binding_ids): PriorityThenHeadroom switches away to `opus` due to low pacing.
        let fresh_res = resolve_role_binding(
            &role,
            &base_req(now_ms),
            |_, _| true,
            &quotas,
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(fresh_res.binding.id, "opus");
        assert_eq!(fresh_res.selection_reason, SelectionReason::QuotaHeadroom);

        // Existing thread past cache TTL: sticks to `neon` via ThreadBindingAffinity.
        let mut sticky_req = base_req(now_ms);
        sticky_req.warm_bindings = vec![WarmBindingInfo {
            binding_id: "neon".into(),
            provider: "agy".into(),
            last_used_at_ms: now_ms - 600_000,
            last_turn_finished_at_ms: now_ms - 600_000,
            last_input_tokens: 20_000,
            turn_count: 2,
            last_slice_id: None,
        }];
        sticky_req.thread_binding_ids = vec!["neon".into()];
        let sticky_res = resolve_role_binding(
            &role,
            &sticky_req,
            |_, _| true,
            &quotas,
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(sticky_res.binding.id, "neon");
        assert_eq!(
            sticky_res.selection_reason,
            SelectionReason::ThreadBindingAffinity
        );
        assert_eq!(sticky_res.selection_reason.as_str(), "thread-binding-affinity");
    }

    #[test]
    fn thread_binding_affinity_sticks_across_restart_and_fails_over_on_strong_reason() {
        let now_ms = 1_000_000_000i64;
        let role = make_role(
            RoleClass::Worker,
            vec![
                make_binding("hydrogen", ModelTier::Light, AcpProvider::Agy, "gemini-4-hydrogen", 0),
                make_binding("opus", ModelTier::Standard, AcpProvider::ClaudeCode, "opus", 0),
                make_binding("neon", ModelTier::Standard, AcpProvider::Agy, "gemini-4-neon", 1),
            ],
            RoleRoutingPolicy::default(),
        );

        // 1. After restart (empty warm_bindings): Light binding in thread_binding_ids is skipped
        //    when default_tier is Standard; Standard `neon` sticks even though `opus` has higher priority.
        let mut restart_req = base_req(now_ms);
        restart_req.thread_binding_ids = vec!["hydrogen".into(), "neon".into()];
        let res = resolve_role_binding(
            &role,
            &restart_req,
            |_, _| true,
            &HashMap::new(),
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(res.binding.id, "neon");
        assert_eq!(res.selection_reason, SelectionReason::ThreadBindingAffinity);

        // 2. Pressured `opus` + Healthy `neon` -> switches to `neon` via QuotaHeadroom.
        let mut req = base_req(now_ms);
        req.thread_binding_ids = vec!["opus".into()];
        let mut quotas = HashMap::new();
        quotas.insert(
            "claude-code".to_string(),
            make_quota("claude-code", "default", 90.0, Some("PT5H"), None, None, Some("warning"), now_ms),
        );
        quotas.insert(
            "agy".to_string(),
            make_quota("agy", "default", 10.0, Some("PT5H"), None, None, None, now_ms),
        );
        let pressured_res = resolve_role_binding(
            &role,
            &req,
            |_, _| true,
            &quotas,
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(pressured_res.binding.id, "neon");
        assert_eq!(pressured_res.selection_reason, SelectionReason::QuotaHeadroom);

        // 3. Pressured `opus` + Pressured `neon` (no healthy peer) -> stays on `opus`.
        quotas.insert(
            "agy".to_string(),
            make_quota("agy", "default", 88.0, Some("PT5H"), None, None, Some("warning"), now_ms),
        );
        let both_pressured_res = resolve_role_binding(
            &role,
            &req,
            |_, _| true,
            &quotas,
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(both_pressured_res.binding.id, "opus");
        assert_eq!(
            both_pressured_res.selection_reason,
            SelectionReason::ThreadBindingAffinity
        );

        // 4. Exhausted `opus` -> warns and fails over to `neon`.
        quotas.insert(
            "claude-code".to_string(),
            make_quota("claude-code", "default", 99.0, Some("PT5H"), None, Some("exhausted"), Some("exceeded"), now_ms),
        );
        let exhausted_res = resolve_role_binding(
            &role,
            &req,
            |_, _| true,
            &quotas,
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(exhausted_res.binding.id, "neon");
        assert_eq!(exhausted_res.selection_reason, SelectionReason::DefaultPriority);
        assert!(exhausted_res
            .warnings
            .iter()
            .any(|w| w.contains("Thread binding `opus`") && w.contains("quota-exhausted")));
    }

    #[test]
    fn reviewer_continue_honors_warm_and_thread_affinity_while_fresh_runs_cross_family() {
        let now_ms = 1_000_000_000i64;
        let role = make_role(
            RoleClass::Reviewer,
            vec![
                make_binding("opus", ModelTier::Standard, AcpProvider::ClaudeCode, "opus", 0),
                make_binding("neon", ModelTier::Standard, AcpProvider::Agy, "gemini-4-neon", 1),
            ],
            RoleRoutingPolicy::default(),
        );

        let warm = WarmBindingInfo {
            binding_id: "opus".into(),
            provider: "claude-code".into(),
            last_used_at_ms: now_ms - 30_000,
            last_turn_finished_at_ms: now_ms - 30_000,
            last_input_tokens: 15_000,
            turn_count: 1,
            last_slice_id: None,
        };

        // Fresh review ignores warm/thread `opus` and runs cross-family routing away from `claude`.
        let mut fresh_req = base_req(now_ms);
        fresh_req.effective_mode = SessionMode::Fresh;
        fresh_req.author_families = vec!["claude".into()];
        fresh_req.warm_bindings = vec![warm.clone()];
        fresh_req.thread_binding_ids = vec!["opus".into()];
        let fresh_res = resolve_role_binding(
            &role,
            &fresh_req,
            |_, _| true,
            &HashMap::new(),
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(fresh_res.binding.id, "neon");
        assert_eq!(fresh_res.selection_reason, SelectionReason::CrossFamilyReview);

        // Explicit Continue within TTL keeps `opus` via WarmSessionAffinity.
        let mut cont_warm_req = fresh_req.clone();
        cont_warm_req.effective_mode = SessionMode::Continue;
        let cont_warm_res = resolve_role_binding(
            &role,
            &cont_warm_req,
            |_, _| true,
            &HashMap::new(),
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(cont_warm_res.binding.id, "opus");
        assert_eq!(
            cont_warm_res.selection_reason,
            SelectionReason::WarmSessionAffinity
        );

        // Explicit Continue past TTL (or after restart with empty warm_bindings) keeps `opus` via ThreadBindingAffinity.
        let mut cont_thread_req = cont_warm_req;
        cont_thread_req.warm_bindings.clear();
        let cont_thread_res = resolve_role_binding(
            &role,
            &cont_thread_req,
            |_, _| true,
            &HashMap::new(),
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(cont_thread_res.binding.id, "opus");
        assert_eq!(
            cont_thread_res.selection_reason,
            SelectionReason::ThreadBindingAffinity
        );
    }
    #[test]
    fn warm_affinity_yields_to_healthy_peer_and_excluded_tier_blocks_fallback() {
        let now_ms = 1_000_000_000i64;
        let role = make_role(
            RoleClass::Worker,
            vec![
                make_binding("hydrogen", ModelTier::Light, AcpProvider::Agy, "gemini-4-hydrogen", 0),
                make_binding("opus", ModelTier::Standard, AcpProvider::ClaudeCode, "opus", 0),
                make_binding("neon", ModelTier::Standard, AcpProvider::Agy, "gemini-4-neon", 1),
            ],
            RoleRoutingPolicy::default(),
        );
        let warm_opus = WarmBindingInfo {
            binding_id: "opus".into(),
            provider: "claude-code".into(),
            last_used_at_ms: now_ms - 10_000,
            last_turn_finished_at_ms: now_ms - 10_000,
            last_input_tokens: 20_000,
            turn_count: 2,
            last_slice_id: None,
        };
        let mut quotas = HashMap::new();
        quotas.insert(
            "claude-code".to_string(),
            make_quota("claude-code", "default", 90.0, Some("PT5H"), None, None, Some("warning"), now_ms),
        );
        quotas.insert(
            "agy".to_string(),
            make_quota("agy", "default", 10.0, Some("PT5H"), None, None, None, now_ms),
        );

        // Documented policy: within the cache TTL a Pressured warm binding keeps affinity
        // (switching would re-prefill a warm cache); past the TTL it yields to `neon`.
        let mut req = base_req(now_ms);
        req.warm_bindings = vec![warm_opus.clone()];
        req.thread_binding_ids = vec!["opus".into()];
        let res = resolve_role_binding(&role, &req, |_, _| true, &quotas, &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap();
        assert_eq!(res.binding.id, "opus");
        assert_eq!(res.selection_reason, SelectionReason::WarmSessionAffinity);
        let mut cold = req.clone();
        cold.warm_bindings[0].last_turn_finished_at_ms = now_ms - 3_600_000;
        let res = resolve_role_binding(&role, &cold, |_, _| true, &quotas, &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap();
        assert_eq!(res.binding.id, "neon");

        // Healthy warm binding sticks.
        quotas.insert(
            "claude-code".to_string(),
            make_quota("claude-code", "default", 10.0, Some("PT5H"), None, None, None, now_ms),
        );
        let res = resolve_role_binding(&role, &req, |_, _| true, &quotas, &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap();
        assert_eq!(res.binding.id, "opus");
        assert_eq!(res.selection_reason, SelectionReason::WarmSessionAffinity);

        // Peer guard: excluded Standard tier blocks warm/thread affinity on Standard...
        let mut guarded = req.clone();
        guarded.requested_tier = Some(ModelTier::Light);
        guarded.excluded_tier = Some(ModelTier::Standard);
        let res = resolve_role_binding(&role, &guarded, |_, _| true, &quotas, &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap();
        assert_eq!(res.binding.id, "hydrogen");

        // ...and tier fallback when the requested Light tier is exhausted: no Standard landing.
        quotas.insert(
            "agy".to_string(),
            make_quota("agy", "default", 99.0, Some("PT5H"), None, Some("exhausted"), Some("exceeded"), now_ms),
        );
        let res = resolve_role_binding(&role, &guarded, |_, _| true, &quotas, &SessionOptimizerConfig::default(), &DeterministicScorer);
        assert!(res.is_err(), "landed on excluded tier: {:?}", res.map(|r| r.binding.id));
        // Without the guard, the same request falls back to Standard (the bypass being closed).
        let mut unguarded = guarded.clone();
        unguarded.excluded_tier = None;
        let res = resolve_role_binding(&role, &unguarded, |_, _| true, &quotas, &SessionOptimizerConfig::default(), &DeterministicScorer).unwrap();
        assert_eq!(res.binding.tier, ModelTier::Standard);
    }

    #[test]
    fn transient_cooldown_routes_around_and_respects_expiry_and_exclusions() {
        let now_ms = Utc::now().timestamp_millis();
        let role = make_role(
            RoleClass::Worker,
            vec![
                make_binding(
                    "go-kimi",
                    ModelTier::Standard,
                    AcpProvider::Custom("opencode".into()),
                    "opencode-go/kimi-k3.1-pro",
                    0,
                ),
                make_binding(
                    "go-glm",
                    ModelTier::Standard,
                    AcpProvider::Custom("opencode".into()),
                    "opencode-go/glm-5.3",
                    1,
                ),
            ],
            RoleRoutingPolicy::default(),
        );

        let mut req = base_req(now_ms);
        req.cooled_down_bindings
            .insert("go-kimi".into(), now_ms + 120_000);
        let res = resolve_role_binding(
            &role,
            &req,
            |_, _| true,
            &HashMap::new(),
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(res.binding.id, "go-glm");
        assert_eq!(res.selection_reason, SelectionReason::QuotaFailover);

        req.warm_bindings.push(WarmBindingInfo {
            binding_id: "go-kimi".into(),
            provider: "opencode".into(),
            last_used_at_ms: now_ms - 5_000,
            last_turn_finished_at_ms: now_ms - 5_000,
            last_input_tokens: 1_000,
            turn_count: 1,
            last_slice_id: None,
        });
        let warm_res = resolve_role_binding(
            &role,
            &req,
            |_, _| true,
            &HashMap::new(),
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(warm_res.binding.id, "go-glm");
        assert!(warm_res
            .warnings
            .iter()
            .any(|w| w.contains("transient rate-limit cooldown")));

        let mut exp_req = base_req(now_ms);
        exp_req
            .cooled_down_bindings
            .insert("go-kimi".into(), now_ms - 1);
        let exp_res = resolve_role_binding(
            &role,
            &exp_req,
            |_, _| true,
            &HashMap::new(),
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(exp_res.binding.id, "go-kimi");
        assert_eq!(exp_res.selection_reason, SelectionReason::DefaultPriority);

        let mut all_cooled = base_req(now_ms);
        all_cooled
            .cooled_down_bindings
            .insert("go-kimi".into(), now_ms + 180_000);
        all_cooled
            .cooled_down_bindings
            .insert("go-glm".into(), now_ms + 60_000);
        let earliest = resolve_role_binding(
            &role,
            &all_cooled,
            |_, _| true,
            &HashMap::new(),
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(earliest.binding.id, "go-glm");
        assert!(earliest
            .warnings
            .iter()
            .any(|w| w.contains("earliest-expiring")));

        all_cooled.exclude_binding_ids = vec!["go-kimi".into(), "go-glm".into()];
        let err = resolve_role_binding(
            &role,
            &all_cooled,
            |_, _| true,
            &HashMap::new(),
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap_err();
        assert!(err.contains("excluded"));
    }

    #[test]
    fn credit_overflow_ranks_below_non_overflow_peers_and_continues_when_alone() {
        let now_ms = 1_000_000_000i64;
        let mut policy = RoleRoutingPolicy::default();
        policy.quota_mode = QuotaRoutingMode::PacingAware;

        let role = make_role(
            RoleClass::Worker,
            vec![
                make_binding("opus", ModelTier::Standard, AcpProvider::ClaudeCode, "opus", 0),
                make_binding("codex", ModelTier::Standard, AcpProvider::Codex, "gpt-5.3-codex", 1),
            ],
            policy.clone(),
        );

        let mut quotas = HashMap::new();
        quotas.insert(
            "claude-code".to_string(),
            make_multi_pool_quota(
                "claude-code",
                vec![
                    simple_pool("plan", Some("Plan usage"), 100.0, Some("exhausted"), Some("exceeded")),
                    simple_pool("extra_usage", Some("Extra usage"), 16.0, Some("available"), None),
                ],
                now_ms,
            ),
        );
        quotas.insert(
            "codex".to_string(),
            make_multi_pool_quota(
                "codex",
                vec![
                    simple_pool("codex", Some("Codex"), 90.0, Some("available"), Some("warning")),
                    QuotaPool {
                        pool_id: "credits".into(),
                        label: Some("Credits".into()),
                        description: None,
                        url: None,
                        state: Some("available".into()),
                        meters: vec![QuotaMeter {
                            meter_id: "balance".into(),
                            label: None,
                            used_percent: None,
                            used: None,
                            limit: None,
                            remaining: Some(500.0),
                            unit: Some("credits".into()),
                            window: None,
                            resets_at: None,
                            status: None,
                        }],
                    },
                ],
                now_ms,
            ),
        );

        // Even though `codex` is Pressured (90%), it is preferred over `opus` on Overflow.
        let res = resolve_role_binding(
            &role,
            &base_req(now_ms),
            |_, _| true,
            &quotas,
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(res.binding.id, "codex");
        assert_eq!(res.quota_health.state, QuotaHealthState::Pressured);

        // Warm affinity on an Overflow binding yields to a non-overflow same-tier peer.
        let mut warm_req = base_req(now_ms);
        warm_req.effective_mode = SessionMode::Continue;
        warm_req.warm_bindings = vec![WarmBindingInfo {
            binding_id: "opus".into(),
            provider: "claude-code".into(),
            last_used_at_ms: now_ms - 10_000,
            last_turn_finished_at_ms: now_ms - 10_000,
            turn_count: 1,
            last_input_tokens: 1000,
            last_slice_id: None,
        }];
        let warm_res = resolve_role_binding(
            &role,
            &warm_req,
            |_, _| true,
            &quotas,
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(warm_res.binding.id, "codex");

        // When `codex` is also exhausted with 0 credits remaining, `opus` continues via `extra_usage`.
        quotas.insert(
            "codex".to_string(),
            make_multi_pool_quota(
                "codex",
                vec![
                    simple_pool("codex", Some("Codex"), 100.0, Some("exhausted"), Some("exceeded")),
                    QuotaPool {
                        pool_id: "credits".into(),
                        label: Some("Credits".into()),
                        description: None,
                        url: None,
                        state: Some("available".into()),
                        meters: vec![QuotaMeter {
                            meter_id: "balance".into(),
                            label: None,
                            used_percent: None,
                            used: None,
                            limit: None,
                            remaining: Some(0.0),
                            unit: Some("credits".into()),
                            window: None,
                            resets_at: None,
                            status: None,
                        }],
                    },
                ],
                now_ms,
            ),
        );
        let overflow_res = resolve_role_binding(
            &role,
            &base_req(now_ms),
            |_, _| true,
            &quotas,
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(overflow_res.binding.id, "opus");
        assert_eq!(overflow_res.quota_health.state, QuotaHealthState::Overflow);
        assert_eq!(
            overflow_res.quota_health.overflow_pool_id.as_deref(),
            Some("extra_usage")
        );
        assert!(overflow_res
            .warnings
            .iter()
            .any(|w| w.contains("continuing via overflow pool `extra_usage`")));

        // With `allow_credit_overflow = false`, both are exhausted and routing fails.
        let mut no_ov_role = role.clone();
        no_ov_role.routing.allow_credit_overflow = false;
        let err = resolve_role_binding(
            &no_ov_role,
            &base_req(now_ms),
            |_, _| true,
            &quotas,
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap_err();
        assert!(err.contains("quota-exhausted"));
    }

    fn make_dual_window_quota(
        provider: &str,
        pool_id: &str,
        used_5h: f64,
        resets_5h: Option<String>,
        used_7d: f64,
        resets_7d: Option<String>,
        now_ms: i64,
    ) -> ProviderQuota {
        make_multi_pool_quota(
            provider,
            vec![QuotaPool {
                pool_id: pool_id.to_string(),
                label: Some(pool_id.to_string()),
                description: None,
                url: None,
                state: Some("available".to_string()),
                meters: vec![
                    QuotaMeter {
                        meter_id: "5h".to_string(),
                        label: Some("5-hour".to_string()),
                        used_percent: Some(used_5h),
                        used: None,
                        limit: None,
                        remaining: None,
                        unit: None,
                        window: Some("PT5H".to_string()),
                        resets_at: resets_5h,
                        status: None,
                    },
                    QuotaMeter {
                        meter_id: "7d".to_string(),
                        label: Some("7-day".to_string()),
                        used_percent: Some(used_7d),
                        used: None,
                        limit: None,
                        remaining: None,
                        unit: None,
                        window: Some("P7D".to_string()),
                        resets_at: resets_7d,
                        status: None,
                    },
                ],
            }],
            now_ms,
        )
    }

    #[test]
    fn balanced_pacing_spreads_load_to_untouched_pool_and_stays_stable_within_10pct_band() {
        let now_ms = DateTime::parse_from_rfc3339("2026-12-16T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let mut policy = RoleRoutingPolicy::default();
        policy.quota_mode = QuotaRoutingMode::BalancedPacing;
        let role = make_role(
            RoleClass::Worker,
            vec![
                make_binding("neon", ModelTier::Standard, AcpProvider::Agy, "gemini-4-neon", 0),
                make_binding("opus", ModelTier::Standard, AcpProvider::ClaudeCode, "opus", 1),
            ],
            policy,
        );

        let resets_7d_mid = DateTime::from_timestamp_millis(now_ms + 362_880_000) // 60% of 7d left
            .unwrap()
            .to_rfc3339();
        let resets_5h_mid = DateTime::from_timestamp_millis(now_ms + 9_000_000) // 50% of 5h left
            .unwrap()
            .to_rfc3339();

        // Scenario 1: Gemini at 20% (under-burning its week, pacing=1.33) vs untouched Claude at 0% (resets_at=None).
        // BalancedPacing picks Claude instead of starving it.
        let mut quotas = HashMap::new();
        quotas.insert(
            "agy".to_string(),
            make_dual_window_quota(
                "agy",
                "default",
                10.0,
                Some(resets_5h_mid.clone()),
                20.0,
                Some(resets_7d_mid.clone()),
                now_ms,
            ),
        );
        quotas.insert(
            "claude-code".to_string(),
            make_quota("claude-code", "default", 0.0, Some("P7D"), None, None, None, now_ms),
        );
        let res = resolve_role_binding(
            &role,
            &base_req(now_ms),
            |_, _| true,
            &quotas,
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(res.binding.id, "opus");

        // Scenario 2: Both in same 10% band (Gemini 32% vs Claude 34%) -> stable on priority 0 (Gemini).
        quotas.insert(
            "agy".to_string(),
            make_quota("agy", "default", 32.0, Some("P7D"), Some(resets_7d_mid.clone()), None, None, now_ms),
        );
        quotas.insert(
            "claude-code".to_string(),
            make_quota("claude-code", "default", 34.0, Some("P7D"), Some(resets_7d_mid.clone()), None, None, now_ms),
        );
        let res = resolve_role_binding(
            &role,
            &base_req(now_ms),
            |_, _| true,
            &quotas,
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(res.binding.id, "neon");

        // Scenario 3: Cross-project skew (Gemini 55% vs Claude 10%) -> rebalances toward Claude.
        quotas.insert(
            "agy".to_string(),
            make_quota("agy", "default", 55.0, Some("P7D"), Some(resets_7d_mid.clone()), None, None, now_ms),
        );
        quotas.insert(
            "claude-code".to_string(),
            make_quota("claude-code", "default", 10.0, Some("P7D"), Some(resets_7d_mid), None, None, now_ms),
        );
        let res = resolve_role_binding(
            &role,
            &base_req(now_ms),
            |_, _| true,
            &quotas,
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(res.binding.id, "opus");
    }

    #[test]
    fn balanced_pacing_spends_expiring_weekly_surplus_but_protects_soft_warn_and_scarce_windows() {
        let now_ms = DateTime::parse_from_rfc3339("2026-12-16T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let mut policy = RoleRoutingPolicy::default();
        policy.quota_mode = QuotaRoutingMode::BalancedPacing;
        let role = make_role(
            RoleClass::Worker,
            vec![
                make_binding("neon", ModelTier::Standard, AcpProvider::Agy, "gemini-4-neon", 0),
                make_binding("opus", ModelTier::Standard, AcpProvider::ClaudeCode, "opus", 1),
            ],
            policy,
        );

        let resets_7d_12h = DateTime::from_timestamp_millis(now_ms + 43_200_000) // 12h left (~7.1% of 7d)
            .unwrap()
            .to_rfc3339();
        let resets_7d_5d = DateTime::from_timestamp_millis(now_ms + 432_000_000) // 5d left (~71.4% of 7d)
            .unwrap()
            .to_rfc3339();
        let resets_5h_fresh = DateTime::from_timestamp_millis(now_ms + 17_640_000) // 4.9h left
            .unwrap()
            .to_rfc3339();
        let resets_5h_15m = DateTime::from_timestamp_millis(now_ms + 900_000) // 15m left
            .unwrap()
            .to_rfc3339();

        // Scenario 4: Gemini P7D 40% used with 12h left (even with fresh PT5H at 0%!) vs Claude 25% with 5d left.
        // Gemini has healthy expiring weekly surplus -> pick Gemini to avoid wastage.
        let mut quotas = HashMap::new();
        quotas.insert(
            "agy".to_string(),
            make_dual_window_quota(
                "agy",
                "default",
                0.0,
                Some(resets_5h_fresh.clone()),
                40.0,
                Some(resets_7d_12h.clone()),
                now_ms,
            ),
        );
        quotas.insert(
            "claude-code".to_string(),
            make_quota("claude-code", "default", 25.0, Some("P7D"), Some(resets_7d_5d.clone()), None, None, now_ms),
        );
        let res = resolve_role_binding(
            &role,
            &base_req(now_ms),
            |_, _| true,
            &quotas,
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(res.binding.id, "neon");
        assert!(res.quota_health.expiring_surplus_ratio.is_some_and(|r| r >= 8.0));

        // Scenario 5: Gemini P7D 88% used (>= soft_warn 85%) with 12h left vs Claude 30% with 5d left.
        // Gemini is Pressured -> preserve the remaining 12% buffer for explicit user picks, route to Claude.
        quotas.insert(
            "agy".to_string(),
            make_quota("agy", "default", 88.0, Some("P7D"), Some(resets_7d_12h.clone()), None, None, now_ms),
        );
        quotas.insert(
            "claude-code".to_string(),
            make_quota("claude-code", "default", 30.0, Some("P7D"), Some(resets_7d_5d.clone()), None, None, now_ms),
        );
        let res = resolve_role_binding(
            &role,
            &base_req(now_ms),
            |_, _| true,
            &quotas,
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(res.binding.id, "opus");

        // Scenario 6: Expiring 5h window (15m left, 20% used) MUST NOT trigger expiring surplus when P7D is mid-week & scarce (65% used, 5d left).
        quotas.insert(
            "agy".to_string(),
            make_dual_window_quota(
                "agy",
                "default",
                20.0,
                Some(resets_5h_15m),
                65.0,
                Some(resets_7d_5d.clone()),
                now_ms,
            ),
        );
        quotas.insert(
            "claude-code".to_string(),
            make_quota("claude-code", "default", 20.0, Some("P7D"), Some(resets_7d_5d), None, None, now_ms),
        );
        let res = resolve_role_binding(
            &role,
            &base_req(now_ms),
            |_, _| true,
            &quotas,
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(res.binding.id, "opus");

        // Scenario 7: Both pools expiring together (12h left): Gemini 60% used vs Claude 20% used -> Claude has larger surplus & headroom.
        quotas.insert(
            "agy".to_string(),
            make_quota("agy", "default", 60.0, Some("P7D"), Some(resets_7d_12h.clone()), None, None, now_ms),
        );
        quotas.insert(
            "claude-code".to_string(),
            make_quota("claude-code", "default", 20.0, Some("P7D"), Some(resets_7d_12h), None, None, now_ms),
        );
        let res = resolve_role_binding(
            &role,
            &base_req(now_ms),
            |_, _| true,
            &quotas,
            &SessionOptimizerConfig::default(),
            &DeterministicScorer,
        )
        .unwrap();
        assert_eq!(res.binding.id, "opus");
    }
}
