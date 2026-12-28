#![forbid(unsafe_code)]
//! Composable boolean filter AST, Algolia `filters` syntax parser, and `optionalFilters` types.
//!
//! Evaluated over Roaring Bitmaps (including bitmap difference for `NOT` exclusions) and
//! columnar numeric Fast Fields in [`crate::Index`], and matched identically by
//! [`crate::ReferenceEngine`] for differential testing.

use std::cmp::Ordering;
use std::fmt::{self, Write as _};

use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};

use crate::error::{Result, SiltError};
use crate::format::ColumnKind;
use crate::query::NumericRange;
use crate::types::{DocId, Number, f64_to_i128, to_index};

/// Maximum nesting depth allowed in a [`FilterExpr`] AST or parsed Algolia `filters` string.
pub const MAX_FILTER_DEPTH: usize = 32;

/// Default additive boost weight applied to an [`OptionalFilter`] when `<score=N>` is omitted.
pub const DEFAULT_OPTIONAL_FILTER_SCORE: f64 = 1.0;

const fn default_optional_filter_score() -> f64 {
    DEFAULT_OPTIONAL_FILTER_SCORE
}

/// Categorical facet value inside a [`FilterExpr`] or [`OptionalFilter`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FilterValue {
    /// Integer facet key (e.g., `category_id:10`).
    Int(i64),
    /// String facet label (e.g., `brand:"Apple"` or `_tags:sale`).
    Str(String),
}

impl FilterValue {
    /// Attempts to interpret this value as an integer facet key.
    ///
    /// Also maps boolean literals `"true"` -> `1` and `"false"` -> `0` so Algolia filters such as
    /// `sale:true` work seamlessly against `0`/`1` integer facets as well as string facets.
    #[must_use]
    pub fn as_int_key(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            Self::Str(s) => s.parse::<i64>().map_or_else(
                |_| {
                    if s.eq_ignore_ascii_case("true") {
                        Some(1)
                    } else if s.eq_ignore_ascii_case("false") {
                        Some(0)
                    } else {
                        None
                    }
                },
                Some,
            ),
        }
    }

    /// Returns this value formatted as a string facet label.
    #[must_use]
    pub fn to_label(&self) -> String {
        match self {
            Self::Int(v) => v.to_string(),
            Self::Str(s) => s.clone(),
        }
    }
}

/// Comparison operator for numeric Fast Field predicates in [`FilterExpr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NumericOp {
    /// Equal (`=`).
    Eq,
    /// Not equal (`!=`).
    Ne,
    /// Strictly greater than (`>`).
    Gt,
    /// Greater than or equal (`>=`).
    Gte,
    /// Strictly less than (`<`).
    Lt,
    /// Less than or equal (`<=`).
    Lte,
}

impl NumericOp {
    /// Evaluates `lhs <op> rhs` for the value `lhs` of a numeric Fast Field, exactly if it is an integer.
    #[must_use]
    pub fn matches(self, lhs: impl Into<Number>, rhs: impl Into<Number>) -> bool {
        let order = lhs.into().compare(rhs.into());
        match self {
            Self::Eq => order.is_some_and(Ordering::is_eq),
            Self::Ne => !order.is_some_and(Ordering::is_eq),
            Self::Gt => order.is_some_and(Ordering::is_gt),
            Self::Gte => order.is_some_and(Ordering::is_ge),
            Self::Lt => order.is_some_and(Ordering::is_lt),
            Self::Lte => order.is_some_and(Ordering::is_le),
        }
    }
}

/// Writes the operator as in the Algolia `filters` syntax.
impl fmt::Display for NumericOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Eq => "=",
            Self::Ne => "!=",
            Self::Gt => ">",
            Self::Gte => ">=",
            Self::Lt => "<",
            Self::Lte => "<=",
        })
    }
}

/// Composable boolean filter AST evaluated over Roaring Bitmaps and Fast Fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FilterExpr {
    /// Logical conjunction (`AND`). An empty list matches all documents.
    And {
        /// Child predicates combined with logical `AND`.
        filters: Vec<Self>,
    },
    /// Logical disjunction (`OR`). An empty list matches no documents.
    Or {
        /// Child predicates combined with logical `OR`.
        filters: Vec<Self>,
    },
    /// Logical negation (`NOT`), evaluated via Roaring Bitmap difference (`andnot`).
    Not {
        /// Negated child predicate.
        filter: Box<Self>,
    },
    /// Categorical facet membership check (`field:value`).
    Facet {
        /// Facet field name.
        field: String,
        /// Target facet value (integer key or string label).
        value: FilterValue,
    },
    /// Numeric Fast Field comparison (`field <cmp> value`).
    Numeric {
        /// Fast Field name.
        field: String,
        /// Comparison operator (`eq`, `ne`, `gt`, `gte`, `lt`, `lte`).
        cmp: NumericOp,
        /// Finite numeric comparison target.
        value: Number,
    },
    /// Inclusive numeric Fast Field range (`field:gte TO lte`).
    NumericRange {
        /// Fast Field name.
        field: String,
        /// Inclusive lower bound.
        gte: Number,
        /// Inclusive upper bound.
        lte: Number,
    },
}

impl FilterExpr {
    /// Combines multiple filter expressions into a single conjunction, collapsing trivial cases.
    #[must_use]
    pub fn and_all(mut filters: Vec<Self>) -> Option<Self> {
        match filters.len() {
            0 => None,
            1 => filters.pop(),
            _ => Some(Self::And { filters }),
        }
    }

    /// Combines multiple filter expressions into a single disjunction, collapsing trivial cases.
    #[must_use]
    pub fn or_all(mut filters: Vec<Self>) -> Option<Self> {
        match filters.len() {
            0 => None,
            1 => filters.pop(),
            _ => Some(Self::Or { filters }),
        }
    }

    /// Wraps this filter expression in logical negation (`NOT`).
    #[must_use]
    pub fn negate(self) -> Self {
        Self::Not {
            filter: Box::new(self),
        }
    }

    /// Validates AST invariants (nesting depth, non-empty field names, finite numeric bounds).
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if the filter tree is invalid or exceeds [`MAX_FILTER_DEPTH`].
    pub fn validate(&self) -> Result<()> {
        self.validate_depth(0)
    }

