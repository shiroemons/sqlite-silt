#![forbid(unsafe_code)]
//! Facet buckets, rating counts and numeric statistics over the matching documents.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use roaring::RoaringBitmap;

use super::{Index, MatchSummary, RuntimeFastColumn};
use crate::error::Result;
use crate::facets::FacetValues;
use crate::filter::visit_elements;
use crate::format::ColumnKind;
use crate::query::{FacetBucket, FacetSortOrder, FacetStats, Query, RatingFacetSpec};
use crate::text::{normalize_into, normalize_text};
use crate::types::{DocId, FieldId, i64_to_f64, to_index, u64_to_f64};

struct FacetQuery {
    needle: String,
    verbatim_ascii: bool,
    normalized: String,
}

impl FacetQuery {
    fn new(query: &str) -> Option<Self> {
        let needle = normalize_text(query.trim());
        // Case folding only changes ASCII letters. A normalized needle with
        // none of those letters can search an ASCII label verbatim.
        let verbatim_ascii = !needle.bytes().any(|b| b.is_ascii_lowercase());
        (!needle.is_empty()).then_some(Self {
            needle,
            verbatim_ascii,
            normalized: String::new(),
        })
    }

    fn matches(&mut self, label: Option<&str>, key: i64) -> Result<bool> {
        let haystack = match label {
            Some(label) if self.verbatim_ascii && label.is_ascii() => label,
            Some(label) => {
                normalize_into(label, &mut self.normalized);
                &self.normalized
            }
            None => {
                self.normalized.clear();
                write!(self.normalized, "{key}").map_err(std::io::Error::other)?;
                &self.normalized
            }
        };
        Ok(haystack.contains(&self.needle))
    }
}

/// Matching documents that are counted for one facet value after another.
struct MatchedDocs<'a> {
    docs: &'a RoaringBitmap,
    doc_count: u32,
    /// One bit per document, set up for the first value that needs them.
    bits: Option<Vec<u64>>,
}

impl MatchedDocs<'_> {
    /// Returns how many of the documents have the facet value of `value`, which is one of `values`.
    fn count_in(&mut self, value: &RoaringBitmap, values: usize) -> u64 {
        // Two lists have to be compared in full, no matter how short one of them is. The bitmap of many
        // documents needs no such comparison, but takes time to find for every 65,536 of them.
        let docs = u64::from(self.doc_count);
        let short = value.len() < self.docs.len() / 4;
        let sparse = self.docs.len() < docs / 16 || value.len() < docs / 4_096;
        // Setting up the bits takes about as long as this many comparisons.
        let many = u64::try_from(values).unwrap_or(u64::MAX) > self.docs.len() / 128;
        if !(short && sparse && many) {
            return self.docs.intersection_len(value);
        }
        let bits = self.bits.get_or_insert_with(|| {
            let mut bits = vec![0_u64; to_index(self.doc_count.div_ceil(64))];
            self.docs.iter().for_each(|raw_id| {
                if let Some(word) = bits.get_mut(to_index(raw_id >> 6)) {
                    *word |= 1 << (raw_id & 63);
                }
            });
            bits
        });
        value.iter().fold(0, |count: u64, raw_id| {
            let word = bits.get(to_index(raw_id >> 6)).copied().unwrap_or(0);
            count.saturating_add((word >> (raw_id & 63)) & 1)
        })
    }
}

impl Index {
    /// Calls `visit` with every document of `docs` and its value in `col`, in document order.
    ///
    /// Like [`crate::filter::ColumnTest::retain`], resolves the value type once per column.
    fn for_each_value(
        &self,
        col: RuntimeFastColumn,
        docs: &RoaringBitmap,
        mut visit: impl FnMut(DocId, f64),
    ) -> Result<()> {
        let column = col.range.slice(self.backing.as_bytes())?;
        match col.kind {
            ColumnKind::I64 => visit_elements(column, docs, |doc_id, raw| {
                visit(doc_id, i64_to_f64(i64::from_le_bytes(raw)));
            }),
            ColumnKind::U32 => visit_elements(column, docs, |doc_id, raw| {
                visit(doc_id, f64::from(u32::from_le_bytes(raw)));
            }),
            ColumnKind::U16 => visit_elements(column, docs, |doc_id, raw| {
                visit(doc_id, f64::from(u16::from_le_bytes(raw)));
            }),
            ColumnKind::U8 => visit_elements(column, docs, |doc_id, [raw]| {
                visit(doc_id, f64::from(raw));
            }),
            ColumnKind::F32 => visit_elements(column, docs, |doc_id, raw| {
                visit(doc_id, f64::from(f32::from_le_bytes(raw)));
            }),
            ColumnKind::F64 => visit_elements(column, docs, |doc_id, raw| {
                visit(doc_id, f64::from_le_bytes(raw));
            }),
        }
    }

