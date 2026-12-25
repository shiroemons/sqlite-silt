#![forbid(unsafe_code)]
//! Strongly typed identifiers preventing raw integer mix-ups across modules.

use std::cmp::Ordering;
use std::fmt;
use std::num::ParseFloatError;
use std::str::FromStr;

use serde::de::{Deserializer, Error as _, Unexpected};
use serde::{Deserialize, Serialize};

/// Internal zero-based document identifier (`0..doc_count`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct DocId(pub u32);

impl DocId {
    /// Returns the underlying `u32` value.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }

    /// Converts the document ID into a `usize` index.
    #[must_use]
    pub const fn as_usize(self) -> usize {
        self.0 as usize
    }
}

/// Internal zero-based normalized term identifier (`0..term_count`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct TermId(pub u32);

impl TermId {
    /// Returns the underlying `u32` value.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

/// Schema-defined field identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct FieldId(pub u16);

impl FieldId {
    /// Returns the underlying `u16` value.
    #[must_use]
    pub const fn as_u16(self) -> u16 {
        self.0
    }
}

/// Byte offset within a `.silt` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct ByteOffset(pub u64);

impl ByteOffset {
    /// Returns the underlying `u64` offset.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// Returns `true` if the offset satisfies 8-byte section alignment.
    #[must_use]
    pub const fn is_aligned_8(self) -> bool {
        self.0.trailing_zeros() >= 3
    }
}

/// Character range inside a single normalized vocabulary term.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CharSpan {
    /// Zero-based index of the first character.
    pub start: usize,
    /// Number of characters.
    pub len: usize,
}

/// Value of a numeric column, or bound of a condition on one.
///
/// Integers are exact, whereas an `f64` cannot tell those above 2^53 from their neighbors. In JSON it
/// can also be a string, because JavaScript would round such an integer.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Number {
    /// Integer in the range of `i64`.
    Int(i64),
    /// Any other number.
    Float(f64),
}

impl Number {
    /// Returns the nearest `f64`.
    #[must_use]
    pub const fn as_f64(self) -> f64 {
        match self {
            Self::Int(value) => i64_to_f64(value),
            Self::Float(value) => value,
        }
    }

    /// Returns `true` unless this is infinite or NaN.
    #[must_use]
    pub const fn is_finite(self) -> bool {
        self.as_f64().is_finite()
    }

    /// Compares the value of a column with the `bound` of a condition.
    ///
    /// An integer is compared exactly. Any other value has the precision of an `f64`, so the bound is
    /// rounded to that, too.
    pub(crate) fn compare(self, bound: Self) -> Option<Ordering> {
        match (self, bound) {
            (Self::Int(value), Self::Int(bound)) => Some(value.cmp(&bound)),
            (Self::Int(value), Self::Float(bound)) => {
                // Rounding `value` keeps the order, except that it can make both equal.
                let rounded = i64_to_f64(value).partial_cmp(&bound)?;
                Some(rounded.then_with(|| i128::from(value).cmp(&f64_to_i128(bound))))
            }
            (Self::Float(value), bound) => value.partial_cmp(&bound.as_f64()),
        }
    }
}

impl From<i64> for Number {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<i32> for Number {
    fn from(value: i32) -> Self {
        Self::Int(value.into())
    }
}

impl From<u32> for Number {
    fn from(value: u32) -> Self {
        Self::Int(value.into())
    }
}

impl From<f64> for Number {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl FromStr for Number {
    type Err = ParseFloatError;

    fn from_str(text: &str) -> Result<Self, ParseFloatError> {
        text.parse()
            .map(Self::Int)
            .or_else(|_| text.parse().map(Self::Float))
    }
}

/// Writes digits that [`Number::from_str`] reads as the same value.
impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int(value) => value.fmt(f),
            Self::Float(value) => value.fmt(f),
        }
    }
}

impl<'de> Deserialize<'de> for Number {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged, expecting = "expected a number")]
        enum RawNumber {
            Int(i64),
            Float(f64),
            Text(String),
        }

        match RawNumber::deserialize(deserializer)? {
            RawNumber::Int(value) => Ok(Self::Int(value)),
            RawNumber::Float(value) => Ok(Self::Float(value)),
            RawNumber::Text(text) => text
                .parse()
                .map_err(|_| D::Error::invalid_value(Unexpected::Str(&text), &"a number")),
        }
    }
}

