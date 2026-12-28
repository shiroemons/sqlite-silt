#![forbid(unsafe_code)]
//! Candidates of a search: what is known about each, how they compare, and which of them come first.
//!
//! Every document of an index can be a candidate. The collectors here take them one at a time and keep
//! only those that can still be part of the response, so that one search does not need memory for all.

use std::cmp::Ordering;

use roaring::RoaringBitmap;

use crate::error::Result;
use crate::facets::{FacetEntry, Ordinals};
use crate::filter::visit_docs;
use crate::format::ColumnKind;
use crate::query::SortOrder;
use crate::types::{DocId, to_index};

/// Fewest candidates that [`FirstCandidates`] collects before it drops some, so that a small limit does
/// not make it do that after every few of them.
const MIN_FIRST_BUFFER: usize = 1_024;

/// Same for [`FirstPerGroup`], which has to look at every group each time.
const MIN_GROUP_BUFFER: usize = 16_384;

/// Fewest places of a [`ValueNumbers`] table.
const MIN_PLACES: usize = 1_024;

/// Group of a candidate that [`FirstPerGroup`] is about to drop.
const DROPPED: u32 = u32::MAX;

/// Returns the size of a `Vec` that took `len` items one at a time.
fn grown_bytes<T>(len: usize) -> usize {
    let capacity = len.checked_next_power_of_two().unwrap_or(usize::MAX);
    capacity.saturating_mul(size_of::<T>())
}

/// Document that a search may return.
#[derive(Debug, Clone, Copy)]
pub(super) struct Candidate {
    pub(super) doc_id: DocId,
    /// Rounded distance from the center of the query in meters, or [`Self::NO_DISTANCE`].
    pub(super) distance: u32,
    pub(super) score: f64,
}

impl Candidate {
    /// Distance of a document without a location, and of all documents if the order does not depend on it.
    pub(super) const NO_DISTANCE: u32 = u32::MAX;
}

