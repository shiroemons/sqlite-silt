#![forbid(unsafe_code)]
//! Stored field selection, highlights and snippets for search hits.

use std::collections::{BTreeMap, BTreeSet};

use super::{ExpandedGroup, Index, TermSource};
use crate::error::{Result, SiltError};
use crate::highlight::{
    DEFAULT_HIGHLIGHT_POST_TAG, DEFAULT_HIGHLIGHT_PRE_TAG, DEFAULT_SNIPPET_ELLIPSIS_TEXT,
    HighlightNode, HighlightPlan, JoinedMatch, PartialMatches, SnippetNode, SplitMatch,
    parse_snippet_attribute_spec,
};
use crate::query::{MatchKind, Query, SearchHit};
use crate::stored::{StoredDocsReader, parse_stored_fields};
use crate::types::DocId;

impl Index {
    /// Reads the stored field map for `doc_id` from the optional stored documents section.
    ///
    /// Returns `Ok(None)` when the index was built without stored fields.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if the stored document section or offsets are corrupt.
    pub fn read_stored_doc(
        &self,
        doc_id: DocId,
    ) -> Result<Option<BTreeMap<String, serde_json::Value>>> {
        let Some(mut stored) = self.stored_docs_reader()? else {
            return Ok(None);
        };
        if doc_id.as_u32() >= self.header.doc_count {
            return Err(SiltError::InvalidFormat(format!(
                "doc_id {} out of bounds",
                doc_id.as_u32()
            )));
        }
        parse_stored_fields(stored.json(doc_id)?, |_| true).map(Some)
    }