    pub(super) fn summarize(&self, matched: &RoaringBitmap, query: &Query) -> Result<MatchSummary> {
        Ok(MatchSummary {
            total_hits: matched.len(),
            facets: self.compute_facets(
                matched,
                &query.facets,
                query.facet_limit,
                query.facet_query.as_deref(),
                query.sort_facet_values_by,
            )?,
            facets_stats: self.compute_facets_stats(matched, &query.facet_stats)?,
            rating_facets: self.compute_rating_facets(matched, &query.rating_facets)?,
        })
    }

    /// Estimates what intersecting `matched_docs` documents with the bitmaps of `values` facet values
    /// costs, in document reads.
    ///
    /// Sparse results are stored as sorted lists and have to be merged with the list of every value.
    /// Otherwise the bitmaps decide, whose cost stops growing once they become lists as well.
    pub(super) fn bitmap_intersection_cost(&self, matched_docs: u64, values: usize) -> u64 {
        let docs = u64::from(self.header.doc_count);
        let values = u64::try_from(values).unwrap_or(u64::MAX);
        let lists = matched_docs < docs / 16 && values > 16;
        let intersect = if lists {
            values.saturating_mul(matched_docs).saturating_add(docs) / 2
        } else {
            values.saturating_mul(docs / 512).min(docs / 4)
        };
        intersect.saturating_add(values.saturating_mul(32))
    }

    /// Counts `matched` per facet value with one read per document, or returns `None` when
    /// intersecting it with the bitmap of every value is the better choice.
    fn count_by_ordinal(
        &self,
        matched: &RoaringBitmap,
        field_id: FieldId,
        values: usize,
    ) -> Result<Option<Vec<u32>>> {
        let saving = self
            .bitmap_intersection_cost(matched.len(), values)
            .saturating_sub(matched.len());
        if saving == 0 || matched.len() == u64::from(self.header.doc_count) {
            return Ok(None);
        }
        let facets_sec = self.facets_section_slice()?;
        let Some(ordinals) =
            self.facet_store
                .ordinals(facets_sec, field_id, self.header.doc_count, saving)
        else {
            return Ok(None);
        };
        ordinals.count(matched, values).map(Some)
    }

    /// Numeric keys sort differently from their decimal strings. Older dictionaries
    /// can also use non-lexical IDs, and missing labels fall back to decimal strings.
    fn labels_in_key_order(&self, field: &str, entries: &FacetValues) -> bool {
        let Some(labels) = self.labels(field) else {
            return false;
        };
        !self.unsorted_facet_labels.contains_key(field)
            && entries
                .iter()
                .next()
                .is_some_and(|first| first.value_key >= 0)
            && entries.iter().next_back().is_some_and(|last| {
                usize::try_from(last.value_key).is_ok_and(|key| key < labels.len())
            })
    }