    fn validate_depth(&self, depth: usize) -> Result<()> {
        if depth > MAX_FILTER_DEPTH {
            return Err(SiltError::InvalidQuery(format!(
                "filter expression nesting depth exceeds maximum {MAX_FILTER_DEPTH}"
            )));
        }
        let next_depth = depth.saturating_add(1);
        match self {
            Self::And { filters } | Self::Or { filters } => {
                for child in filters {
                    child.validate_depth(next_depth)?;
                }
            }
            Self::Not { filter } => {
                filter.validate_depth(next_depth)?;
            }
            Self::Facet { field, .. } => {
                if field.trim().is_empty() {
                    return Err(SiltError::InvalidQuery(
                        "facet filter field name must not be empty".to_owned(),
                    ));
                }
            }
            Self::Numeric { field, value, .. } => {
                if field.trim().is_empty() {
                    return Err(SiltError::InvalidQuery(
                        "numeric filter field name must not be empty".to_owned(),
                    ));
                }
                if !value.is_finite() {
                    return Err(SiltError::InvalidQuery(format!(
                        "numeric filter for `{field}` has non-finite value"
                    )));
                }
            }
            Self::NumericRange { field, gte, lte } => {
                if field.trim().is_empty() {
                    return Err(SiltError::InvalidQuery(
                        "numeric range filter field name must not be empty".to_owned(),
                    ));
                }
                if !gte.is_finite() || !lte.is_finite() {
                    return Err(SiltError::InvalidQuery(format!(
                        "numeric range filter for `{field}` has non-finite bound"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Counts the total number of leaf predicate nodes in this filter AST (used by `SearchPolicy`).
    #[must_use]
    pub fn leaf_count(&self) -> usize {
        match self {
            Self::And { filters } | Self::Or { filters } => filters
                .iter()
                .fold(0_usize, |acc, child| acc.saturating_add(child.leaf_count())),
            Self::Not { filter } => filter.leaf_count(),
            Self::Facet { .. } | Self::Numeric { .. } | Self::NumericRange { .. } => 1,
        }
    }

    /// Returns `true` when this node directly scans a numeric Fast Field rather than a Roaring facet.
    #[must_use]
    pub const fn is_numeric_leaf(&self) -> bool {
        matches!(self, Self::Numeric { .. } | Self::NumericRange { .. })
    }

    /// Returns the field of a predicate on a number and the range it stands for, or `None` for any other.
    pub(crate) fn as_numeric_range(&self) -> Option<(&str, NumericRange)> {
        let mut range = NumericRange::default();
        let field = match self {
            Self::Numeric { field, cmp, value } => {
                let bound = Some(*value);
                match cmp {
                    NumericOp::Eq => (range.gte, range.lte) = (bound, bound),
                    NumericOp::Ne => range.ne = bound,
                    NumericOp::Gt => range.gt = bound,
                    NumericOp::Gte => range.gte = bound,
                    NumericOp::Lt => range.lt = bound,
                    NumericOp::Lte => range.lte = bound,
                }
                field
            }
            Self::NumericRange { field, gte, lte } => {
                (range.gte, range.lte) = (Some(*gte), Some(*lte));
                field
            }
            _ => return None,
        };
        Some((field, range))
    }

    /// Calls `visit` with the attribute of every predicate and stops at the first error.
    pub(crate) fn visit_attributes(&self, visit: &mut dyn FnMut(&str) -> Result<()>) -> Result<()> {
        match self {
            Self::And { filters } | Self::Or { filters } => filters
                .iter()
                .try_for_each(|child| child.visit_attributes(visit)),
            Self::Not { filter } => filter.visit_attributes(visit),
            Self::Facet { field, .. }
            | Self::Numeric { field, .. }
            | Self::NumericRange { field, .. } => visit(field),
        }
    }
}

/// Writes the expression in the syntax of [`parse_algolia_filters`], which reads the same one back. Only
/// an `AND` or `OR` without any child has no text there.
impl fmt::Display for FilterExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::And { filters } => write_joined(f, filters, " AND "),
            Self::Or { filters } => write_joined(f, filters, " OR "),
            Self::Not { filter } => {
                f.write_str("NOT ")?;
                write_operand(f, filter)
            }
            Self::Facet { field, value } => {
                write_name(f, field)?;
                f.write_str(":")?;
                match value {
                    FilterValue::Int(key) => write!(f, "{key}"),
                    // Without quotes, digits would be read back as an integer.
                    FilterValue::Str(label)
                        if is_bare_word(label) && label.parse::<i64>().is_err() =>
                    {
                        f.write_str(label)
                    }
                    FilterValue::Str(label) => write_quoted(f, label),
                }
            }
            Self::Numeric { field, cmp, value } => {
                write_name(f, field)?;
                write!(f, " {cmp} {value}")
            }
            Self::NumericRange { field, gte, lte } => {
                write_name(f, field)?;
                write!(f, ":{gte} TO {lte}")
            }
        }
    }
}

fn write_joined(f: &mut fmt::Formatter<'_>, filters: &[FilterExpr], operator: &str) -> fmt::Result {
    for (position, filter) in filters.iter().enumerate() {
        if position > 0 {
            f.write_str(operator)?;
        }
        write_operand(f, filter)?;
    }
    Ok(())
}

/// Writes `filter` such that an operator around it applies to all of it.
fn write_operand(f: &mut fmt::Formatter<'_>, filter: &FilterExpr) -> fmt::Result {
    match filter {
        FilterExpr::And { .. } | FilterExpr::Or { .. } => write!(f, "({filter})"),
        _ => write!(f, "{filter}"),
    }
}

/// Writes the name of a field, which must not look like an operator.
fn write_name(f: &mut fmt::Formatter<'_>, name: &str) -> fmt::Result {
    if is_bare_word(name) && !matches!(name, "AND" | "OR" | "NOT") {
        f.write_str(name)
    } else {
        write_quoted(f, name)
    }
}

/// Tells if `text` means the same with and without quotes.
fn is_bare_word(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with('-')
        && text
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '.' | '-'))
}

fn write_quoted(f: &mut fmt::Formatter<'_>, text: &str) -> fmt::Result {
    f.write_char('"')?;
    for ch in text.chars() {
        if matches!(ch, '"' | '\\') {
            f.write_char('\\')?;
        }
        f.write_char(ch)?;
    }
    f.write_char('"')
}

/// Number of nodes in filter trees by what evaluating them costs, which `SearchPolicy` limits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FilterSize {
    /// Predicates on a facet or a number.
    pub(crate) predicates: usize,
    /// Predicates on a number, each of which can read a whole column.
    pub(crate) numeric_predicates: usize,
    /// `AND`, `OR`, and `NOT` nodes, each of which can copy the set of all documents even if no
    /// predicate is below it.
    pub(crate) operators: usize,
}

impl FilterSize {
    pub(crate) fn add(&mut self, expr: &FilterExpr) {
        match expr {
            FilterExpr::And { filters } | FilterExpr::Or { filters } => {
                self.operators = self.operators.saturating_add(1);
                for child in filters {
                    self.add(child);
                }
            }
            FilterExpr::Not { filter } => {
                self.operators = self.operators.saturating_add(1);
                self.add(filter);
            }
            FilterExpr::Facet { .. } => {
                self.predicates = self.predicates.saturating_add(1);
            }
            FilterExpr::Numeric { .. } | FilterExpr::NumericRange { .. } => {
                self.predicates = self.predicates.saturating_add(1);
                self.numeric_predicates = self.numeric_predicates.saturating_add(1);
            }
        }
    }
}

/// Single soft-boost filter clause for Algolia `optionalFilters` parity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OptionalFilter {
    /// Facet field name (e.g., `"brand"`, `"_tags"`).
    pub field: String,
    /// Target facet value (integer key or string label).
    pub value: FilterValue,
    /// Additive boost score added when this clause matches (default `1.0`).
    #[serde(default = "default_optional_filter_score")]
    pub score: f64,
    /// When `true`, boosts documents that do NOT match `field:value` (Algolia `-field:value`).
    #[serde(default)]
    pub negate: bool,
}

impl OptionalFilter {
    /// Validates field name and finite score.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if `field` is empty or `score` is non-finite.
    pub fn validate(&self) -> Result<()> {
        if self.field.trim().is_empty() {
            return Err(SiltError::InvalidQuery(
                "optional filter field name must not be empty".to_owned(),
            ));
        }
        if !self.score.is_finite() {
            return Err(SiltError::InvalidQuery(format!(
                "optional filter score for `{}` must be finite",
                self.field
            )));
        }
        Ok(())
    }
}

/// Disjunctive (`OR`) group of [`OptionalFilter`] clauses.
///
/// Multiple groups in `Query::optional_filters` always sum their contributions. Within a single
/// group, matching clauses contribute either the maximum matching score
/// (`sum_or_filters_scores = false`, default) or the sum of all matching scores
/// (`sum_or_filters_scores = true`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OptionalFilterGroup {
    /// Clauses combined with `OR` semantics inside this group.
    pub filters: Vec<OptionalFilter>,
}

impl OptionalFilterGroup {
    /// Validates every clause inside this optional filter group.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if any clause is invalid.
    pub fn validate(&self) -> Result<()> {
        for clause in &self.filters {
            clause.validate()?;
        }
        Ok(())
    }
}

/// Unescapes `algoliasearch-helper`'s leading hyphen escape (`\-foo` -> `-foo`).
#[must_use]
pub fn unescape_algolia_value(s: &str) -> String {
    s.strip_prefix("\\-")
        .map_or_else(|| s.to_owned(), |rest| format!("-{rest}"))
}

/// Strips matching surrounding single or double quotes from a filter token.
#[must_use]
pub fn unquote_filter_token(s: &str) -> String {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        return s.get(1..s.len().saturating_sub(1)).unwrap_or(s).to_owned();
    }
    s.to_owned()
}

/// Parses a single Algolia `facetFilters` string atom (e.g. `"brand:Apple"`, `"-status:sold"`,
/// `"status:-sold"`, `"area.lvl0:\\-Special"`).
///
/// Supports both `-field:value` and Algolia helper's `field:-value` negation forms while
/// preserving escaped leading hyphens (`field:\-value` -> literal `"-value"`).
///
/// Returns `Some((negated, field, value))` or `None` when the atom is empty or lacks `:`.
#[must_use]
pub fn parse_facet_filter_atom(raw: &str) -> Option<(bool, String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (mut negated, rest) = trimmed
        .strip_prefix('-')
        .map_or((false, trimmed), |stripped| (true, stripped));
    let (raw_field, raw_val_untrimmed) = rest.split_once(':')?;
    let field = unquote_filter_token(raw_field.trim());
    let mut raw_val = raw_val_untrimmed.trim();
    if !negated
        && !raw_val.starts_with('"')
        && !raw_val.starts_with('\'')
        && let Some(stripped) = raw_val.strip_prefix('-')
    {
        negated = true;
        raw_val = stripped;
    }
    let val = unescape_algolia_value(&unquote_filter_token(raw_val));
    if field.is_empty() || val.is_empty() {
        return None;
    }
    Some((negated, field, val))
}

