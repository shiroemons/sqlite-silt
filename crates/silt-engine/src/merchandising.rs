#![forbid(unsafe_code)]
//! Merchandising schema types and shared Top-K re-ranking helpers (`docs/query-spec.md`).
//!
//! Shared between [`crate::Index`] and [`crate::ReferenceEngine`] so schema persistence,
//! rule evaluation, boost normalization, and diversity ordering stay 100% consistent.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::error::{Result, SiltError};
use crate::query::{DiversityConfig, Query, parse_affinity_key};
use crate::text::normalize_text;

/// Normalization mode for numeric Fast Fields used in `Query::boost`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoostNorm {
    /// Apply `ln(1 + max(0, v))` (default per `docs/query-spec.md`).
    #[default]
    Log1p,
    /// Use the raw numeric value directly.
    Linear,
}

impl BoostNorm {
    /// Applies this normalization mode to a raw numeric Fast Field value.
    #[must_use]
    pub fn apply(self, value: f64) -> f64 {
        match self {
            Self::Log1p => value.max(0.0).ln_1p(),
            Self::Linear => value,
        }
    }
}

/// Action applied by a [`MerchandisingRule`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    /// No hit-level score modification (used for pure `user_data` banner rules).
    #[default]
    None,
    /// Add a positive score boost to matching documents.
    Boost(f64),
    /// Subtract a non-negative score penalty from matching documents.
    Demote(f64),
    /// Exclude matching documents unconditionally (overrides `pin` and organic hits).
    Exclude,
}

/// Declarative merchandising rule persisted in `.silt` metadata or configured in a schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MerchandisingRule {
    /// Optional stable rule identifier (reported in `SearchResponse::applied_rules`; defaults to
    /// `"rule-<index>"` when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Optional query substring trigger (normalized before matching; `None` = always active).
    #[serde(default)]
    pub when_query_contains: Option<String>,
    /// Optional Algolia `ruleContexts` trigger: when non-empty, this rule fires only when at
    /// least one context matches `Query::rule_contexts`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contexts: Vec<String>,
    /// Target external document IDs affected by this rule (may be empty for pure `user_data` rules).
    #[serde(default)]
    pub external_ids: Vec<i64>,
    /// Action to apply when triggered (defaults to [`RuleAction::None`]).
    #[serde(default)]
    pub action: RuleAction,
    /// Optional custom JSON payload emitted in `SearchResponse::user_data` when triggered
    /// (powers `InstantSearch` `queryRuleCustomData` banners and promotions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_data: Option<serde_json::Value>,
}

impl MerchandisingRule {
    /// Validates that any numeric rule weights are finite.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if a rule contains a non-finite boost/demote weight.
    pub fn validate(&self) -> Result<()> {
        match self.action {
            RuleAction::Boost(v) | RuleAction::Demote(v) if !v.is_finite() => {
                Err(SiltError::InvalidFormat(
                    "merchandising rule boost/demote weight must be finite".to_owned(),
                ))
            }
            _ => Ok(()),
        }
    }
}

/// Evaluated query-time rule effects derived from index rules plus `query.exclude`.
#[derive(Debug, Default, Clone)]
pub struct EvaluatedRules {
    /// External IDs unconditionally excluded (overrides `pin` and organic hits).
    pub excluded_external_ids: HashSet<i64>,
    /// Additive rule boosts keyed by external ID.
    pub rule_boosts: HashMap<i64, f64>,
    /// Non-negative rule penalties keyed by external ID.
    pub rule_penalties: HashMap<i64, f64>,
    /// Ordered identifiers of rules triggered for this query (`appliedRules`).
    pub applied_rules: Vec<String>,
    /// Custom JSON payloads collected from triggered rules (`userData`).
    pub user_data: Vec<serde_json::Value>,
}

impl EvaluatedRules {
    /// Returns `true` if any active rule modifies candidate scores (`boost` or `demote`).
    #[must_use]
    pub fn has_score_modifiers(&self) -> bool {
        !self.rule_boosts.is_empty() || !self.rule_penalties.is_empty()
    }
}

/// Evaluates configured [`MerchandisingRule`]s against `normalized_q` with rules enabled and empty
/// `rule_contexts`, merging `query_excludes`.
#[must_use]
pub fn evaluate_rules(
    rules: &[MerchandisingRule],
    normalized_q: &str,
    query_excludes: &[i64],
) -> EvaluatedRules {
    evaluate_rules_with_options(rules, normalized_q, query_excludes, true, &[])
}

/// Evaluates configured [`MerchandisingRule`]s against `normalized_q`, `enable_rules`, and
/// `rule_contexts`, collecting score modifiers, exclusions, `applied_rules`, and `user_data`.
#[must_use]
pub fn evaluate_rules_with_options(
    rules: &[MerchandisingRule],
    normalized_q: &str,
    query_excludes: &[i64],
    enable_rules: bool,
    rule_contexts: &[String],
) -> EvaluatedRules {
    let is_triggered = |_, rule: &MerchandisingRule| {
        let needle = rule.when_query_contains.as_deref();
        needle.is_none_or(|needle| normalized_q.contains(&normalize_text(needle)))
    };
    evaluate_triggered_rules(
        rules,
        is_triggered,
        query_excludes,
        enable_rules,
        rule_contexts,
    )
}

/// Normalized `when_query_contains` of all rules of an index. Normalizing them takes much longer than
/// looking for them in a query, so an index does it once.
#[derive(Debug)]
pub(crate) struct RuleTriggers(Vec<Option<String>>);

impl RuleTriggers {
    pub(crate) fn new(rules: &[MerchandisingRule]) -> Self {
        let needles = rules.iter().map(|rule| rule.when_query_contains.as_deref());
        Self(needles.map(|needle| needle.map(normalize_text)).collect())
    }