/// Values of a Fast Field column by document.
#[derive(Debug, Clone, Copy)]
pub(super) enum ColumnValues<'a> {
    I64(&'a [[u8; 8]]),
    U32(&'a [[u8; 4]]),
    U16(&'a [[u8; 2]]),
    U8(&'a [[u8; 1]]),
    F32(&'a [[u8; 4]]),
    F64(&'a [[u8; 8]]),
}

impl<'a> ColumnValues<'a> {
    pub(super) const fn new(kind: ColumnKind, column: &'a [u8]) -> Self {
        match kind {
            ColumnKind::I64 => Self::I64(column.as_chunks().0),
            ColumnKind::U32 => Self::U32(column.as_chunks().0),
            ColumnKind::U16 => Self::U16(column.as_chunks().0),
            ColumnKind::U8 => Self::U8(column.as_chunks().0),
            ColumnKind::F32 => Self::F32(column.as_chunks().0),
            ColumnKind::F64 => Self::F64(column.as_chunks().0),
        }
    }

    fn compare(self, a: DocId, b: DocId) -> Ordering {
        match self {
            Self::I64(values) => {
                let value = |doc_id| i64::from_le_bytes(value_at(values, doc_id));
                value(a).cmp(&value(b))
            }
            Self::U32(values) => {
                let value = |doc_id| u32::from_le_bytes(value_at(values, doc_id));
                value(a).cmp(&value(b))
            }
            Self::U16(values) => {
                let value = |doc_id| u16::from_le_bytes(value_at(values, doc_id));
                value(a).cmp(&value(b))
            }
            Self::U8(values) => value_at(values, a).cmp(&value_at(values, b)),
            Self::F32(values) => {
                let value = |doc_id| f64::from(f32::from_le_bytes(value_at(values, doc_id)));
                value(a).total_cmp(&value(b))
            }
            Self::F64(values) => {
                let value = |doc_id| f64::from_le_bytes(value_at(values, doc_id));
                value(a).total_cmp(&value(b))
            }
        }
    }

    /// Returns a number that `doc_id` shares exactly with the documents of the same value.
    fn key(self, doc_id: DocId) -> u64 {
        match self {
            Self::I64(values) => u64::from_le_bytes(value_at(values, doc_id)),
            Self::U32(values) => u32::from_le_bytes(value_at(values, doc_id)).into(),
            Self::U16(values) => u16::from_le_bytes(value_at(values, doc_id)).into(),
            Self::U8(values) => u8::from_le_bytes(value_at(values, doc_id)).into(),
            Self::F32(values) => {
                canonical_f64_bits(f32::from_le_bytes(value_at(values, doc_id)).into())
            }
            Self::F64(values) => canonical_f64_bits(f64::from_le_bytes(value_at(values, doc_id))),
        }
    }
}

/// Returns the bytes of the value of `doc_id`. Candidates are checked against the document count, so none
/// is past the end of a column.
fn value_at<const N: usize>(values: &[[u8; N]], doc_id: DocId) -> [u8; N] {
    values.get(doc_id.as_usize()).copied().unwrap_or([0; N])
}

/// What a sort clause compares.
#[derive(Debug, Clone, Copy)]
pub(super) enum SortValue<'a> {
    Score,
    Distance,
    Column(ColumnValues<'a>),
}

/// Order of candidates: by the sort clauses, then by score, then by document.
#[derive(Debug)]
pub(super) struct CandidateOrder<'a>(pub(super) Vec<(SortValue<'a>, SortOrder)>);

impl CandidateOrder<'_> {
    #[inline]
    pub(super) fn compare(&self, a: &Candidate, b: &Candidate) -> Ordering {
        // Most searches have no clauses, and sorting compares a lot of times.
        let by_clauses = if self.0.is_empty() {
            Ordering::Equal
        } else {
            self.compare_by_clauses(a, b)
        };
        by_clauses
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| a.doc_id.cmp(&b.doc_id))
    }

    fn compare_by_clauses(&self, a: &Candidate, b: &Candidate) -> Ordering {
        for &(value, order) in &self.0 {
            let (first, second) = match order {
                SortOrder::Asc => (a, b),
                SortOrder::Desc => (b, a),
            };
            let ordering = match value {
                SortValue::Score => first.score.total_cmp(&second.score),
                SortValue::Column(values) => values.compare(first.doc_id, second.doc_id),
                SortValue::Distance => match order {
                    SortOrder::Asc => a.distance.cmp(&b.distance),
                    // Wraps around for candidates without a distance, as they come last here as well.
                    SortOrder::Desc => {
                        (b.distance.wrapping_add(1)).cmp(&a.distance.wrapping_add(1))
                    }
                },
            };
            if ordering.is_ne() {
                return ordering;
            }
        }
        Ordering::Equal
    }
}

/// Keeps the first `limit` candidates in order.
///
/// It collects up to twice as many before it drops the others, which also yields a bound that rejects
/// most of the later ones with a single comparison.
#[derive(Debug)]
pub(super) struct FirstCandidates<'o> {
    order: &'o CandidateOrder<'o>,
    limit: usize,
    kept: Vec<Candidate>,
    /// A candidate that is not among the first ones, and neither is any that comes after it.
    bound: Option<Candidate>,
}

impl<'o> FirstCandidates<'o> {
    pub(super) const fn new(order: &'o CandidateOrder<'o>, limit: usize) -> Self {
        Self {
            order,
            limit,
            kept: Vec::new(),
            bound: None,
        }
    }

    pub(super) fn push(&mut self, candidate: Candidate) {
        let is_late = |bound| self.order.compare(bound, &candidate).is_lt();
        if self.bound.as_ref().is_some_and(is_late) {
            return;
        }
        self.kept.push(candidate);
        if self.kept.len() >= self.limit.saturating_mul(2).max(MIN_FIRST_BUFFER) {
            self.drop_late();
        }
    }

    fn drop_late(&mut self) {
        if self.limit < self.kept.len() {
            let compare = |a: &Candidate, b: &Candidate| self.order.compare(a, b);
            let (_, bound, _) = self.kept.select_nth_unstable_by(self.limit, compare);
            self.bound = Some(*bound);
            self.kept.truncate(self.limit);
        }
    }

    /// Returns the first candidates in no particular order.
    pub(super) fn into_unsorted(mut self) -> Vec<Candidate> {
        self.drop_late();
        self.kept
    }

    pub(super) fn into_sorted(mut self) -> Vec<Candidate> {
        self.drop_late();
        self.kept.sort_unstable_by(|a, b| self.order.compare(a, b));
        self.kept
    }
}