/// Parses a single Algolia `tagFilters` atom (e.g. `"sale"`, `"-archived"`, `"\\-promo"`).
///
/// Returns `Some((negated, tag))` targeting the `_tags` facet field, or `None` if empty.
#[must_use]
pub fn parse_tag_filter_atom(raw: &str) -> Option<(bool, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (negated, rest) = trimmed
        .strip_prefix('-')
        .map_or((false, trimmed), |stripped| (true, stripped));
    let tag = unescape_algolia_value(&unquote_filter_token(rest.trim()));
    if tag.is_empty() {
        return None;
    }
    Some((negated, tag))
}

/// Parses a single Algolia `numericFilters` atom (e.g. `"price >= 100"`, `"price != 500"`,
/// `"price:100 to 500"`).
///
/// # Errors
/// Returns [`SiltError::InvalidQuery`] if a numeric literal is malformed or non-finite.
pub fn parse_numeric_filter_atom(raw: &str) -> Result<Option<FilterExpr>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    // Algolia range syntax: `field:min to max` (case-insensitive `TO`).
    if let Some((raw_field, rest)) = trimmed.split_once(':')
        && let Some((raw_lo, raw_hi)) = split_case_insensitive_to(rest)
    {
        let field = unquote_filter_token(raw_field.trim());
        if field.is_empty() {
            return Err(SiltError::InvalidQuery(format!(
                "numericFilter `{trimmed}` has an empty field name"
            )));
        }
        let lo = parse_finite_number(raw_lo.trim(), trimmed)?;
        let hi = parse_finite_number(raw_hi.trim(), trimmed)?;
        return Ok(Some(FilterExpr::NumericRange {
            field,
            gte: lo,
            lte: hi,
        }));
    }

    for (op_str, cmp) in [
        (">=", NumericOp::Gte),
        ("<=", NumericOp::Lte),
        ("!=", NumericOp::Ne),
        ("=", NumericOp::Eq),
        (">", NumericOp::Gt),
        ("<", NumericOp::Lt),
    ] {
        if let Some((raw_field, raw_num)) = trimmed.split_once(op_str) {
            let field = unquote_filter_token(raw_field.trim());
            if field.is_empty() {
                return Err(SiltError::InvalidQuery(format!(
                    "numericFilter `{trimmed}` has an empty field name"
                )));
            }
            let num = parse_finite_number(raw_num.trim(), trimmed)?;
            return Ok(Some(FilterExpr::Numeric {
                field,
                cmp,
                value: num,
            }));
        }
    }

    Ok(None)
}

/// Parses a single Algolia `optionalFilters` atom (e.g. `"brand:Apple"`, `"brand:Apple<score=3>"`,
/// `"-brand:Sony<score=2>"`, `"sale<score=1.5>"`).
///
/// # Errors
/// Returns [`SiltError::InvalidQuery`] if the `<score=...>` suffix is malformed or non-finite.
pub fn parse_optional_filter_atom(raw: &str) -> Result<Option<OptionalFilter>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let (body, score) = extract_optional_score_suffix(trimmed)?;
    let body = body.trim();
    if body.is_empty() {
        return Ok(None);
    }

    let (mut negate, rest) = body
        .strip_prefix('-')
        .map_or((false, body), |stripped| (true, stripped));

    let (field, mut raw_val) = if let Some((f, v)) = rest.split_once(':') {
        (unquote_filter_token(f.trim()), v.trim())
    } else {
        ("_tags".to_owned(), rest.trim())
    };
    if !negate
        && !raw_val.starts_with('"')
        && !raw_val.starts_with('\'')
        && let Some(stripped) = raw_val.strip_prefix('-')
    {
        negate = true;
        raw_val = stripped;
    }
    let val_str = unescape_algolia_value(&unquote_filter_token(raw_val));
    if field.is_empty() || val_str.is_empty() {
        return Ok(None);
    }

    // String facets distinguish "001" from "1". Only convert labels that round-trip exactly.
    let value = match val_str.parse::<i64>() {
        Ok(number) if number.to_string() == val_str => FilterValue::Int(number),
        _ => FilterValue::Str(val_str),
    };

    Ok(Some(OptionalFilter {
        field,
        value,
        score,
        negate,
    }))
}

fn extract_optional_score_suffix(raw: &str) -> Result<(&str, f64)> {
    let Some(stripped_end) = raw.strip_suffix('>') else {
        return Ok((raw, DEFAULT_OPTIONAL_FILTER_SCORE));
    };
    let Some(open_idx) = stripped_end.rfind('<') else {
        return Ok((raw, DEFAULT_OPTIONAL_FILTER_SCORE));
    };
    let Some(inside) = stripped_end.get(open_idx.saturating_add(1)..) else {
        return Ok((raw, DEFAULT_OPTIONAL_FILTER_SCORE));
    };
    let Some((key, val_str)) = inside.split_once('=') else {
        return Ok((raw, DEFAULT_OPTIONAL_FILTER_SCORE));
    };
    if !key.trim().eq_ignore_ascii_case("score") {
        return Ok((raw, DEFAULT_OPTIONAL_FILTER_SCORE));
    }
    let score = parse_finite_number(val_str.trim(), raw)?;
    let prefix = raw.get(..open_idx).unwrap_or("");
    Ok((prefix, score.as_f64()))
}

fn split_case_insensitive_to(s: &str) -> Option<(&str, &str)> {
    let lower = s.to_ascii_lowercase();
    let idx = lower.find(" to ")?;
    let lo = s.get(..idx)?;
    let hi = s.get(idx.saturating_add(4)..)?;
    Some((lo, hi))
}

fn parse_finite_number(raw: &str, context: &str) -> Result<Number> {
    let parsed: Number = raw.parse().map_err(|_| {
        SiltError::InvalidQuery(format!("invalid numeric value `{raw}` in `{context}`"))
    })?;
    if !parsed.is_finite() {
        return Err(SiltError::InvalidQuery(format!(
            "non-finite numeric value `{raw}` in `{context}`"
        )));
    }
    Ok(parsed)
}

/// Token emitted by the Algolia `filters` lexer.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    LParen,
    RParen,
    Colon,
    Op(NumericOp),
    Word(String),
    Quoted(String),
}

fn tokenize_algolia_filters(input: &str) -> Result<Vec<Token>> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0_usize;

    while let Some(&ch) = chars.get(i) {
        if ch.is_whitespace() {
            i = i.saturating_add(1);
            continue;
        }
        match ch {
            '(' => {
                tokens.push(Token::LParen);
                i = i.saturating_add(1);
            }
            ')' => {
                tokens.push(Token::RParen);
                i = i.saturating_add(1);
            }
            ':' => {
                tokens.push(Token::Colon);
                i = i.saturating_add(1);
            }
            '>' => {
                if chars.get(i.saturating_add(1)) == Some(&'=') {
                    tokens.push(Token::Op(NumericOp::Gte));
                    i = i.saturating_add(2);
                } else {
                    tokens.push(Token::Op(NumericOp::Gt));
                    i = i.saturating_add(1);
                }
            }
            '<' => {
                if chars.get(i.saturating_add(1)) == Some(&'=') {
                    tokens.push(Token::Op(NumericOp::Lte));
                    i = i.saturating_add(2);
                } else {
                    tokens.push(Token::Op(NumericOp::Lt));
                    i = i.saturating_add(1);
                }
            }
            '=' => {
                tokens.push(Token::Op(NumericOp::Eq));
                i = i.saturating_add(1);
            }
            '!' if chars.get(i.saturating_add(1)) == Some(&'=') => {
                tokens.push(Token::Op(NumericOp::Ne));
                i = i.saturating_add(2);
            }
            '"' | '\'' => {
                let quote = ch;
                i = i.saturating_add(1);
                let mut val = String::new();
                let mut closed = false;
                while let Some(&c) = chars.get(i) {
                    if c == '\\'
                        && let Some(&escaped) = chars.get(i.saturating_add(1))
                    {
                        val.push(escaped);
                        i = i.saturating_add(2);
                        continue;
                    }
                    if c == quote {
                        closed = true;
                        i = i.saturating_add(1);
                        break;
                    }
                    val.push(c);
                    i = i.saturating_add(1);
                }
                if !closed {
                    return Err(SiltError::InvalidQuery(
                        "unterminated quoted string in `filters`".to_owned(),
                    ));
                }
                tokens.push(Token::Quoted(val));
            }
            _ => {
                let mut word = String::new();
                while let Some(&c) = chars.get(i) {
                    if c.is_whitespace()
                        || matches!(c, '(' | ')' | ':' | '>' | '<' | '=' | '"' | '\'')
                    {
                        break;
                    }
                    if c == '!' && chars.get(i.saturating_add(1)) == Some(&'=') {
                        break;
                    }
                    word.push(c);
                    i = i.saturating_add(1);
                }
                if !word.is_empty() {
                    tokens.push(Token::Word(word));
                }
            }
        }
    }

    Ok(tokens)
}

