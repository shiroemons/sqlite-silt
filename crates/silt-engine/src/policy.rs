#![forbid(unsafe_code)]
//! Policies in the form that applications write them: JSON, or a few limits on top of a preset.
//!
//! Every way to search from another language gets its [`SearchPolicy`] from here, so that the same JSON
//! means the same everywhere.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::error::{Result, SiltError};
use crate::index::{Index, IndexInfo, SearchScratch};
use crate::query::{SearchPolicy, SearchResponse};

/// Limits on how far callers can page. They depend on each other, so
/// [`SearchPolicy::with_page_limits`] sets those that are `None` to fit the others.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PageLimits {
    /// [`SearchPolicy::max_limit`].
    pub max_limit: Option<usize>,
    /// [`SearchPolicy::max_offset`].
    pub max_offset: Option<usize>,
    /// [`SearchPolicy::max_total_window`].
    pub max_total_window: Option<usize>,
    /// [`SearchPolicy::max_candidate_limit`].
    pub max_candidate_limit: Option<usize>,
}

/// The policy that the JSON of another one starts from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Preset {
    #[default]
    Default,
    StrictPublic,
}

/// Reads a value that is there. `Option` alone would take `null` for one that is not.
fn given<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

/// Defines [`PolicyJson`] with the limits and permissions of a [`SearchPolicy`].
macro_rules! define_policy_json {
    ($($key:ident: $kind:ty,)+) => {
        /// The JSON of a policy, which tells what is there from what is left out.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct PolicyJson {
            #[serde(default, deserialize_with = "given")]
            preset: Option<Preset>,
            #[serde(default, deserialize_with = "given")]
            allow_all_attributes: Option<bool>,
            #[serde(default)]
            allowed_attributes: Option<Vec<String>>,
            #[serde(default)]
            allowed_query_attributes: Option<Vec<String>>,
            $(#[serde(default, deserialize_with = "given")] $key: Option<$kind>,)+
        }

        impl PolicyJson {
            /// Replaces the parts of `policy` that are there.
            fn set_in(self, policy: &mut SearchPolicy) {
                policy.allowed_attributes = self.allowed_attributes;
                policy.allowed_query_attributes = self.allowed_query_attributes;
                $(
                    if let Some(value) = self.$key {
                        policy.$key = value;
                    }
                )+
            }
        }
    };
}

define_policy_json! {
    max_query_bytes: usize,
    max_query_tokens: usize,
    max_limit: usize,
    max_offset: usize,
    max_total_window: usize,
    max_candidate_limit: usize,
    max_facet_limit: usize,
    max_facets: usize,
    max_filters: usize,
    max_filter_values: usize,
    max_pin_ids: usize,
    max_exclude_ids: usize,
    max_sorts: usize,
    max_boosts: usize,
    max_polygon_vertices: usize,
    allow_empty_query: bool,
    allow_explain: bool,
    allow_custom_highlight_tags: bool,
}

impl PolicyJson {
    fn parse(json: &str) -> Result<Self> {
        check_is_object(json)?;
        serde_json::from_slice(json.as_bytes()).map_err(|err| parse_error(&err))
    }

    /// Checks that whoever wrote this decided which attributes callers may see.
    fn check_attributes(&self) -> Result<()> {
        let is_strict = self.preset == Some(Preset::StrictPublic);
        match (&self.allowed_attributes, self.allow_all_attributes) {
            (Some(_), Some(true)) => Err(invalid(
                "allow_all_attributes contradicts allowed_attributes",
            )),
            (None, Some(false)) => Err(invalid(
                "allow_all_attributes is false, so allowed_attributes has to list the public attributes",
            )),
            (None, None) if is_strict => Err(invalid(
                "the preset strict-public needs allowed_attributes, or allow_all_attributes if every attribute is public",
            )),
            _ => Ok(()),
        }
    }

    const fn page_limits(&self) -> PageLimits {
        PageLimits {
            max_limit: self.max_limit,
            max_offset: self.max_offset,
            max_total_window: self.max_total_window,
            max_candidate_limit: self.max_candidate_limit,
        }
    }

    fn into_policy(self, fits_page_limits: bool) -> Result<SearchPolicy> {
        self.check_attributes()?;
        let mut policy = match self.preset.unwrap_or_default() {
            Preset::Default => SearchPolicy::default(),
            Preset::StrictPublic => SearchPolicy::strict_public(),
        };
        if fits_page_limits {
            policy = policy.with_page_limits(self.page_limits());
        }
        self.set_in(&mut policy);
        policy.validate()?;
        Ok(policy)
    }
}