/// Tells by which value a `distinct` search groups each document.
#[derive(Debug)]
pub(super) enum DistinctGroups<'a> {
    /// Facet entry of every document, for a facet with this many values.
    Ordinals(&'a Ordinals, usize),
    /// Values of a facet, and for every document the place of its value plus one, or zero if it has none.
    Listed(&'a [FacetEntry], Vec<u32>),
    /// Column of which every value is a group.
    Numbered(ColumnValues<'a>, ValueNumbers),
}

impl DistinctGroups<'_> {
    #[expect(
        clippy::inline_always,
        reason = "runs for every match, and a call for each makes browsing by group a tenth slower"
    )]
    #[inline(always)]
    pub(super) fn group_of(&mut self, doc_id: DocId) -> Option<u32> {
        match self {
            Self::Ordinals(ordinals, values) => {
                let entry = ordinals.entry_of(doc_id);
                (entry < *values).then(|| u32::try_from(entry).ok())?
            }
            Self::Listed(_, groups) => groups.get(doc_id.as_usize())?.checked_sub(1),
            Self::Numbered(column, numbers) => Some(numbers.number_of(column.key(doc_id))),
        }
    }

    /// Returns how many of `docs` a search keeps that has room for `max` of them per group.
    /// `on_many_groups` is called before their number takes much memory.
    pub(super) fn kept_count(
        &mut self,
        docs: &RoaringBitmap,
        max: usize,
        mut on_many_groups: impl FnMut() -> Result<()>,
    ) -> Result<u64> {
        if let Self::Ordinals(ordinals, values) = self {
            let max = u32::try_from(max).unwrap_or(u32::MAX);
            let sizes = ordinals.count(docs, *values)?;
            let late = sizes.iter().map(|size| u64::from(size.saturating_sub(max)));
            return Ok(docs.len().saturating_sub(late.sum()));
        }
        let mut room = RoomPerGroup::new(max);
        let mut kept = 0_u64;
        visit_docs(docs, |raw_id| {
            if room.is_large() {
                on_many_groups()?;
            }
            kept = kept.saturating_add(room.take(self.group_of(DocId(raw_id))).into());
            Ok(())
        })?;
        Ok(kept)
    }

    /// Returns at most how many bytes it takes to group `candidates` of `docs` documents and to keep the
    /// first `max` per group.
    pub(super) fn max_bytes(&self, docs: usize, candidates: usize, max: usize) -> usize {
        let (groups, own) = match self {
            Self::Ordinals(_, values) => (*values, 0),
            Self::Listed([], _) => (0, 0),
            Self::Listed(values, _) => (values.len(), docs.saturating_mul(size_of::<u32>())),
            Self::Numbered(..) => (candidates, ValueNumbers::max_bytes(candidates)),
        };
        own.saturating_add(FirstPerGroup::max_bytes(candidates, groups, max))
    }
}

/// How many more documents every group of a `distinct` search has room for.
#[derive(Debug)]
pub(super) struct RoomPerGroup {
    max: usize,
    /// Documents that a group has so far, up to `max`.
    sizes: Vec<u32>,
}

impl RoomPerGroup {
    pub(super) const fn new(max: usize) -> Self {
        Self {
            max,
            sizes: Vec::new(),
        }
    }

    /// Returns whether this knows so many groups that their memory matters.
    pub(super) const fn is_large(&self) -> bool {
        self.sizes.len() >= MIN_GROUP_BUFFER
    }

    /// Returns whether `group` has room for another document, which takes it. Documents without a group
    /// do not stand for each other.
    pub(super) fn take(&mut self, group: Option<u32>) -> bool {
        let Some(idx) = group.map(to_index) else {
            return true;
        };
        if idx >= self.sizes.len() {
            self.sizes.resize(idx.saturating_add(1), 0);
        }
        match self.sizes.get_mut(idx) {
            Some(size) if to_index(*size) < self.max => {
                *size = size.saturating_add(1);
                true
            }
            _ => false,
        }
    }
}

fn canonical_f64_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0_f64.to_bits()
    } else {
        v.to_bits()
    }
}