struct FilterParser<'a> {
    tokens: &'a [Token],
    pos: usize,
}

impl<'a> FilterParser<'a> {
    const fn new(tokens: &'a [Token]) -> Self {
        Self { tokens, pos: 0 }
    }

    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    fn peek_offset(&self, offset: usize) -> Option<&'a Token> {
        self.tokens.get(self.pos.saturating_add(offset))
    }

    fn next(&mut self) -> Option<&'a Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos = self.pos.saturating_add(1);
        Some(tok)
    }

    fn parse_or(&mut self, depth: usize) -> Result<FilterExpr> {
        if depth > MAX_FILTER_DEPTH {
            return Err(SiltError::InvalidQuery(format!(
                "`filters` nesting depth exceeds maximum {MAX_FILTER_DEPTH}"
            )));
        }
        let mut items = vec![self.parse_and(depth)?];
        while matches!(self.peek(), Some(Token::Word(w)) if w == "OR") {
            let _ = self.next();
            items.push(self.parse_and(depth)?);
        }
        Ok(FilterExpr::or_all(items).unwrap_or(FilterExpr::Or {
            filters: Vec::new(),
        }))
    }

    fn parse_and(&mut self, depth: usize) -> Result<FilterExpr> {
        let mut items = vec![self.parse_not(depth)?];
        while matches!(self.peek(), Some(Token::Word(w)) if w == "AND") {
            let _ = self.next();
            items.push(self.parse_not(depth)?);
        }
        Ok(FilterExpr::and_all(items).unwrap_or(FilterExpr::And {
            filters: Vec::new(),
        }))
    }

    fn parse_not(&mut self, depth: usize) -> Result<FilterExpr> {
        if depth > MAX_FILTER_DEPTH {
            return Err(SiltError::InvalidQuery(format!(
                "`filters` nesting depth exceeds maximum {MAX_FILTER_DEPTH}"
            )));
        }
        if matches!(self.peek(), Some(Token::Word(w)) if w == "NOT") {
            let _ = self.next();
            let inner = self.parse_not(depth.saturating_add(1))?;
            return Ok(inner.negate());
        }
        self.parse_primary(depth)
    }

    fn parse_primary(&mut self, depth: usize) -> Result<FilterExpr> {
        match self.peek() {
            Some(Token::LParen) => {
                let _ = self.next();
                let expr = self.parse_or(depth.saturating_add(1))?;
                if !matches!(self.next(), Some(Token::RParen)) {
                    return Err(SiltError::InvalidQuery(
                        "expected closing `)` in `filters`".to_owned(),
                    ));
                }
                Ok(expr)
            }
            Some(Token::Word(w)) if w == "AND" || w == "OR" => Err(SiltError::InvalidQuery(
                format!("unexpected operator `{w}` in `filters`"),
            )),
            Some(Token::Word(_) | Token::Quoted(_)) => self.parse_predicate(),
            Some(other) => Err(SiltError::InvalidQuery(format!(
                "unexpected token `{other:?}` in `filters`"
            ))),
            None => Err(SiltError::InvalidQuery(
                "unexpected end of `filters` expression".to_owned(),
            )),
        }
    }

    fn parse_predicate(&mut self) -> Result<FilterExpr> {
        let (field_or_tag, was_quoted) = match self.next() {
            Some(Token::Word(w)) => (w.clone(), false),
            Some(Token::Quoted(q)) => (q.clone(), true),
            _ => {
                return Err(SiltError::InvalidQuery(
                    "expected field name or tag in `filters`".to_owned(),
                ));
            }
        };

        match self.peek() {
            Some(Token::Colon) => {
                let _ = self.next();
                self.parse_colon_predicate(field_or_tag)
            }
            Some(Token::Op(cmp)) => {
                let cmp = *cmp;
                let _ = self.next();
                let raw_num = match self.next() {
                    Some(Token::Word(w)) => w.as_str(),
                    Some(Token::Quoted(q)) => q.as_str(),
                    _ => {
                        return Err(SiltError::InvalidQuery(format!(
                            "expected numeric value after operator for `{field_or_tag}`"
                        )));
                    }
                };
                let value = parse_finite_number(raw_num, &field_or_tag)?;
                if field_or_tag.trim().is_empty() {
                    return Err(SiltError::InvalidQuery(
                        "numeric filter field name must not be empty".to_owned(),
                    ));
                }
                Ok(FilterExpr::Numeric {
                    field: field_or_tag,
                    cmp,
                    value,
                })
            }
            _ => {
                // Bare tag shorthand in Algolia `filters` (e.g., `sale AND NOT archived`) -> `_tags`.
                let tag = if was_quoted {
                    field_or_tag
                } else {
                    unescape_algolia_value(&field_or_tag)
                };
                if tag.is_empty() {
                    return Err(SiltError::InvalidQuery(
                        "empty tag predicate in `filters`".to_owned(),
                    ));
                }
                Ok(FilterExpr::Facet {
                    field: "_tags".to_owned(),
                    value: FilterValue::Str(tag),
                })
            }
        }
    }

    fn parse_colon_predicate(&mut self, field: String) -> Result<FilterExpr> {
        if field.trim().is_empty() {
            return Err(SiltError::InvalidQuery(
                "facet filter field name must not be empty".to_owned(),
            ));
        }
        let (raw_val, was_quoted) = match self.next() {
            Some(Token::Word(w)) => (w.clone(), false),
            Some(Token::Quoted(q)) => (q.clone(), true),
            _ => {
                return Err(SiltError::InvalidQuery(format!(
                    "expected filter value after `{field}:`"
                )));
            }
        };

        // Check for numeric range `field:min TO max`.
        if !was_quoted
            && matches!(self.peek(), Some(Token::Word(w)) if w.eq_ignore_ascii_case("TO"))
            && let Some(Token::Word(hi_str)) = self.peek_offset(1)
            && let Ok(lo) = parse_finite_number(&raw_val, &field)
            && let Ok(hi) = parse_finite_number(hi_str, &field)
        {
            let _ = self.next();
            let _ = self.next();
            return Ok(FilterExpr::NumericRange {
                field,
                gte: lo,
                lte: hi,
            });
        }

        let val = if was_quoted {
            raw_val
        } else {
            unescape_algolia_value(&raw_val)
        };
        let value = if !was_quoted && let Ok(int_v) = val.parse::<i64>() {
            FilterValue::Int(int_v)
        } else {
            FilterValue::Str(val)
        };
        Ok(FilterExpr::Facet { field, value })
    }
}

/// Parses an Algolia `filters` boolean expression string into a validated [`FilterExpr`] AST.
///
/// Supports `AND`, `OR`, `NOT`, parentheses, facet filters (`brand:Apple`, `area:"関東 > 東京都"`),
/// numeric comparisons (`price < 5000`, `price != 1000`), numeric ranges (`price:100 TO 500`),
/// and bare `_tags` predicates (`sale AND NOT archived`).
///
/// Returns `Ok(None)` when `input` is empty or whitespace-only.
///
/// # Errors
/// Returns [`SiltError::InvalidQuery`] on syntax errors, non-finite numeric values, or excessive nesting.
pub fn parse_algolia_filters(input: &str) -> Result<Option<FilterExpr>> {
    if input.trim().is_empty() {
        return Ok(None);
    }
    let tokens = tokenize_algolia_filters(input)?;
    if tokens.is_empty() {
        return Ok(None);
    }
    let mut parser = FilterParser::new(&tokens);
    let expr = parser.parse_or(0)?;
    if let Some(extra) = parser.peek() {
        return Err(SiltError::InvalidQuery(format!(
            "unexpected trailing token `{extra:?}` in `filters`"
        )));
    }
    expr.validate()?;
    Ok(Some(expr))
}

/// Values from `low` to `high`, both included.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ValueRange<T> {
    pub(crate) low: T,
    pub(crate) high: T,
}