impl SearchPolicy {
    /// Sets the limits that `limits` has, and fits those that it leaves out to them.
    ///
    /// The window reaches as far as the largest offset, and no less than one full page. The candidate
    /// pool covers the window, because pages past the pool are empty.
    #[must_use]
    pub fn with_page_limits(mut self, limits: PageLimits) -> Self {
        self.max_limit = limits.max_limit.unwrap_or(self.max_limit);
        let window = limits.max_offset.unwrap_or(self.max_total_window);
        self.max_offset = limits.max_offset.unwrap_or(self.max_offset);
        self.max_total_window = limits
            .max_total_window
            .unwrap_or_else(|| window.max(self.max_limit));
        self.max_candidate_limit = limits
            .max_candidate_limit
            .unwrap_or_else(|| self.max_candidate_limit.max(self.max_total_window));
        self
    }

    /// Parses a [`SearchPolicy`] from JSON, which has the names of its fields as keys.
    ///
    /// Everything it leaves out comes from its `preset`: `"default"` for [`Self::default`], or
    /// `"strict-public"` for [`Self::strict_public`]. A strict policy has to have `allowed_attributes`,
    /// or `"allow_all_attributes": true`.
    ///
    /// JSON without a `preset` leaves limits alone that do not fit each other, and `null` stands for no
    /// attribute list. Applications rely on both. New ones should use [`Self::from_strict_json_str`].
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if the JSON is malformed or has an unknown key, or if the
    /// policy is not [valid](Self::validate).
    pub fn from_json_str(input: &str) -> Result<Self> {
        let json = PolicyJson::parse(input)?;
        let has_preset = json.preset.is_some();
        json.into_policy(has_preset)
    }

    /// Like [`Self::from_json_str`], but refuses `null`, which is what a mistake in an application
    /// looks like here, and always fits limits to each other as [`Self::with_page_limits`] does.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] in the same cases, and if a value is `null`.
    pub fn from_strict_json_str(input: &str) -> Result<Self> {
        check_is_object(input)?;
        let values: BTreeMap<String, Value> =
            serde_json::from_slice(input.as_bytes()).map_err(|err| parse_error(&err))?;
        if let Some((key, _)) = values.iter().find(|(_, value)| value.is_null()) {
            return Err(invalid(&format!(
                "{key} is null: leave it out if it has no value"
            )));
        }
        PolicyJson::parse(input)?.into_policy(true)
    }
}

impl Index {
    /// Runs the query in `query_json` as far as the policy in `policy_json` allows it.
    ///
    /// The query gets the [defaults of this index](Self::query_from_json_with_policy), and the policy
    /// is parsed with [`SearchPolicy::from_strict_json_str`]. This is the one function behind the
    /// searches with a policy in other languages.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if the policy or the query is not valid, or if the policy
    /// refuses the query, and [`SiltError::InvalidFormat`] if on-disk structures are corrupted.
    pub fn search_json_with_policy(
        &self,
        query_json: &str,
        policy_json: &str,
        scratch: &mut SearchScratch,
    ) -> Result<SearchResponse> {
        let policy = SearchPolicy::from_strict_json_str(policy_json)?;
        let query = self.query_from_json_with_policy(query_json, &policy)?;
        self.search_with_policy_and_scratch(&query, &policy, scratch)
    }

    /// Returns what callers under the policy in `policy_json` may know about this index.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if the policy is not valid.
    pub fn info_for_policy_json(&self, policy_json: &str) -> Result<PolicyInfo> {
        let policy = SearchPolicy::from_strict_json_str(policy_json)?;
        Ok(PolicyInfo {
            info: self.info_with_policy(&policy),
            policy,
        })
    }
}

/// What callers under a policy may know about an index.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PolicyInfo {
    /// The information without the attributes that the policy hides.
    pub info: IndexInfo,
    /// The policy with every limit, including those that its JSON left out.
    pub policy: SearchPolicy,
}

/// A list would be read as the values of the first keys, and `[]` as a policy without any.
fn check_is_object(json: &str) -> Result<()> {
    if json.trim_start().starts_with('{') {
        return Ok(());
    }
    Err(invalid("expected a JSON object"))
}

fn invalid(message: &str) -> SiltError {
    SiltError::InvalidQuery(format!("search policy: {message}"))
}