/// Numbers values in the order they come.
///
/// Every search needs its own numbers, for up to as many values as there are documents. This takes half
/// the memory of a `HashMap` for them, or less. The values come from the index, so no search can choose
/// some that collide.
#[derive(Debug, Default)]
pub(super) struct ValueNumbers {
    values: Vec<u64>,
    /// Hash table with the number of every value plus one, and zero at free places. Has a power of two
    /// places, of which at least half are free.
    places: Vec<u32>,
}

impl ValueNumbers {
    /// Returns at most how many bytes the numbers of `count` values take.
    fn max_bytes(count: usize) -> usize {
        let places = grown_bytes::<u32>(count.saturating_mul(2).max(MIN_PLACES));
        grown_bytes::<u64>(count).saturating_add(places)
    }

    #[expect(
        clippy::inline_always,
        reason = "same as for `DistinctGroups::group_of`, which calls this for every match"
    )]
    #[inline(always)]
    fn number_of(&mut self, value: u64) -> u32 {
        if self.values.len().saturating_mul(2) >= self.places.len() {
            self.places = vec![0; (self.places.len().saturating_mul(2)).max(MIN_PLACES)];
            for (number, &value) in (1..).zip(&self.values) {
                let place = self.place_of(value);
                if let Some(free) = self.places.get_mut(place) {
                    *free = number;
                }
            }
        }
        let place = self.place_of(value);
        let next = u32::try_from(self.values.len()).unwrap_or(u32::MAX);
        match self.places.get_mut(place) {
            Some(free @ 0) => {
                *free = next.saturating_add(1);
                self.values.push(value);
                next
            }
            Some(number) => number.saturating_sub(1),
            None => next,
        }
    }

    /// Returns the place that has the number of `value`, or the free one where it belongs.
    fn place_of(&self, value: u64) -> usize {
        let last = self.places.len().saturating_sub(1);
        let mut place = first_place(value) & last;
        while let Some(number) = self.places.get(place).and_then(|slot| slot.checked_sub(1))
            && self.values.get(to_index(number)) != Some(&value)
        {
            place = place.wrapping_add(1) & last;
        }
        place
    }
}

/// Returns where to look for `value` first in a table with any power of two places.
///
/// Identifiers and prices differ in few bits, which can be any of the 64. The last steps of `MurmurHash3`
/// spread such differences over the whole result.
fn first_place(value: u64) -> usize {
    let mixed = (value ^ (value >> 33)).wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    let mixed = (mixed ^ (mixed >> 33)).wrapping_mul(0xC4CE_B9FE_1A85_EC53);
    to_index(u32::try_from(mixed >> 32).unwrap_or(0))
}

/// Keeps the first `max` candidates of every group in order.
#[derive(Debug)]
pub(super) struct FirstPerGroup<'o> {
    order: &'o CandidateOrder<'o>,
    max: usize,
    kept: Vec<Candidate>,
    /// Group of every candidate in `kept`, if groups can have more than one.
    groups: Vec<u32>,
    /// By group, the place in `kept` plus one of a candidate that the group has no room after, and zero
    /// while it has room.
    last: Vec<u32>,
    /// Length of `kept` at which the candidates are dropped that others came before, if groups can have
    /// more than one.
    drop_len: usize,
}

impl<'o> FirstPerGroup<'o> {
    pub(super) fn new(order: &'o CandidateOrder<'o>, max: usize) -> Self {
        Self {
            order,
            max,
            kept: Vec::new(),
            groups: Vec::new(),
            last: Vec::new(),
            // With fewer candidates than that, no group can have too many.
            drop_len: max.saturating_mul(2).max(MIN_GROUP_BUFFER),
        }
    }

    /// Returns whether this has so many candidates that their memory matters.
    pub(super) const fn is_large(&self) -> bool {
        self.kept.len() >= MIN_GROUP_BUFFER
    }

    /// Returns at most how many bytes it takes to keep the first `max` of `candidates` candidates per
    /// group, where groups have numbers up to `groups`.
    fn max_bytes(candidates: usize, groups: usize, max: usize) -> usize {
        let last = grown_bytes::<u32>(groups);
        if max == 1 {
            return grown_bytes::<Candidate>(groups.min(candidates)).saturating_add(last);
        }
        let kept = groups.saturating_mul(max).saturating_mul(2);
        let kept = kept.max(MIN_GROUP_BUFFER).min(candidates);
        // Dropping the late ones takes a place for every candidate, and an end for every group.
        grown_bytes::<Candidate>(kept)
            .saturating_add(grown_bytes::<u32>(kept).saturating_mul(2))
            .saturating_add(last.saturating_mul(2))
    }