impl<T: Copy + PartialOrd> ValueRange<T> {
    pub(crate) const fn new(low: T, high: T) -> Self {
        Self { low, high }
    }

    pub(crate) fn contains(self, value: T) -> bool {
        self.low <= value && value <= self.high
    }

    pub(crate) fn intersect(self, other: Self) -> Self {
        let low = if self.low < other.low {
            other.low
        } else {
            self.low
        };
        let high = if self.high > other.high {
            other.high
        } else {
            self.high
        };
        Self::new(low, high)
    }
}

impl ValueRange<f64> {
    pub(crate) const NONE: Self = Self::new(f64::INFINITY, f64::NEG_INFINITY);

    /// The smallest range with all values of both.
    pub(crate) const fn cover(self, other: Self) -> Self {
        Self::new(self.low.min(other.low), self.high.max(other.high))
    }
}

/// Condition on the values of a numeric column. Integers are compared as such, because an `f64` cannot
/// tell all of them apart.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ColumnTest {
    I64(ValueTest<i64>),
    U32(ValueTest<u32>),
    U16(ValueTest<u16>),
    U8(ValueTest<u8>),
    F32(ValueTest<f64>),
    F64(ValueTest<f64>),
}

impl ColumnTest {
    /// Returns tests for a column of `kind` that hold together exactly when [`NumericRange::matches`]
    /// does. There is at least one unless `range` has no bounds.
    pub(crate) fn of_range(
        range: &NumericRange,
        kind: ColumnKind,
    ) -> impl Iterator<Item = Self> + use<> {
        Self::of_bounds(range, kind, ValueTest::NotOutside)
    }

    /// Like [`Self::of_range`] for the range of a [`FilterExpr`], in which NaN never is.
    pub(crate) fn of_predicate(
        range: &NumericRange,
        kind: ColumnKind,
    ) -> impl Iterator<Item = Self> + use<> {
        Self::of_bounds(range, kind, ValueTest::Within)
    }

    fn of_bounds(
        range: &NumericRange,
        kind: ColumnKind,
        within: fn(ValueRange<f64>) -> ValueTest<f64>,
    ) -> impl Iterator<Item = Self> + use<> {
        let tests = match kind {
            ColumnKind::I64 => {
                let all = ValueRange::new(i64::MIN, i64::MAX);
                ValueTest::of_integers(range, all).map(|test| test.map(Self::I64))
            }
            ColumnKind::U32 => {
                let all = ValueRange::new(u32::MIN, u32::MAX);
                ValueTest::of_integers(range, all).map(|test| test.map(Self::U32))
            }
            ColumnKind::U16 => {
                let all = ValueRange::new(u16::MIN, u16::MAX);
                ValueTest::of_integers(range, all).map(|test| test.map(Self::U16))
            }
            ColumnKind::U8 => {
                let all = ValueRange::new(u8::MIN, u8::MAX);
                ValueTest::of_integers(range, all).map(|test| test.map(Self::U8))
            }
            ColumnKind::F32 => ValueTest::of_floats(range, within).map(|test| test.map(Self::F32)),
            ColumnKind::F64 => ValueTest::of_floats(range, within).map(|test| test.map(Self::F64)),
        };
        tests.into_iter().flatten()
    }

    /// Returns the one test that holds when both do, if there is such a test.
    pub(crate) fn merge(self, other: Self) -> Option<Self> {
        match (self, other) {
            (Self::I64(a), Self::I64(b)) => a.merge(b).map(Self::I64),
            (Self::U32(a), Self::U32(b)) => a.merge(b).map(Self::U32),
            (Self::U16(a), Self::U16(b)) => a.merge(b).map(Self::U16),
            (Self::U8(a), Self::U8(b)) => a.merge(b).map(Self::U8),
            (Self::F32(a), Self::F32(b)) => a.merge(b).map(Self::F32),
            (Self::F64(a), Self::F64(b)) => a.merge(b).map(Self::F64),
            _ => None,
        }
    }

    /// Returns whether this holds for the `value` of a column of its kind.
    pub(crate) fn accepts(self, value: Number) -> bool {
        match (self, value) {
            (Self::I64(test), Number::Int(value)) => test.accepts(value),
            (Self::U32(test), Number::Int(value)) => {
                u32::try_from(value).is_ok_and(|value| test.accepts(value))
            }
            (Self::U16(test), Number::Int(value)) => {
                u16::try_from(value).is_ok_and(|value| test.accepts(value))
            }
            (Self::U8(test), Number::Int(value)) => {
                u8::try_from(value).is_ok_and(|value| test.accepts(value))
            }
            (Self::F32(test) | Self::F64(test), Number::Float(value)) => test.accepts(value),
            _ => false,
        }
    }

    /// Clears bit `i` of `bits` unless this holds for element `i` of `column`.
    pub(crate) fn retain(self, column: &[u8], bits: &mut [u8]) {
        match self {
            Self::I64(test) => test.retain(column, bits, i64::from_le_bytes),
            Self::U32(test) => test.retain(column, bits, u32::from_le_bytes),
            Self::U16(test) => test.retain(column, bits, u16::from_le_bytes),
            Self::U8(test) => test.retain(column, bits, u8::from_le_bytes),
            Self::F32(test) => test.retain(column, bits, |raw| f32::from_le_bytes(raw).into()),
            Self::F64(test) => test.retain(column, bits, f64::from_le_bytes),
        }
    }

    /// Returns the documents of `docs` for whose element of `column` this holds.
    pub(crate) fn select(self, column: &[u8], docs: &RoaringBitmap) -> Result<RoaringBitmap> {
        match self {
            Self::I64(test) => test.select(column, docs, i64::from_le_bytes),
            Self::U32(test) => test.select(column, docs, u32::from_le_bytes),
            Self::U16(test) => test.select(column, docs, u16::from_le_bytes),
            Self::U8(test) => test.select(column, docs, u8::from_le_bytes),
            Self::F32(test) => test.select(column, docs, |raw| f32::from_le_bytes(raw).into()),
            Self::F64(test) => test.select(column, docs, f64::from_le_bytes),
        }
    }
}

/// Condition on a value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ValueTest<T> {
    Within(ValueRange<T>),
    /// Neither below nor above the range, which also holds for NaN.
    NotOutside(ValueRange<T>),
    NotEqual(T),
}

impl<T: Copy + PartialOrd + Into<i128> + TryFrom<i128>> ValueTest<T> {
    /// Returns tests for integers in the range `all` of their type.
    fn of_integers(range: &NumericRange, all: ValueRange<T>) -> [Option<Self>; 2] {
        // The first integer above a bound follows the last one that is not above it.
        let above = |bound| floor(bound).saturating_add(1);
        let below = |bound| ceil(bound).saturating_sub(1);
        let lows = [range.gte.map(ceil), range.gt.map(above)];
        let highs = [range.lte.map(floor), range.lt.map(below)];
        let low = lows.into_iter().flatten().max();
        let high = highs.into_iter().flatten().min();

        let within = (low.is_some() || high.is_some()).then(|| {
            let low = low.unwrap_or(i128::MIN).max(all.low.into());
            let high = high.unwrap_or(i128::MAX).min(all.high.into());
            match (T::try_from(low), T::try_from(high)) {
                (Ok(low), Ok(high)) => ValueRange::new(low, high),
                _ => ValueRange::new(all.high, all.low),
            }
        });
        let not_equal = range.ne.map(|bound| match T::try_from(floor(bound)) {
            Ok(value) if floor(bound) == ceil(bound) => Self::NotEqual(value),
            _ => Self::Within(all),
        });
        [within.map(Self::Within), not_equal]
    }
}

/// Returns the largest integer that is not above `bound`.
fn floor(bound: Number) -> i128 {
    match bound {
        Number::Int(value) => value.into(),
        Number::Float(value) => f64_to_i128(value.floor()),
    }
}

/// Returns the smallest integer that is not below `bound`.
fn ceil(bound: Number) -> i128 {
    match bound {
        Number::Int(value) => value.into(),
        Number::Float(value) => f64_to_i128(value.ceil()),
    }
}