    /// Returns whether the text of a query triggers the rule at `idx`.
    fn matches(&self, idx: usize, normalized_q: &str) -> bool {
        self.0.get(idx).is_some_and(|needle| {
            (needle.as_deref()).is_none_or(|needle| normalized_q.contains(needle))
        })
    }
}

/// Same as [`evaluate_rules_with_options`] for `rules` with these `triggers`.
pub(crate) fn evaluate_rules_with_triggers(
    rules: &[MerchandisingRule],
    triggers: &RuleTriggers,
    normalized_q: &str,
    query: &Query,
) -> EvaluatedRules {
    evaluate_triggered_rules(
        rules,
        |idx, _| triggers.matches(idx, normalized_q),
        &query.exclude,
        query.enable_rules,
        &query.rule_contexts,
    )
}

fn evaluate_triggered_rules(
    rules: &[MerchandisingRule],
    is_triggered: impl Fn(usize, &MerchandisingRule) -> bool,
    query_excludes: &[i64],
    enable_rules: bool,
    rule_contexts: &[String],
) -> EvaluatedRules {
    let excluded_external_ids: HashSet<i64> = query_excludes.iter().copied().collect();
    if !enable_rules {
        return EvaluatedRules {
            excluded_external_ids,
            rule_boosts: HashMap::new(),
            rule_penalties: HashMap::new(),
            applied_rules: Vec::new(),
            user_data: Vec::new(),
        };
    }

    let mut excluded_external_ids = excluded_external_ids;
    let mut rule_boosts: HashMap<i64, f64> = HashMap::new();
    let mut rule_penalties: HashMap<i64, f64> = HashMap::new();
    let mut applied_rules = Vec::new();
    let mut user_data = Vec::new();

    for (idx, rule) in rules.iter().enumerate() {
        let query_matches = is_triggered(idx, rule);
        let context_matches = rule.contexts.is_empty()
            || rule
                .contexts
                .iter()
                .any(|ctx| rule_contexts.iter().any(|req_ctx| req_ctx == ctx));
        if !query_matches || !context_matches {
            continue;
        }

        let rule_id = rule.id.clone().unwrap_or_else(|| format!("rule-{idx}"));
        applied_rules.push(rule_id);
        if let Some(ud) = &rule.user_data {
            user_data.push(ud.clone());
        }

        for &ext_id in &rule.external_ids {
            match rule.action {
                RuleAction::None => {}
                RuleAction::Boost(v) => {
                    let entry = rule_boosts.entry(ext_id).or_insert(0.0);
                    *entry += v;
                }
                RuleAction::Demote(v) => {
                    let entry = rule_penalties.entry(ext_id).or_insert(0.0);
                    *entry += v.max(0.0);
                }
                RuleAction::Exclude => {
                    excluded_external_ids.insert(ext_id);
                }
            }
        }
    }

    EvaluatedRules {
        excluded_external_ids,
        rule_boosts,
        rule_penalties,
        applied_rules,
        user_data,
    }
}

/// Parses `query.affinity` keys (`"<field>:<value>" -> weight`) into structured tuples.
///
/// # Errors
/// Returns [`SiltError::InvalidQuery`] if any affinity key is malformed.
pub fn parse_affinity_entries(
    map: &std::collections::BTreeMap<String, f64>,
) -> Result<Vec<(&str, i64, f64)>> {
    let mut parsed = Vec::with_capacity(map.len());
    for (key, &weight) in map {
        let (field, val) = parse_affinity_key(key)?;
        parsed.push((field, val, weight));
    }
    Ok(parsed)
}

/// Reorders organic candidates to enforce `div.max_per_window` per facet value within the top
/// `div.window` organic slots, deferring excess candidates after the window in original order.
///
/// # Errors
/// Propagates any error returned by `facet_lookup`.
pub fn apply_organic_diversity<T, F>(
    organic: Vec<T>,
    div: &DiversityConfig,
    mut facet_lookup: F,
) -> Result<Vec<T>>
where
    F: FnMut(&T) -> Result<Option<i64>>,
{
    if div.window == 0 {
        return Ok(organic);
    }

    let mut selected = Vec::with_capacity(organic.len());
    let mut deferred = Vec::new();
    let mut counts: HashMap<i64, usize> = HashMap::new();

    for cand in organic {
        if selected.len() < div.window
            && let Some(val) = facet_lookup(&cand)?
        {
            let count = counts.entry(val).or_insert(0);
            if *count >= div.max_per_window {
                deferred.push(cand);
                continue;
            }
            *count = count.saturating_add(1);
        }
        selected.push(cand);
    }

    selected.extend(deferred);
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boost_norm_log1p_and_linear() {
        assert!((BoostNorm::Log1p.apply(-5.0) - 0.0).abs() <= f64::EPSILON);
        assert!((BoostNorm::Log1p.apply(9.0) - 10.0_f64.ln()).abs() <= 1e-12);
        assert!((BoostNorm::Linear.apply(0.85) - 0.85).abs() <= f64::EPSILON);
    }

    #[test]
    fn diversity_defers_excess_items_beyond_window() {
        let items = vec![(1, 10_i64), (2, 10), (3, 10), (4, 20), (5, 20)];
        let div = DiversityConfig {
            field: "brand_id".to_owned(),
            max_per_window: 2,
            window: 4,
        };
        let reordered = apply_organic_diversity(items, &div, |&(_, b)| Ok(Some(b))).unwrap();
        let ids: Vec<i32> = reordered.into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, vec![1, 2, 4, 5, 3]);
    }
}