    pub(super) fn push(&mut self, candidate: Candidate, group: u32) {
        let idx = to_index(group);
        if idx >= self.last.len() {
            self.last.resize(idx.saturating_add(1), 0);
        }
        let Some(last) = self.last.get_mut(idx) else {
            return;
        };
        let place = last.checked_sub(1).map(to_index);
        if let Some(last_kept) = place.and_then(|place| self.kept.get_mut(place)) {
            if self.order.compare(last_kept, &candidate).is_lt() {
                return;
            }
            if self.max == 1 {
                *last_kept = candidate;
                return;
            }
        }
        self.kept.push(candidate);
        if self.max == 1 {
            *last = u32::try_from(self.kept.len()).unwrap_or(0);
            return;
        }
        self.groups.push(group);
        if self.kept.len() >= self.drop_len {
            self.drop_late();
        }
    }

    /// Drops the candidates that are not among the first of their group.
    fn drop_late(&mut self) {
        let compare = |a: &u32, b: &u32| {
            let (a, b) = (self.kept.get(to_index(*a)), self.kept.get(to_index(*b)));
            (a.zip(b)).map_or(Ordering::Equal, |(a, b)| self.order.compare(a, b))
        };
        let (mut places, ends) = places_by_group(&self.groups, self.last.len());
        let mut start = 0_usize;
        for (last, end) in self.last.iter_mut().zip(ends.into_iter().map(to_index)) {
            let of_group = places.get_mut(start..end).unwrap_or_default();
            start = end;
            let last_kept = self.max.saturating_sub(1);
            if last_kept < of_group.len() {
                let (_, place, late) = of_group.select_nth_unstable_by(last_kept, compare);
                *last = place.saturating_add(1);
                for &mut place in late {
                    if let Some(group) = self.groups.get_mut(to_index(place)) {
                        *group = DROPPED;
                    }
                }
            }
        }

        // The others move up, and with them the last one of each group.
        let mut groups = self.groups.iter();
        let (mut place, mut new_place) = (0_u32, 0_u32);
        self.kept.retain(|_| {
            place = place.saturating_add(1);
            let group = *groups.next().unwrap_or(&DROPPED);
            if group == DROPPED {
                return false;
            }
            new_place = new_place.saturating_add(1);
            if let Some(last) = self.last.get_mut(to_index(group))
                && *last == place
            {
                *last = new_place;
            }
            true
        });
        self.groups.retain(|&group| group != DROPPED);
        // Waiting until there are twice as many keeps the cost per candidate constant.
        let left = self.kept.len().max(self.last.len());
        self.drop_len = self.drop_len.max(left.saturating_mul(2));
    }

    /// Returns what was kept in no particular order.
    pub(super) fn into_unsorted(mut self) -> Vec<Candidate> {
        if self.max > 1 {
            self.drop_late();
        }
        self.kept
    }
}