impl ValueTest<f64> {
    /// Returns tests for floating point numbers, of which `within` makes the one for a range.
    fn of_floats(range: &NumericRange, within: fn(ValueRange<f64>) -> Self) -> [Option<Self>; 2] {
        let at_least = |low| ValueRange::new(low, f64::INFINITY);
        let at_most = |high| ValueRange::new(f64::NEG_INFINITY, high);
        let bounds = [
            range.gte.map(|bound| at_least(bound.as_f64())),
            range.gt.map(|bound| at_least(bound.as_f64().next_up())),
            range.lte.map(|bound| at_most(bound.as_f64())),
            range.lt.map(|bound| at_most(bound.as_f64().next_down())),
        ];
        let allowed = bounds.into_iter().flatten().reduce(ValueRange::intersect);
        let not_equal = range.ne.map(|bound| Self::NotEqual(bound.as_f64()));
        [allowed.map(within), not_equal]
    }
}

impl<T: Copy + PartialOrd> ValueTest<T> {
    fn merge(self, other: Self) -> Option<Self> {
        match (self, other) {
            (Self::Within(a), Self::Within(b)) => Some(Self::Within(a.intersect(b))),
            (Self::NotOutside(a), Self::NotOutside(b)) => Some(Self::NotOutside(a.intersect(b))),
            _ => None,
        }
    }

    fn accepts(self, value: T) -> bool {
        match self {
            Self::Within(range) => range.contains(value),
            Self::NotOutside(range) => !(value < range.low || value > range.high),
            Self::NotEqual(other) => value != other,
        }
    }

    /// Returns the documents of `docs` for which this accepts the value that `decode` gives.
    fn select<const N: usize>(
        self,
        column: &[u8],
        docs: &RoaringBitmap,
        decode: impl Fn([u8; N]) -> T,
    ) -> Result<RoaringBitmap> {
        let mut kept = Vec::new();
        visit_elements(column, docs, |doc_id, raw| {
            if self.accepts(decode(raw)) {
                kept.push(doc_id);
            }
        })?;
        doc_id_bitmap(kept.into_iter())
    }

    /// Clears bit `i` of `bits` unless this accepts the value that `decode` gives for element `i` of
    /// `column`. Tests are told apart once per column, so that each has a loop without branches.
    fn retain<const N: usize>(self, column: &[u8], bits: &mut [u8], decode: impl Fn([u8; N]) -> T) {
        match self {
            Self::Within(ValueRange { low, high }) => retain_bits(column, bits, |raw| {
                let value = decode(raw);
                u8::from(low <= value) & u8::from(value <= high)
            }),
            Self::NotOutside(ValueRange { low, high }) => retain_bits(column, bits, |raw| {
                let value = decode(raw);
                1 ^ (u8::from(value < low) | u8::from(value > high))
            }),
            Self::NotEqual(other) => retain_bits(column, bits, |raw| {
                let value = decode(raw);
                1 ^ (u8::from(value <= other) & u8::from(value >= other))
            }),
        }
    }
}

/// Clears bit `i` of `bits` where `accepts` returns zero instead of one for element `i` of `column`.
fn retain_bits<const N: usize>(column: &[u8], bits: &mut [u8], accepts: impl Fn([u8; N]) -> u8) {
    let (values, _) = column.as_chunks::<N>();
    let mut blocks = values.chunks(64);
    for bytes in bits.chunks_mut(8) {
        let block = blocks.next().unwrap_or(&[]);
        // Spares reading the values where conditions on other columns have left nothing.
        if bytes.iter().all(|&byte| byte == 0) {
            continue;
        }
        let mut groups = block.chunks(8);
        for byte in bytes {
            let mut flags = [0_u8; 8];
            let group = groups.next().unwrap_or(&[]);
            // A group of known length leaves a loop that the compiler can unroll and vectorize.
            if let Ok(full) = <&[[u8; N]; 8]>::try_from(group) {
                flags = full.map(&accepts);
            } else {
                for (flag, &raw) in flags.iter_mut().zip(group) {
                    *flag = accepts(raw);
                }
            }
            *byte &= pack_bits(flags);
        }
    }
}

/// Returns a byte whose bit `i` is `flags[i]`, each of which has to be zero or one.
///
/// The multiplication moves all flags to the top byte at once, which leaves a loop over them that the
/// compiler can vectorize.
const fn pack_bits(flags: [u8; 8]) -> u8 {
    let [packed, ..] = u64::from_le_bytes(flags)
        .wrapping_mul(0x0102_0408_1020_4080)
        .to_be_bytes();
    packed
}

/// Calls `visit` with every document of `docs` and its element of `column`.
pub(crate) fn visit_elements<const N: usize>(
    column: &[u8],
    docs: &RoaringBitmap,
    mut visit: impl FnMut(DocId, [u8; N]),
) -> Result<()> {
    let (values, _) = column.as_chunks::<N>();
    visit_docs(docs, |raw_id| {
        let value = values
            .get(to_index(raw_id))
            .ok_or_else(|| SiltError::InvalidFormat(format!("doc_id {raw_id} out of bounds")))?;
        visit(DocId(raw_id), *value);
        Ok(())
    })
}

/// Calls `visit` for every document of `docs` in ascending order until it fails.
///
/// A `for` loop over a bitmap looks for the next container after every document. This takes whole
/// containers at a time instead, and does not read the bitmap at all if it has no gaps, which is the
/// case when a query matches every document.
#[inline]
pub(crate) fn visit_docs(
    docs: &RoaringBitmap,
    mut visit: impl FnMut(u32) -> Result<()>,
) -> Result<()> {
    if let (Some(first), Some(last)) = (docs.min(), docs.max())
        && u64::from(last.saturating_sub(first)).saturating_add(1) == docs.len()
    {
        return (first..=last).try_for_each(visit);
    }
    let mut failure = None;
    docs.iter().for_each(|raw_id| {
        if failure.is_none()
            && let Err(error) = visit(raw_id)
        {
            failure = Some(error);
        }
    });
    failure.map_or(Ok(()), Err)
}

/// Returns the documents of `docs` that `accepts` holds for.
#[inline]
pub(crate) fn filter_docs(
    docs: &RoaringBitmap,
    mut accepts: impl FnMut(u32) -> Result<bool>,
) -> Result<RoaringBitmap> {
    let mut kept = Vec::new();
    visit_docs(docs, |raw_id| {
        if accepts(raw_id)? {
            kept.push(DocId(raw_id));
        }
        Ok(())
    })?;
    doc_id_bitmap(kept.into_iter())
}

pub(crate) fn subtract_docs(docs: &mut RoaringBitmap, excluded: &RoaringBitmap) {
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "RoaringBitmap SubAssign performs set difference (andnot) without integer overflow"
    )]
    {
        *docs -= excluded;
    }
}