    fn compute_facets(
        &self,
        matched: &RoaringBitmap,
        requested: &[String],
        facet_limit: usize,
        facet_query: Option<&str>,
        sort_by: FacetSortOrder,
    ) -> Result<BTreeMap<String, Vec<FacetBucket>>> {
        let mut out = BTreeMap::new();
        if requested.is_empty() {
            return Ok(out);
        }
        let facets_sec = self.facets_section_slice()?;
        let matches_all_docs = matched.len() == u64::from(self.header.doc_count);
        let mut label_filter = facet_query.and_then(FacetQuery::new);
        let mut matched_docs = MatchedDocs {
            docs: matched,
            doc_count: self.header.doc_count,
            bits: None,
        };

        for field_name in requested {
            if out.contains_key(field_name) {
                continue;
            }
            if facet_limit == 0 || matched.is_empty() {
                out.insert(field_name.clone(), Vec::new());
                continue;
            }
            let mut counted = Vec::new();
            let dict = self.labels(field_name);
            if let Some(&field_id) = self.facet_name_to_id.get(field_name)
                && let Some(entries) = self.facet_store.values(field_id)
            {
                // A label search may touch only a handful of bitmaps. Do not fault in
                // every payload just to decide whether the scan can end early.
                let singletons = if label_filter.is_some() {
                    self.facet_store.known_singletons(field_id)
                } else {
                    self.facet_store
                        .all_singletons(facets_sec, field_id, self.header.doc_count)
                };
                // All nonzero counts tie for singleton values. The directory's ascending
                // key order breaks those ties even after filtering by document or label.
                let in_order = match sort_by {
                    FacetSortOrder::Count => singletons,
                    FacetSortOrder::Alpha => self.labels_in_key_order(field_name, entries),
                };
                let buffer_limit = facet_buffer_limit(facet_limit);
                let counts = if singletons {
                    None
                } else {
                    self.count_by_ordinal(matched, field_id, entries.len())?
                };
                for (idx, entry) in entries.iter().enumerate() {
                    let known_count = counts.as_ref().and_then(|counts| counts.get(idx)).copied();
                    if known_count == Some(0) {
                        continue;
                    }
                    let label = dict.and_then(|labels| {
                        usize::try_from(entry.value_key)
                            .ok()
                            .and_then(|idx| labels.get(idx))
                    });
                    if let Some(filter) = &mut label_filter
                        && !filter.matches(label, entry.value_key)?
                    {
                        continue;
                    }
                    let count = if let Some(count) = known_count.map(u64::from) {
                        count
                    } else if singletons && matches_all_docs {
                        1
                    } else if let Some(doc) = entry.singleton_doc(facets_sec) {
                        u64::from(matches_all_docs || matched.contains(doc.as_u32()))
                    } else if matches_all_docs {
                        entry.bitmap(facets_sec)?.len()
                    } else {
                        matched_docs.count_in(entry.bitmap(facets_sec)?, entries.len())
                    };
                    if count > 0 && !(in_order && counted.len() == facet_limit) {
                        counted.push(CountedFacetValue {
                            value: entry.value_key,
                            label,
                            count,
                        });
                        if singletons && in_order && counted.len() == facet_limit {
                            break;
                        }
                        if counted.len() == buffer_limit {
                            retain_top_values(&mut counted, sort_by, facet_limit);
                        }
                    }
                }
            }
            out.insert(
                field_name.clone(),
                top_facet_buckets(counted, sort_by, facet_limit),
            );
        }

        Ok(out)
    }

    fn compute_rating_facets(
        &self,
        matched: &RoaringBitmap,
        specs: &[RatingFacetSpec],
    ) -> Result<BTreeMap<String, Vec<FacetBucket>>> {
        let mut out = BTreeMap::new();
        if specs.is_empty() {
            return Ok(out);
        }
        if matched.is_empty() {
            return Ok(empty_rating_facet_map(specs));
        }
        let facets_sec = self.facets_section_slice()?;

        for spec in specs {
            let max_stars = usize::try_from(spec.max).unwrap_or(5);
            let mut counts = vec![0_u64; max_stars];

            if let Some(&col) = self.fast_columns.get(&spec.field) {
                let highest = f64::from(spec.max);
                self.for_each_value(col, matched, |_, value| {
                    if value.is_finite() && value >= 1.0 {
                        #[expect(
                            clippy::cast_possible_truncation,
                            clippy::cast_sign_loss,
                            reason = "the value is at least one and at most `spec.max`"
                        )]
                        let stars = value.min(highest) as usize;
                        if let Some(slot) = counts.get_mut(stars.saturating_sub(1)) {
                            *slot = slot.saturating_add(1);
                        }
                    }
                })?;
                // A value also counts for every threshold below the highest one it reaches.
                let mut reached = 0_u64;
                for slot in counts.iter_mut().rev() {
                    reached = reached.saturating_add(*slot);
                    *slot = reached;
                }
            } else if !self.metadata.facet_dictionaries.contains_key(&spec.field)
                && let Some(&field_id) = self.facet_name_to_id.get(&spec.field)
            {
                self.facet_store.count_ratings(
                    facets_sec,
                    field_id,
                    self.doc_count(),
                    matched,
                    &mut counts,
                )?;
            }