fn parse_error(err: &serde_json::Error) -> SiltError {
    SiltError::InvalidQuery(format!("policy JSON parse error: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(result: Result<SearchPolicy>) -> String {
        result.map_or_else(|err| err.to_string(), |policy| format!("{policy:?}"))
    }

    #[test]
    fn json_can_start_from_a_preset() -> Result<()> {
        let default = SearchPolicy::default();
        for json in ["{}", r#" { "preset": "default" } "#] {
            assert_eq!(SearchPolicy::from_strict_json_str(json)?, default, "{json}");
            assert_eq!(SearchPolicy::from_json_str(json)?, default, "{json}");
        }

        let json = r#"{ "preset": "strict-public", "allowed_attributes": ["title"], "allow_empty_query": true }"#;
        let expected = SearchPolicy {
            allow_empty_query: true,
            ..SearchPolicy::strict_public().with_allowed_attributes(vec!["title".to_owned()])
        };
        assert_eq!(SearchPolicy::from_strict_json_str(json)?, expected);
        assert_eq!(SearchPolicy::from_json_str(json)?, expected);

        let json = r#"{ "preset": "strict-public", "allow_all_attributes": true }"#;
        let strict = SearchPolicy::strict_public();
        assert_eq!(SearchPolicy::from_strict_json_str(json)?, strict);
        Ok(())
    }

    #[test]
    fn json_that_could_make_everything_public_by_mistake_is_refused() {
        for (json, reason) in [
            ("", "expected a JSON object"),
            ("  ", "expected a JSON object"),
            ("null", "expected a JSON object"),
            ("undefined", "expected a JSON object"),
            ("[]", "expected a JSON object"),
            (r#""strict-public""#, "expected a JSON object"),
            (r#"{ "preset": "strict" }"#, "unknown variant `strict`"),
            (r#"{ "preset": "" }"#, "unknown variant"),
            (r#"{ "preset": null }"#, ""),
            (
                r#"{ "preset": "strict-public" }"#,
                "needs allowed_attributes",
            ),
            (r#"{ "allow_all_attributes": false }"#, "has to list"),
            (
                r#"{ "allow_all_attributes": true, "allowed_attributes": ["title"] }"#,
                "contradicts",
            ),
            (r#"{ "allow_all_attributes": null }"#, "null"),
            (r#"{ "max_limit": null }"#, "null"),
            (r#"{ "max_limit": 5, "max_limit": 500 }"#, "duplicate field"),
            (r#"{ "allowed_attribute": ["title"] }"#, "unknown field"),
            (r#"{ "allowed_attributes": [null] }"#, "null"),
        ] {
            for parse in [
                SearchPolicy::from_strict_json_str,
                SearchPolicy::from_json_str,
            ] {
                let message = message(parse(json));
                assert!(message.contains(reason), "{json}: {message}");
            }
        }
    }

    #[test]
    fn only_strict_json_refuses_null_as_an_attribute_list() -> Result<()> {
        let default = SearchPolicy::default();
        for key in ["allowed_attributes", "allowed_query_attributes"] {
            let json = format!(r#"{{ "{key}": null }}"#);
            assert_eq!(SearchPolicy::from_json_str(&json)?, default);
            let message = message(SearchPolicy::from_strict_json_str(&json));
            assert!(message.contains(&format!("{key} is null")), "{message}");
        }
        // This is not what a strict policy asks for either.
        let json = r#"{ "preset": "strict-public", "allowed_attributes": null }"#;
        assert!(SearchPolicy::from_json_str(json).is_err());
        Ok(())
    }

    #[test]
    fn page_limits_that_are_left_out_fit_the_others() -> Result<()> {
        let limits = |json: &str| -> Result<[usize; 4]> {
            let policy = SearchPolicy::from_strict_json_str(json)?;
            Ok([
                policy.max_limit,
                policy.max_offset,
                policy.max_total_window,
                policy.max_candidate_limit,
            ])
        };
        for (json, expected) in [
            (r#"{ "max_offset": 5000 }"#, [100, 5000, 5000, 5000]),
            (r#"{ "max_offset": 10 }"#, [100, 10, 100, 2000]),
            (r#"{ "max_limit": 1500 }"#, [1500, 1000, 1500, 2000]),
            (
                r#"{ "max_offset": 5000, "max_total_window": 1000 }"#,
                [100, 5000, 1000, 2000],
            ),
            (
                r#"{ "max_total_window": 5000, "max_candidate_limit": 300 }"#,
                [100, 1000, 5000, 300],
            ),
        ] {
            assert_eq!(limits(json)?, expected, "{json}");
        }
        // Applications have such policies already, and their searches have to go on as before.
        let policy = SearchPolicy::from_json_str(r#"{ "max_offset": 10 }"#)?;
        assert_eq!((policy.max_offset, policy.max_total_window), (10, 1000));
        Ok(())
    }

    #[test]
    fn a_policy_survives_its_own_json() -> Result<()> {
        let names = vec!["title".to_owned()];
        for policy in [
            SearchPolicy::default(),
            SearchPolicy::strict_public(),
            SearchPolicy::strict_public().with_allowed_attributes(Vec::new()),
            SearchPolicy {
                max_offset: 7,
                ..SearchPolicy::default().with_allowed_attributes(names)
            },
        ] {
            let json = serde_json::to_string(&policy)
                .map_err(|err| SiltError::InvalidFormat(err.to_string()))?;
            assert_eq!(SearchPolicy::from_strict_json_str(&json)?, policy, "{json}");
            assert_eq!(SearchPolicy::from_json_str(&json)?, policy, "{json}");
        }
        Ok(())
    }
}