/// Builds a bitmap from documents in ascending order.
pub(crate) fn doc_id_bitmap(doc_ids: impl Iterator<Item = DocId>) -> Result<RoaringBitmap> {
    RoaringBitmap::from_sorted_iter(doc_ids.map(DocId::as_u32))
        .map_err(|_| SiltError::InvalidFormat("documents are not in ascending order".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_complex_algolia_filters_ast() -> Result<()> {
        let parsed = parse_algolia_filters(
            "brand:Apple AND NOT status:sold AND (price < 5000 OR sale:true)",
        )?
        .ok_or_else(|| SiltError::InvalidQuery("expected AST".to_owned()))?;

        let expected = FilterExpr::And {
            filters: vec![
                FilterExpr::Facet {
                    field: "brand".to_owned(),
                    value: FilterValue::Str("Apple".to_owned()),
                },
                FilterExpr::Not {
                    filter: Box::new(FilterExpr::Facet {
                        field: "status".to_owned(),
                        value: FilterValue::Str("sold".to_owned()),
                    }),
                },
                FilterExpr::Or {
                    filters: vec![
                        FilterExpr::Numeric {
                            field: "price".to_owned(),
                            cmp: NumericOp::Lt,
                            value: Number::Int(5000),
                        },
                        FilterExpr::Facet {
                            field: "sale".to_owned(),
                            value: FilterValue::Str("true".to_owned()),
                        },
                    ],
                },
            ],
        };
        assert_eq!(parsed, expected);
        assert_eq!(parsed.leaf_count(), 4);
        Ok(())
    }

    #[test]
    fn parses_ranges_ne_quoted_and_bare_tags() -> Result<()> {
        let expr = parse_algolia_filters(
            r#"price:100 TO 500 AND price != 250 AND area.lvl0:"関東 > 東京都" AND NOT archived"#,
        )?
        .ok_or_else(|| SiltError::InvalidQuery("expected AST".to_owned()))?;

        assert_eq!(expr.leaf_count(), 4);
        if let FilterExpr::And { filters } = expr {
            assert_eq!(
                filters.first(),
                Some(&FilterExpr::NumericRange {
                    field: "price".to_owned(),
                    gte: Number::Int(100),
                    lte: Number::Int(500),
                })
            );
            assert_eq!(
                filters.get(1),
                Some(&FilterExpr::Numeric {
                    field: "price".to_owned(),
                    cmp: NumericOp::Ne,
                    value: Number::Int(250),
                })
            );
            assert_eq!(
                filters.get(2),
                Some(&FilterExpr::Facet {
                    field: "area.lvl0".to_owned(),
                    value: FilterValue::Str("関東 > 東京都".to_owned()),
                })
            );
            assert_eq!(
                filters.get(3),
                Some(&FilterExpr::Not {
                    filter: Box::new(FilterExpr::Facet {
                        field: "_tags".to_owned(),
                        value: FilterValue::Str("archived".to_owned()),
                    }),
                })
            );
        } else {
            return Err(SiltError::InvalidQuery("expected And root".to_owned()));
        }
        Ok(())
    }

    #[test]
    fn keeps_integers_exact() -> Result<()> {
        const ID: i64 = (1 << 53) + 1;
        let field = || "id".to_owned();
        let equals = Some(FilterExpr::Numeric {
            field: field(),
            cmp: NumericOp::Eq,
            value: ID.into(),
        });
        assert_eq!(parse_algolia_filters(&format!("id = {ID}"))?, equals);
        assert_eq!(parse_numeric_filter_atom(&format!("id={ID}"))?, equals);

        let range = Some(FilterExpr::NumericRange {
            field: field(),
            gte: (-ID).into(),
            lte: ID.into(),
        });
        assert_eq!(parse_algolia_filters(&format!("id:-{ID} TO {ID}"))?, range);
        assert_eq!(
            parse_numeric_filter_atom(&format!("id:-{ID} to {ID}"))?,
            range
        );
        Ok(())
    }

    #[test]
    fn writes_what_it_parses() -> Result<()> {
        for (input, expected) in [
            ("brand:Apple", "brand:Apple"),
            ("  category_id:10 ", "category_id:10"),
            (r#"code:"10""#, r#"code:"10""#),
            ("area:'関東 > 東京都'", r#"area:"関東 > 東京都""#),
            ("産地:京都", "産地:京都"),
            (r"tag:\-new", r#"tag:"-new""#),
            (r#"title:"a \"b\" \\ c""#, r#"title:"a \"b\" \\ c""#),
            (r#""my field":x"#, r#""my field":x"#),
            (r#""NOT":x"#, r#""NOT":x"#),
            ("sale AND NOT archived", "_tags:sale AND NOT _tags:archived"),
            ("price >= 1.5", "price >= 1.5"),
            ("price!=250", "price != 250"),
            ("price:100 TO 500", "price:100 TO 500"),
            (
                "a:1 OR b:2 AND NOT (c:3 OR d < -4)",
                "a:1 OR (b:2 AND NOT (c:3 OR d < -4))",
            ),
            ("NOT NOT a:1", "NOT NOT a:1"),
        ] {
            let parsed = parse_algolia_filters(input)?;
            let written = parsed.as_ref().map(ToString::to_string);
            assert_eq!(written.as_deref(), Some(expected));
            assert_eq!(parse_algolia_filters(expected)?, parsed, "{input}");
        }
        Ok(())
    }

    #[test]
    fn rejects_malformed_and_deeply_nested_filters() {
        assert!(parse_algolia_filters("(brand:Apple").is_err());
        assert!(parse_algolia_filters("brand:\"unterminated").is_err());
        assert!(parse_algolia_filters("brand:Apple AND").is_err());
        assert!(parse_algolia_filters("OR brand:Apple").is_err());
        assert!(parse_algolia_filters("price >= notanumber").is_err());

        let deep = format!(
            "{}brand:Apple{}",
            "(".repeat(MAX_FILTER_DEPTH + 5),
            ")".repeat(MAX_FILTER_DEPTH + 5)
        );
        assert!(parse_algolia_filters(&deep).is_err());
    }

    #[test]
    fn optional_filters_preserve_numeric_looking_labels() -> Result<()> {
        for atom in ["code:001<score=10>", r#"code:"001"<score=10>"#] {
            assert_eq!(
                parse_optional_filter_atom(atom)?.map(|filter| filter.value),
                Some(FilterValue::Str("001".to_owned()))
            );
        }
        Ok(())
    }

    #[test]
    fn parses_optional_facet_tag_and_numeric_atoms() -> Result<()> {
        assert_eq!(
            parse_facet_filter_atom("-status:sold"),
            Some((true, "status".to_owned(), "sold".to_owned()))
        );
        assert_eq!(
            parse_facet_filter_atom("status:-sold"),
            Some((true, "status".to_owned(), "sold".to_owned()))
        );
        assert_eq!(
            parse_facet_filter_atom(r"area.lvl0:\-Special"),
            Some((false, "area.lvl0".to_owned(), "-Special".to_owned()))
        );
        assert_eq!(
            parse_facet_filter_atom(r"-area.lvl0:\-Special"),
            Some((true, "area.lvl0".to_owned(), "-Special".to_owned()))
        );
        assert_eq!(
            parse_optional_filter_atom("brand:-Sony<score=2.5>")?,
            Some(OptionalFilter {
                field: "brand".to_owned(),
                value: FilterValue::Str("Sony".to_owned()),
                score: 2.5,
                negate: true,
            })
        );
        assert_eq!(
            parse_tag_filter_atom("-archived"),
            Some((true, "archived".to_owned()))
        );
        assert_eq!(
            parse_numeric_filter_atom("price != 1000")?,
            Some(FilterExpr::Numeric {
                field: "price".to_owned(),
                cmp: NumericOp::Ne,
                value: Number::Int(1000),
            })
        );
        assert_eq!(
            parse_optional_filter_atom("-brand:Sony<score=2.5>")?,
            Some(OptionalFilter {
                field: "brand".to_owned(),
                value: FilterValue::Str("Sony".to_owned()),
                score: 2.5,
                negate: true,
            })
        );
        assert_eq!(
            parse_optional_filter_atom("category_id:10<score=3>")?,
            Some(OptionalFilter {
                field: "category_id".to_owned(),
                value: FilterValue::Int(10),
                score: 3.0,
                negate: false,
            })
        );
        Ok(())
    }
}

#[cfg(test)]
mod column_tests {
    use super::*;

    const KINDS: [ColumnKind; 6] = [
        ColumnKind::I64,
        ColumnKind::U32,
        ColumnKind::U16,
        ColumnKind::U8,
        ColumnKind::F32,
        ColumnKind::F64,
    ];

    /// Integers at the limits of the column types and of what an `f64` can tell apart.
    const INTEGERS: [i64; 20] = [
        i64::MIN,
        i64::MIN + 1,
        -(1 << 53) - 1,
        -(1 << 53),
        -2,
        -1,
        0,
        1,
        7,
        255,
        256,
        65_535,
        65_536,
        (1 << 32) - 1,
        1 << 32,
        1 << 53,
        (1 << 53) + 1,
        (1 << 53) + 2,
        i64::MAX - 1,
        i64::MAX,
    ];

    const FLOATS: [f64; 12] = [
        f64::NEG_INFINITY,
        f64::MIN,
        -1.5,
        -0.0,
        0.0,
        f64::MIN_POSITIVE,
        1.0,
        1.0 + f64::EPSILON,
        7.0,
        f64::MAX,
        f64::INFINITY,
        f64::NAN,
    ];

    const SMALL_FLOATS: [f32; 10] = [
        f32::NEG_INFINITY,
        f32::MIN,
        -1.5,
        -0.0,
        0.0,
        1.0,
        1.0 + f32::EPSILON,
        7.0,
        f32::INFINITY,
        f32::NAN,
    ];

    /// Returns values of a column of `kind` and how it stores them.
    fn elements(kind: ColumnKind) -> Vec<(Number, Vec<u8>)> {
        match kind {
            ColumnKind::I64 => INTEGERS
                .iter()
                .map(|&value| (value.into(), value.to_le_bytes().to_vec()))
                .collect(),
            ColumnKind::U32 => INTEGERS
                .iter()
                .filter_map(|&value| u32::try_from(value).ok())
                .map(|value| (value.into(), value.to_le_bytes().to_vec()))
                .collect(),
            ColumnKind::U16 => INTEGERS
                .iter()
                .filter_map(|&value| u16::try_from(value).ok())
                .map(|value| (u32::from(value).into(), value.to_le_bytes().to_vec()))
                .collect(),
            ColumnKind::U8 => INTEGERS
                .iter()
                .filter_map(|&value| u8::try_from(value).ok())
                .map(|value| (u32::from(value).into(), vec![value]))
                .collect(),
            ColumnKind::F32 => SMALL_FLOATS
                .iter()
                .map(|&value| (f64::from(value).into(), value.to_le_bytes().to_vec()))
                .collect(),
            ColumnKind::F64 => FLOATS
                .iter()
                .map(|&value| (value.into(), value.to_le_bytes().to_vec()))
                .collect(),
        }
    }

    /// Bounds that are values of a column, between two of them, or past all of them.
    fn bounds() -> Vec<Number> {
        let between = [-0.5, 0.5, 6.5, 4_294_967_295.5, 9_007_199_254_740_992.0];
        let past = [-9_223_372_036_854_775_808.0, 9_223_372_036_854_775_808.0];
        FLOATS
            .into_iter()
            .chain(between)
            .chain(past)
            .filter(|bound| bound.is_finite())
            .map(Number::Float)
            .chain(INTEGERS.map(Number::Int))
            .collect()
    }

    fn all_accept(tests: &[ColumnTest], value: Number) -> bool {
        tests.iter().all(|test| test.accepts(value))
    }

    #[test]
    fn tests_of_a_range_agree_with_it() {
        let bounds: Vec<Option<Number>> = std::iter::once(None)
            .chain(bounds().into_iter().map(Some))
            .collect();
        let pick = |seed: usize| bounds[seed % bounds.len()];
        for kind in KINDS {
            for seed in 0..12_000 {
                let range = NumericRange {
                    gte: pick(seed),
                    gt: pick(seed / 3),
                    lte: pick(seed / 5),
                    lt: pick(seed / 7),
                    ne: pick(seed / 11),
                };
                let tests: Vec<_> = ColumnTest::of_range(&range, kind).collect();
                assert_eq!(tests.is_empty(), range == NumericRange::default());
                for (value, _) in elements(kind) {
                    let expected = range.matches(value);
                    assert_eq!(
                        all_accept(&tests, value),
                        expected,
                        "{range:?} on {value:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn tests_of_a_predicate_agree_with_it() {
        use NumericOp::{Eq, Gt, Gte, Lt, Lte, Ne};
        let field = || "price".to_owned();
        for kind in KINDS {
            let agree = |clause: &FilterExpr, expected: &dyn Fn(Number) -> bool| {
                let (name, range) = clause.as_numeric_range().unwrap();
                let tests: Vec<_> = ColumnTest::of_predicate(&range, kind).collect();
                assert!(name == "price" && !tests.is_empty());
                for (value, _) in elements(kind) {
                    let accepted = all_accept(&tests, value);
                    assert_eq!(accepted, expected(value), "{clause:?} on {value:?}");
                }
            };
            for bound in bounds() {
                for cmp in [Eq, Ne, Gt, Gte, Lt, Lte] {
                    let clause = FilterExpr::Numeric {
                        field: field(),
                        cmp,
                        value: bound,
                    };
                    agree(&clause, &|value| cmp.matches(value, bound));
                }
                for lte in bounds() {
                    let clause = FilterExpr::NumericRange {
                        field: field(),
                        gte: bound,
                        lte,
                    };
                    agree(&clause, &|value| {
                        Gte.matches(value, bound) && Lte.matches(value, lte)
                    });
                }
            }
        }
    }

    #[test]
    fn merged_tests_hold_when_both_do() {
        let bounds = bounds();
        let above = |bound| NumericRange {
            gt: Some(bound),
            ..NumericRange::default()
        };
        let below = |bound| NumericRange {
            lt: Some(bound),
            ..NumericRange::default()
        };
        for kind in KINDS {
            let mut pairs = 0;
            for (&low, &high) in bounds
                .iter()
                .flat_map(|a| bounds.iter().map(move |b| (a, b)))
            {
                let (low, high) = (above(low), below(high));
                for (a, b) in ColumnTest::of_range(&low, kind)
                    .zip(ColumnTest::of_range(&high, kind))
                    .chain(
                        ColumnTest::of_predicate(&low, kind)
                            .zip(ColumnTest::of_predicate(&high, kind)),
                    )
                {
                    let merged = a.merge(b).unwrap();
                    pairs += 1;
                    for (value, _) in elements(kind) {
                        let both = a.accepts(value) && b.accepts(value);
                        assert_eq!(merged.accepts(value), both, "{a:?} {b:?} on {value:?}");
                    }
                }
            }
            assert_eq!(pairs, 2 * bounds.len() * bounds.len());
        }

        let within = ValueTest::Within(ValueRange::new(0.0, 1.0));
        assert_eq!(within.merge(ValueTest::NotEqual(1.0)), None);
        assert_eq!(
            within.merge(ValueTest::NotOutside(ValueRange::new(0.0, 1.0))),
            None
        );
        assert_eq!(ColumnTest::F64(within).merge(ColumnTest::F32(within)), None);
    }

    #[test]
    fn scans_keep_exactly_the_accepted_elements() {
        let range = NumericRange {
            gte: Some((-1.5).into()),
            lt: Some(((1_i64 << 53) + 1).into()),
            ne: Some(0.into()),
            ..NumericRange::default()
        };
        let docs = |bits: &[u8]| RoaringBitmap::from_lsb0_bytes(0, bits);
        for (kind, len) in KINDS
            .into_iter()
            .flat_map(|kind| [0_usize, 1, 7, 8, 9, 63, 64, 65, 200, 1_000].map(|len| (kind, len)))
        {
            let pool = elements(kind);
            let stored: Vec<_> = (0..len)
                .map(|i| &pool[(i * i + i / 3) % pool.len()])
                .collect();
            let column: Vec<u8> = stored.iter().flat_map(|(_, raw)| raw.clone()).collect();
            let tests: Vec<_> = ColumnTest::of_range(&range, kind)
                .chain(ColumnTest::of_predicate(&range, kind))
                .collect();
            assert_eq!(tests.len(), 4);
            // The second mask leaves whole blocks empty.
            for mask in [u8::MAX, 0b0101_1010] {
                let mut bits = vec![mask; len.div_ceil(8)];
                for byte in bits.iter_mut().skip(16).take(40) {
                    *byte &= mask.wrapping_add(1);
                }
                let mut scope = docs(&bits);
                scope.remove_range(u32::try_from(len).unwrap()..);
                for test in &tests {
                    let mut expected = scope.clone();
                    for (raw_id, (value, _)) in (0_u32..).zip(&stored) {
                        if !test.accepts(*value) {
                            expected.remove(raw_id);
                        }
                    }
                    let mut kept = bits.clone();
                    test.retain(&column, &mut kept);
                    assert_eq!(docs(&kept), expected, "{test:?}, {len} values");
                    let selected = test.select(&column, &scope).unwrap();
                    assert_eq!(selected, expected, "{test:?}, {len} values");
                }
            }
        }
    }
}

#[cfg(test)]
mod doc_set_tests {
    use super::*;

    fn sets() -> Vec<RoaringBitmap> {
        let mut with_gap: RoaringBitmap = (0..200_000).collect();
        with_gap.remove(70_000);
        vec![
            RoaringBitmap::new(),
            RoaringBitmap::from_iter([7]),
            (0..200_000).collect(),
            (65_530..65_550).collect(),
            with_gap,
            (0..300_000).filter(|id| id % 7 == 3).collect(),
            RoaringBitmap::from_iter([0, u32::MAX]),
        ]
    }

    #[test]
    fn visit_docs_sees_the_same_documents_as_a_loop() {
        for docs in sets() {
            let mut visited = Vec::new();
            visit_docs(&docs, |raw_id| {
                visited.push(raw_id);
                Ok(())
            })
            .unwrap();
            assert_eq!(visited, docs.iter().collect::<Vec<_>>());
        }
    }

    #[test]
    fn visit_docs_stops_at_the_first_failure() {
        for docs in sets().iter().filter(|docs| docs.len() > 5) {
            let mut calls = 0;
            let outcome = visit_docs(docs, |_| {
                calls += 1;
                if calls == 3 {
                    return Err(SiltError::InvalidQuery("stop".to_owned()));
                }
                Ok(())
            });
            assert!(outcome.is_err());
            assert_eq!(calls, 3);
        }
    }

    #[test]
    fn filter_docs_keeps_what_is_accepted() {
        for docs in sets() {
            let kept = filter_docs(&docs, |raw_id| Ok(raw_id % 3 == 0)).unwrap();
            let expected: RoaringBitmap = docs.iter().filter(|raw_id| raw_id % 3 == 0).collect();
            assert_eq!(kept, expected);
        }
    }
}