    pub(super) fn stored_docs_reader(&self) -> Result<Option<StoredDocsReader<'_>>> {
        self.stored_docs
            .map(|section| section.reader(self.backing.as_bytes(), self.header.doc_count))
            .transpose()
    }

    pub(super) fn populate_stored_and_highlights(
        &self,
        query: &Query,
        query_tokens: &[String],
        expanded_groups: &[ExpandedGroup],
        hits: &mut [SearchHit],
    ) -> Result<()> {
        if hits.is_empty() {
            return Ok(());
        }
        let Some(mut stored) = self.stored_docs_reader()? else {
            return Ok(());
        };
        let pre_tag = query
            .highlight_pre_tag
            .as_deref()
            .unwrap_or(DEFAULT_HIGHLIGHT_PRE_TAG);
        let post_tag = query
            .highlight_post_tag
            .as_deref()
            .unwrap_or(DEFAULT_HIGHLIGHT_POST_TAG);
        let ellipsis = query
            .snippet_ellipsis_text
            .as_deref()
            .unwrap_or(DEFAULT_SNIPPET_ELLIPSIS_TEXT);

        let snippet_spec = query
            .attributes_to_snippet
            .as_deref()
            .map(SnippetSelector::parse)
            .filter(|spec| !spec.is_empty_explicit());

        let mut plans = HighlightPlans::default();
        if query.highlight || snippet_spec.is_some() {
            plans.general = build_highlight_plan(query_tokens, expanded_groups, None);
            for field in self
                .metadata
                .text_fields
                .iter()
                .filter(|field| field.ascii_substring)
            {
                let mask = 1_u16 << field.id.as_u16();
                plans.by_field.insert(
                    &field.name,
                    build_highlight_plan(query_tokens, expanded_groups, Some(mask)),
                );
            }
        }

        let retrieve_spec = query
            .attributes_to_retrieve
            .as_deref()
            .map(AttributeSelector::parse);
        let highlight_spec = query
            .attributes_to_highlight
            .as_deref()
            .map(AttributeSelector::parse)
            .or_else(|| retrieve_spec.clone());

        let retrieves = |name: &str| {
            retrieve_spec
                .as_ref()
                .is_some_and(|spec| spec.includes_top_level(name))
        };
        let highlights = |name: &str| {
            query.highlight
                && highlight_spec
                    .as_ref()
                    .is_none_or(|spec| spec.reads_field(name))
        };
        let snippets = |name: &str| {
            snippet_spec
                .as_ref()
                .is_some_and(|spec| spec.reads_field(name))
        };

        for hit in hits {
            let mut doc_map = parse_stored_fields(stored.json(hit.doc_id)?, |name| {
                retrieves(name) || highlights(name) || snippets(name)
            })?;
            if query.highlight {
                let (highlighted, highlight_result) = build_hit_highlights(
                    &doc_map,
                    &plans,
                    highlight_spec.as_ref(),
                    pre_tag,
                    post_tag,
                );
                hit.highlights = Some(highlighted);
                hit.highlight_result = Some(highlight_result);
            }
            if let Some(ref spec) = snippet_spec {
                hit.snippet_result = Some(build_hit_snippets(
                    &doc_map, &plans, spec, pre_tag, post_tag, ellipsis,
                ));
            }
            if retrieve_spec.is_some() {
                if query.highlight || snippet_spec.is_some() {
                    doc_map.retain(|name, _| retrieves(name));
                }
                hit.fields = Some(doc_map);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct AttributeSelector {
    explicit_empty: bool,
    select_all: bool,
    includes: BTreeSet<String>,
    excludes: BTreeSet<String>,
    nested_includes: BTreeMap<String, Vec<String>>,
}

impl AttributeSelector {
    fn parse(raw: &[String]) -> Self {
        if raw.is_empty() {
            return Self {
                explicit_empty: true,
                select_all: false,
                includes: BTreeSet::new(),
                excludes: BTreeSet::new(),
                nested_includes: BTreeMap::new(),
            };
        }
        let mut select_all = false;
        let mut includes = BTreeSet::new();
        let mut excludes = BTreeSet::new();
        let mut nested_includes: BTreeMap<String, Vec<String>> = BTreeMap::new();

        for item in raw {
            if item == "*" {
                select_all = true;
            } else if let Some(excluded) = item.strip_prefix('-') {
                if !excluded.is_empty() {
                    excludes.insert(excluded.to_owned());
                }
            } else if let Some((root, rest)) = item.split_once('.') {
                // A stored field can have this name itself, such as a column with a path.
                includes.insert(item.clone());
                if !root.is_empty() && !rest.is_empty() {
                    nested_includes
                        .entry(root.to_owned())
                        .or_default()
                        .push(rest.to_owned());
                }
            } else if !item.is_empty() {
                includes.insert(item.clone());
            }
        }

        if includes.is_empty() && nested_includes.is_empty() && !excludes.is_empty() {
            select_all = true;
        }

        Self {
            explicit_empty: false,
            select_all,
            includes,
            excludes,
            nested_includes,
        }
    }

    const fn is_empty_explicit(&self) -> bool {
        self.explicit_empty
    }

    fn includes_top_level(&self, field: &str) -> bool {
        if self.excludes.contains(field) {
            return false;
        }
        self.select_all || self.includes.contains(field)
    }

    /// Returns `true` when this selector reads any part of `field`.
    fn reads_field(&self, field: &str) -> bool {
        self.includes_top_level(field)
            || (self.nested_includes.contains_key(field) && !self.excludes.contains(field))
    }

    fn nested_paths_for(&self, field: &str) -> Option<Vec<(&str, ())>> {
        if self.includes_top_level(field) || self.excludes.contains(field) {
            return None;
        }
        self.nested_includes
            .get(field)
            .map(|paths| paths.iter().map(|path| (path.as_str(), ())).collect())
    }
}

#[derive(Default)]
struct HighlightPlans<'a> {
    general: HighlightPlan,
    by_field: BTreeMap<&'a str, HighlightPlan>,
}

fn build_hit_highlights(
    doc_map: &BTreeMap<String, serde_json::Value>,
    plans: &HighlightPlans<'_>,
    highlight_spec: Option<&AttributeSelector>,
    pre_tag: &str,
    post_tag: &str,
) -> (BTreeMap<String, String>, BTreeMap<String, HighlightNode>) {
    let mut highlighted = BTreeMap::new();
    let mut highlight_result = BTreeMap::new();
    for (field, val) in doc_map {
        let highlight_plan = plans.by_field.get(field.as_str()).unwrap_or(&plans.general);
        if let Some(spec) = highlight_spec {
            if spec.is_empty_explicit() {
                continue;
            }
            if let Some(sub_paths) = spec.nested_paths_for(field) {
                if let Some(node) = select_nested(
                    val,
                    &sub_paths,
                    &|value, ()| highlight_plan.highlight_json_value(value, pre_tag, post_tag),
                    HighlightNode::Object,
                    HighlightNode::Array,
                ) {
                    highlight_result.insert(field.clone(), node);
                }
                continue;
            }
            if !spec.includes_top_level(field) {
                continue;
            }
        }
        if let Some(raw_str) = val.as_str() {
            let (text, result) =
                highlight_plan.highlight_text_and_field(raw_str, pre_tag, post_tag);
            highlighted.insert(field.clone(), text);
            highlight_result.insert(field.clone(), HighlightNode::Field(result));
        } else if let Some(node) = highlight_plan.highlight_json_value(val, pre_tag, post_tag) {
            highlight_result.insert(field.clone(), node);
        }
    }
    (highlighted, highlight_result)
}

fn build_hit_snippets(
    doc_map: &BTreeMap<String, serde_json::Value>,
    plans: &HighlightPlans<'_>,
    spec: &SnippetSelector,
    pre_tag: &str,
    post_tag: &str,
    ellipsis: &str,
) -> BTreeMap<String, SnippetNode> {
    let mut snippet_result = BTreeMap::new();
    for (field, val) in doc_map {
        let highlight_plan = plans.by_field.get(field.as_str()).unwrap_or(&plans.general);
        if let Some(sub_paths) = spec.nested_paths_for(field) {
            if let Some(node) = select_nested(
                val,
                &sub_paths,
                &|value, words| {
                    highlight_plan.snippet_json_value(value, words, pre_tag, post_tag, ellipsis)
                },
                SnippetNode::Object,
                SnippetNode::Array,
            ) {
                snippet_result.insert(field.clone(), node);
            }
            continue;
        }
        if let Some(max_words) = spec.words_for_top_level(field)
            && let Some(node) =
                highlight_plan.snippet_json_value(val, max_words, pre_tag, post_tag, ellipsis)
        {
            snippet_result.insert(field.clone(), node);
        }
    }
    snippet_result
}

// Visit paths with a common parent together so that deeper siblings never replace one another.
fn select_nested<T: Copy, N>(
    value: &serde_json::Value,
    paths: &[(&str, T)],
    leaf: &impl Fn(&serde_json::Value, T) -> Option<N>,
    object: fn(BTreeMap<String, N>) -> N,
    array: fn(Vec<N>) -> N,
) -> Option<N> {
    if let Some((_, option)) = paths.iter().rev().find(|(path, _)| path.is_empty()) {
        return leaf(value, *option);
    }
    if let Some(items) = value.as_array() {
        let children: Vec<_> = items
            .iter()
            .filter_map(|item| select_nested(item, paths, leaf, object, array))
            .collect();
        return (!children.is_empty()).then(|| array(children));
    }
    let map = value.as_object()?;
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for &(path, option) in paths {
        let (head, tail) = path.split_once('.').unwrap_or((path, ""));
        if !head.is_empty() && !path.ends_with('.') {
            groups.entry(head).or_default().push((tail, option));
        }
    }
    let mut children = BTreeMap::new();
    for (name, sub_paths) in groups {
        if let Some(child) = map.get(name)
            && let Some(node) = select_nested(child, &sub_paths, leaf, object, array)
        {
            children.insert(name.to_owned(), node);
        }
    }
    (!children.is_empty()).then(|| object(children))
}

#[derive(Debug, Clone)]
struct SnippetSelector {
    explicit_empty: bool,
    wildcard_words: Option<usize>,
    includes: BTreeMap<String, usize>,
    excludes: BTreeSet<String>,
    nested_includes: BTreeMap<String, Vec<(String, usize)>>,
}

impl SnippetSelector {
    fn parse(raw: &[String]) -> Self {
        if raw.is_empty() {
            return Self {
                explicit_empty: true,
                wildcard_words: None,
                includes: BTreeMap::new(),
                excludes: BTreeSet::new(),
                nested_includes: BTreeMap::new(),
            };
        }
        let mut wildcard_words = None;
        let mut includes = BTreeMap::new();
        let mut excludes = BTreeSet::new();
        let mut nested_includes: BTreeMap<String, Vec<(String, usize)>> = BTreeMap::new();

        for item in raw {
            let (attr_part, words) = parse_snippet_attribute_spec(item);
            if attr_part == "*" {
                wildcard_words = Some(words);
            } else if let Some(excluded) = attr_part.strip_prefix('-') {
                if !excluded.is_empty() {
                    excludes.insert(excluded.to_owned());
                }
            } else if let Some((root, rest)) = attr_part.split_once('.') {
                includes.insert(attr_part.to_owned(), words);
                if !root.is_empty() && !rest.is_empty() {
                    nested_includes
                        .entry(root.to_owned())
                        .or_default()
                        .push((rest.to_owned(), words));
                }
            } else if !attr_part.is_empty() {
                includes.insert(attr_part.to_owned(), words);
            }
        }

        Self {
            explicit_empty: false,
            wildcard_words,
            includes,
            excludes,
            nested_includes,
        }
    }

    const fn is_empty_explicit(&self) -> bool {
        self.explicit_empty
    }

    fn words_for_top_level(&self, field: &str) -> Option<usize> {
        if self.excludes.contains(field) {
            return None;
        }
        self.includes.get(field).copied().or(self.wildcard_words)
    }

    /// Returns `true` when this selector reads any part of `field`.
    fn reads_field(&self, field: &str) -> bool {
        self.words_for_top_level(field).is_some()
            || (self.nested_includes.contains_key(field) && !self.excludes.contains(field))
    }

    fn nested_paths_for(&self, field: &str) -> Option<Vec<(&str, usize)>> {
        if self.words_for_top_level(field).is_some() || self.excludes.contains(field) {
            return None;
        }
        self.nested_includes.get(field).map(|paths| {
            paths
                .iter()
                .map(|(path, words)| (path.as_str(), *words))
                .collect()
        })
    }
}

fn build_highlight_plan(
    query_tokens: &[String],
    expanded_groups: &[ExpandedGroup],
    substring_field: Option<u16>,
) -> HighlightPlan {
    let unique_query_tokens: BTreeSet<&str> = query_tokens.iter().map(String::as_str).collect();
    let mut plan = HighlightPlan::with_total_query_tokens(unique_query_tokens.len());
    for group in expanded_groups {
        let query_term = group.query_term.as_str();
        let mut exact_terms = Vec::new();
        let mut has_prefix_match = false;
        let mut partial = PartialMatches {
            exact_only: group.exact_only,
            only_whole_words: !group.allow_prefix,
            ..PartialMatches::default()
        };
        for item in &group.terms {
            if substring_field.is_some_and(|mask| mask & item.field_mask == 0) {
                continue;
            }
            match &item.source {
                TermSource::AsciiSubstring => {
                    partial.ascii_substring = substring_field.is_some();
                    continue;
                }
                TermSource::Token => {}
                // The joined token itself tells what to highlight, like a prefix does.
                TermSource::Joined => continue,
                TermSource::Split(word) => {
                    partial.split.push(SplitMatch {
                        parts: word.parts.clone(),
                        is_open: word.is_open,
                    });
                    continue;
                }
            }
            // Prefix and infix matches are highlighted through the query term itself, and usually
            // carry no term text.
            match item.matched.kind {
                MatchKind::Infix => {
                    partial.infix_prefix = Some(group.allow_prefix);
                    continue;
                }
                MatchKind::Prefix => {
                    has_prefix_match = true;
                    continue;
                }
                MatchKind::Exact
                | MatchKind::Spacing
                | MatchKind::Typo1
                | MatchKind::Typo2
                | MatchKind::Synonym => {}
            }
            let Some(term) = &item.matched.term else {
                continue;
            };
            if let Some(span) = item.matched.matched_chars {
                partial.typo_terms.insert(term.clone(), span);
            } else {
                exact_terms.push(term.clone());
            }
        }
        let prefix = (has_prefix_match && !query_term.is_empty()).then_some(query_term);
        let joined = group.joined.iter().map(|word| JoinedMatch {
            text: word.text.clone(),
            allow_prefix: word.options.allow_prefix,
            is_inside: word.is_inside,
        });
        partial.joined = joined.collect();
        plan.add_group(query_term, exact_terms, prefix, partial);
    }
    plan
}