/// Returns the places of `groups` sorted by group, and for each group below `group_count` where its
/// places end there.
fn places_by_group(groups: &[u32], group_count: usize) -> (Vec<u32>, Vec<u32>) {
    let mut starts = vec![0_u32; group_count];
    for &group in groups {
        if let Some(size) = starts.get_mut(to_index(group)) {
            *size = size.saturating_add(1);
        }
    }
    let mut start = 0_u32;
    for size in &mut starts {
        let end = start.saturating_add(*size);
        *size = start;
        start = end;
    }
    let mut places = vec![0_u32; groups.len()];
    for (place, &group) in (0_u32..).zip(groups) {
        if let Some(next) = starts.get_mut(to_index(group)) {
            if let Some(slot) = places.get_mut(to_index(*next)) {
                *slot = place;
            }
            *next = next.saturating_add(1);
        }
    }
    // Every start has moved to the end of its group.
    (places, starts)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Candidates with few distinct scores, distances, and values, so that ties reach the document id.
    fn candidates(count: u32) -> (Vec<Candidate>, Vec<u8>) {
        let mut candidates = Vec::new();
        let mut column = Vec::new();
        for (row, hash) in (0..count).map(|row| (row, row.wrapping_mul(2_654_435_761))) {
            candidates.push(Candidate {
                doc_id: DocId(row),
                distance: match (hash >> 14) & 3 {
                    0 => Candidate::NO_DISTANCE,
                    near => near << 10,
                },
                score: f64::from(hash >> 29),
            });
            column.extend_from_slice(&i64::from((hash >> 20) & 3).to_le_bytes());
        }
        (candidates, column)
    }

    fn orders(column: &[u8]) -> Vec<CandidateOrder<'_>> {
        let by_column = SortValue::Column(ColumnValues::new(ColumnKind::I64, column));
        vec![
            CandidateOrder(Vec::new()),
            CandidateOrder(vec![(SortValue::Score, SortOrder::Asc)]),
            CandidateOrder(vec![(by_column, SortOrder::Desc)]),
            CandidateOrder(vec![
                (SortValue::Distance, SortOrder::Desc),
                (by_column, SortOrder::Asc),
            ]),
        ]
    }

    fn doc_ids(candidates: &[Candidate]) -> Vec<u32> {
        candidates.iter().map(|c| c.doc_id.as_u32()).collect()
    }

    #[test]
    fn candidates_without_a_distance_come_last_in_both_directions() {
        let candidate = |doc_id, distance| Candidate {
            doc_id: DocId(doc_id),
            distance,
            score: 0.0,
        };
        let candidates = [
            candidate(0, Candidate::NO_DISTANCE),
            candidate(1, 500),
            candidate(2, 0),
            candidate(3, 7_000),
        ];
        for (order, expected) in [
            (SortOrder::Asc, [2, 1, 3, 0]),
            (SortOrder::Desc, [3, 1, 2, 0]),
        ] {
            let order = CandidateOrder(vec![(SortValue::Distance, order)]);
            let mut sorted = candidates;
            sorted.sort_by(|a, b| order.compare(a, b));
            assert_eq!(doc_ids(&sorted), expected);
        }
    }

    #[test]
    fn columns_of_every_kind_compare_by_their_value() {
        let integers = [-3_i64, 7, 7, i64::MIN].map(i64::to_le_bytes).concat();
        let numbers = [3_u32, u32::MAX, u32::MAX, 0]
            .map(u32::to_le_bytes)
            .concat();
        let singles = [-0.5_f32, 2.5, 2.5, -9.0].map(f32::to_le_bytes).concat();
        let doubles = [-0.5_f64, 2.5, 2.5, -9.0].map(f64::to_le_bytes).concat();
        for (kind, column) in [
            (ColumnKind::I64, &integers),
            (ColumnKind::U32, &numbers),
            (
                ColumnKind::U16,
                &[3_u16, 256, 256, 0].map(u16::to_le_bytes).concat(),
            ),
            (ColumnKind::U8, &vec![3, 255, 255, 0]),
            (ColumnKind::F32, &singles),
            (ColumnKind::F64, &doubles),
        ] {
            let values = ColumnValues::new(kind, column);
            assert!(values.compare(DocId(0), DocId(1)).is_lt(), "{kind:?}");
            assert!(values.compare(DocId(1), DocId(2)).is_eq(), "{kind:?}");
            assert!(values.compare(DocId(0), DocId(3)).is_gt(), "{kind:?}");
        }
    }

    #[test]
    fn first_candidates_equal_sorting_everything() {
        let (candidates, column) = candidates(10_000);
        for order in orders(&column) {
            let mut sorted = candidates.clone();
            sorted.sort_by(|a, b| order.compare(a, b));
            for limit in [0, 1, 10, 511, 512, 513, 6_000, 10_000, usize::MAX] {
                let mut first = FirstCandidates::new(&order, limit);
                let mut longest = 0;
                for &candidate in &candidates {
                    first.push(candidate);
                    longest = longest.max(first.kept.len());
                }
                let bound = limit.saturating_mul(2).max(MIN_FIRST_BUFFER);
                assert!(longest <= bound, "kept {longest} with {limit}");
                let expected = &sorted[..limit.min(sorted.len())];
                assert_eq!(doc_ids(&first.into_sorted()), doc_ids(expected), "{limit}");
            }
        }
    }

    #[test]
    fn first_per_group_equals_sorting_everything() {
        let (candidates, column) = candidates(40_000);
        for (order, groups) in orders(&column)
            .iter()
            .skip(2)
            .flat_map(|order| [5, 30_000].map(|groups| (order, groups)))
        {
            let group_of = |doc_id: DocId| doc_id.as_u32().wrapping_mul(40_503) % groups;
            let mut sorted = candidates.clone();
            sorted.sort_by(|a, b| order.compare(a, b));
            // The other way round, every candidate comes before those that the group has so far.
            let mut reversed = sorted.clone();
            reversed.reverse();
            for max in [1, 2, 5_000, usize::MAX] {
                let mut counts = vec![0_usize; to_index(groups)];
                let mut expected = sorted.clone();
                expected.retain(|cand| {
                    let count = &mut counts[to_index(group_of(cand.doc_id))];
                    *count += 1;
                    *count <= max
                });
                let mut expected = doc_ids(&expected);
                expected.sort_unstable();
                for input in [&candidates, &sorted, &reversed] {
                    let mut first = FirstPerGroup::new(order, max);
                    for &cand in input {
                        first.push(cand, group_of(cand.doc_id));
                    }
                    let mut kept = doc_ids(&first.into_unsorted());
                    kept.sort_unstable();
                    assert_eq!(kept, expected, "{groups} groups of {max}");
                }
            }
        }
    }

    #[test]
    fn few_groups_need_little_memory() {
        let (candidates, column) = candidates(100_000);
        for order in orders(&column) {
            for (max, longest) in [(1, 20), (3, MIN_GROUP_BUFFER)] {
                let mut first = FirstPerGroup::new(&order, max);
                for &cand in &candidates {
                    first.push(cand, cand.doc_id.as_u32() % 20);
                    assert!(first.kept.len() <= longest);
                }
            }
        }
    }

    #[test]
    fn columns_group_equal_values_and_both_zeros() {
        let column = [0.0_f64, 2.5, -0.0, f64::NAN, 2.5]
            .map(f64::to_le_bytes)
            .concat();
        let values = ColumnValues::new(ColumnKind::F64, &column);
        let mut groups = DistinctGroups::Numbered(values, ValueNumbers::default());
        let numbers = [0, 1, 2, 3, 4].map(|doc_id| groups.group_of(DocId(doc_id)));
        assert_eq!(numbers, [0, 1, 0, 2, 1].map(Some));
    }

    #[test]
    fn numbers_stay_the_same_and_are_found_quickly() {
        const COUNT: u32 = 100_000;
        let by_number = |value: fn(f64) -> f64| {
            let values = (0..COUNT).map(|number| value(f64::from(number)).to_bits());
            values.collect::<Vec<_>>()
        };
        // Patterns of identifiers and prices: they differ in few bits, at very different places.
        for (name, values) in [
            ("consecutive", by_number(|number| number)),
            ("negative", by_number(|number| -7.0 - number)),
            ("thousands", by_number(|number| number * 1_000.0)),
            ("powers of two", by_number(|number| number * 65_536.0)),
            ("from a billion", by_number(|number| 1e9 + number)),
            (
                "time and sequence",
                by_number(|number| number.mul_add(4_194_304.0, 1e18)),
            ),
            ("hundredths", by_number(|number| number / 100.0)),
            ("one to two", by_number(|number| 1.0 + number / 1_048_576.0)),
            ("integers", (0..u64::from(COUNT)).collect()),
        ] {
            let mut numbers = ValueNumbers::default();
            for _ in 0..2 {
                for (number, &value) in (0..).zip(&values) {
                    assert_eq!(numbers.number_of(value), number, "{name}");
                }
            }
            let last = numbers.places.len() - 1;
            let steps = |value| {
                let first = first_place(value) & last;
                numbers.place_of(value).wrapping_sub(first) & last
            };
            let steps: usize = values.iter().map(|&value| steps(value)).sum();
            assert!(steps < values.len(), "{name}: {steps} steps");
        }
    }

    #[test]
    fn listed_documents_can_lack_a_group() {
        let mut groups = DistinctGroups::Listed(&[], vec![2, 0, 1]);
        let found = [0, 1, 2, 3].map(|doc_id| groups.group_of(DocId(doc_id)));
        assert_eq!(found, [Some(1), None, Some(0), None]);
    }
}