/// Converts `value` to the nearest `f64`, which is exact up to 2^53.
#[must_use]
#[inline]
pub const fn i64_to_f64(value: i64) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "scores, bounds, and statistics are computed as f64 and tolerate rounding above 2^53"
    )]
    let converted = value as f64;
    converted
}

/// Converts `value` to the nearest `f64`, which is exact up to 2^53.
#[must_use]
#[inline]
pub const fn u64_to_f64(value: u64) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "document counts and lengths stay far below 2^53"
    )]
    let converted = value as f64;
    converted
}

/// Drops the fraction of `value`. What is out of range becomes the closest number that is not.
pub(crate) const fn f64_to_i128(value: f64) -> i128 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "`as` drops the fraction and saturates, which is what callers want"
    )]
    let converted = value as i128;
    converted
}

/// Copies `src` to `offset` in `dest` if it fits there.
pub(crate) fn write_slice(dest: &mut [u8], offset: usize, src: &[u8]) {
    if let Some(target) = dest.get_mut(offset..offset.saturating_add(src.len())) {
        target.copy_from_slice(src);
    }
}

/// Converts an index for a slice access, where an unrepresentable one is simply out of range.
pub(crate) fn to_index(value: u32) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_offset_alignment_check() {
        assert!(ByteOffset(0).is_aligned_8());
        assert!(ByteOffset(64).is_aligned_8());
        assert!(!ByteOffset(65).is_aligned_8());
    }

    #[test]
    fn numbers_keep_every_integer_of_json() {
        let parse = |json: &str| serde_json::from_str::<Number>(json).unwrap();
        for exact in [0, -1, 9_007_199_254_740_993, i64::MIN, i64::MAX] {
            assert_eq!(parse(&exact.to_string()), Number::Int(exact));
            assert_eq!(
                serde_json::to_string(&Number::Int(exact)).unwrap(),
                exact.to_string()
            );
        }
        assert_eq!(parse("1.5"), Number::Float(1.5));
        assert_eq!(parse("1e3"), Number::Float(1000.0));
        assert_eq!(
            parse("9223372036854775808"),
            Number::Float(9_223_372_036_854_775_808.0)
        );
        assert_eq!(parse(r#""-9007199254740993""#), (-(1_i64 << 53) - 1).into());
        assert_eq!(parse(r#""1.5""#), Number::Float(1.5));
        for wrong in [r#""12 or more""#, r#""""#, "[1]", "true"] {
            let error = serde_json::from_str::<Number>(wrong).unwrap_err();
            assert!(error.to_string().contains("expected a number"), "{error}");
        }
    }

    #[test]
    fn integers_are_compared_exactly() {
        const LIMIT: i64 = 1 << 53;
        let compare = |value: i64, bound: Number| Number::Int(value).compare(bound).unwrap();
        assert_eq!(compare(LIMIT + 1, LIMIT.into()), Ordering::Greater);
        assert_eq!(
            compare(LIMIT + 1, i64_to_f64(LIMIT).into()),
            Ordering::Greater
        );
        assert_eq!(compare(LIMIT, i64_to_f64(LIMIT).into()), Ordering::Equal);
        assert_eq!(compare(2, 2.5.into()), Ordering::Less);
        assert_eq!(compare(-2, (-2.5).into()), Ordering::Greater);
        // The closest `f64` to the largest integer is above it.
        assert_eq!(
            compare(i64::MAX, i64_to_f64(i64::MAX).into()),
            Ordering::Less
        );
        assert_eq!(
            compare(i64::MIN, i64_to_f64(i64::MIN).into()),
            Ordering::Equal
        );
        // A column of other numbers has already lost the difference.
        let stored = Number::Float(i64_to_f64(LIMIT + 1));
        assert_eq!(stored.compare((LIMIT + 1).into()), Some(Ordering::Equal));
        assert_eq!(Number::Float(f64::NAN).compare(1.into()), None);
    }
}