            let mut buckets = Vec::with_capacity(max_stars);
            for (idx, count) in counts.into_iter().enumerate() {
                if count > 0 {
                    let star = i64::try_from(idx.saturating_add(1)).unwrap_or(i64::MAX);
                    buckets.push(FacetBucket {
                        value: star,
                        label: None,
                        count,
                    });
                }
            }
            out.insert(spec.field.clone(), buckets);
        }

        Ok(out)
    }

    fn compute_facets_stats(
        &self,
        matched: &RoaringBitmap,
        requested: &[String],
    ) -> Result<BTreeMap<String, FacetStats>> {
        let mut out = BTreeMap::new();
        if requested.is_empty() || matched.is_empty() {
            return Ok(out);
        }

        let target_fields: Vec<String> = if requested.iter().any(|f| f == "*") {
            self.fast_field_names()
        } else {
            let mut dedup = BTreeSet::new();
            for field in requested {
                if !field.starts_with("__") && self.fast_columns.contains_key(field) {
                    dedup.insert(field.clone());
                }
            }
            dedup.into_iter().collect()
        };

        if target_fields.is_empty() {
            return Ok(out);
        }

        for field_name in target_fields {
            let Some(&col) = self.fast_columns.get(&field_name) else {
                continue;
            };

            let mut min_v = f64::INFINITY;
            let mut max_v = f64::NEG_INFINITY;
            let mut sum = 0.0_f64;
            let mut count = 0_u64;

            self.for_each_value(col, matched, |_, value| {
                if value.is_finite() {
                    min_v = min_v.min(value);
                    max_v = max_v.max(value);
                    sum += value;
                    count = count.saturating_add(1);
                }
            })?;

            if count > 0 && min_v.is_finite() && max_v.is_finite() {
                out.insert(
                    field_name,
                    FacetStats {
                        min: min_v,
                        max: max_v,
                        avg: sum / u64_to_f64(count),
                        sum,
                    },
                );
            }
        }

        Ok(out)
    }
}

pub(super) fn empty_rating_facet_map(
    specs: &[RatingFacetSpec],
) -> BTreeMap<String, Vec<FacetBucket>> {
    let mut out = BTreeMap::new();
    for spec in specs {
        out.insert(spec.field.clone(), Vec::new());
    }
    out
}

/// Facet value with matching documents, not yet known to be among those returned.
pub(super) struct CountedFacetValue<'a> {
    value: i64,
    label: Option<&'a str>,
    count: u64,
}

/// Each batch can drop everything below the current top values. A small minimum
/// amortizes selection when a query only asks for a handful of buckets.
pub(super) fn facet_buffer_limit(limit: usize) -> usize {
    limit.saturating_mul(2).max(128)
}

fn count_order(a: &CountedFacetValue<'_>, b: &CountedFacetValue<'_>) -> std::cmp::Ordering {
    b.count.cmp(&a.count).then_with(|| a.value.cmp(&b.value))
}

fn retain_top_values(
    counted: &mut Vec<CountedFacetValue<'_>>,
    sort_by: FacetSortOrder,
    limit: usize,
) {
    match sort_by {
        FacetSortOrder::Count => {
            if limit < counted.len() {
                counted.select_nth_unstable_by(limit, count_order);
            }
        }
        FacetSortOrder::Alpha => {
            counted.sort_by_cached_key(|item| {
                let name = item
                    .label
                    .map_or_else(|| Cow::Owned(item.value.to_string()), Cow::Borrowed);
                (name, item.value)
            });
        }
    }
    counted.truncate(limit);
}

fn top_facet_buckets(
    mut counted: Vec<CountedFacetValue<'_>>,
    sort_by: FacetSortOrder,
    limit: usize,
) -> Vec<FacetBucket> {
    retain_top_values(&mut counted, sort_by, limit);
    if sort_by == FacetSortOrder::Count {
        counted.sort_unstable_by(count_order);
    }
    counted
        .into_iter()
        .map(|item| FacetBucket {
            value: item.value,
            label: item.label.map(str::to_owned),
            count: item.count,
        })
        .collect()
}
