//! Pure Rust read-only search engine core for Silt.
//!
//! `unsafe` is strictly isolated to `mmap` (enabled by default on non-Wasm targets); all other
//! modules enforce `#![forbid(unsafe_code)]`.

pub mod ascii_substring;
pub mod automaton;
pub mod budget;
pub mod crypto;
pub mod defaults;
pub mod error;
pub mod facets;
pub mod filter;
pub mod format;
pub mod geo;
pub mod highlight;
pub mod index;
pub mod infix;
pub mod language;
pub mod merchandising;
#[cfg(all(feature = "mmap", not(target_family = "wasm")))]
pub mod mmap;
pub mod parts;
pub mod policy;
pub mod positions;
pub mod postings;
pub mod query;
pub mod reference;
pub mod search_log;
pub mod spacing;
pub mod spelling;
pub mod stored;
pub mod synth;
pub mod text;
pub mod types;
pub mod wand;

pub use budget::{MemoryBudget, MemoryReservation};
pub use crypto::{
    CipherKind, ENCRYPTED_HEADER_SIZE, ENCRYPTED_MAGIC, ENCRYPTED_VERSION, EncryptedHeader,
    KdfKind, RAW_KEY_LEN, SiltKey, decrypt_silt_bytes, encrypt_silt_bytes,
    inspect_encrypted_header, is_encrypted_silt,
};
pub use defaults::{LoweredDefault, SearchDefaults};
pub use error::{Result, SiltError};
pub use filter::{
    DEFAULT_OPTIONAL_FILTER_SCORE, FilterExpr, FilterValue, MAX_FILTER_DEPTH, NumericOp,
    OptionalFilter, OptionalFilterGroup, parse_algolia_filters, parse_facet_filter_atom,
    parse_numeric_filter_atom, parse_optional_filter_atom, parse_tag_filter_atom,
    unescape_algolia_value, unquote_filter_token,
};
pub use format::{
    DEFAULT_HIERARCHICAL_SEPARATOR, FacetFieldMeta, FacetOrdering, FacetOrderingFacets,
    FacetOrderingValues, FastFieldKind, FastFieldMeta, FileFooter, FileHeader,
    HierarchicalFacetMeta, IndexMetadata, RenderingContent, SectionKind, TermTableEntry,
    TextFieldMeta, TocEntry,
};
pub use geo::{
    AroundPrecision, AroundPrecisionRange, AroundRadius, EARTH_RADIUS_METERS, GEO_LAT_COLUMN,
    GEO_LNG_COLUMN, GeoBoundingBox, GeoPoint, GeoPolygon, MAX_GEO_BOUNDING_BOXES,
    MAX_GEO_POLYGON_VERTICES, MAX_GEO_POLYGONS, MatchedGeoLocation, haversine_distance_meters,
    haversine_distance_u64, parse_inside_bounding_box_value, parse_inside_polygon_value,
};
pub use highlight::{
    DEFAULT_HIGHLIGHT_POST_TAG, DEFAULT_HIGHLIGHT_PRE_TAG, DEFAULT_SNIPPET_ELLIPSIS_TEXT,
    DEFAULT_SNIPPET_WORDS, HighlightField, HighlightMatchLevel, HighlightNode, SnippetField,
    SnippetNode, escape_html, highlight_text, highlight_text_escaped, parse_snippet_attribute_spec,
};
pub use index::{Index, IndexInfo, SearchScratch};
pub use language::{
    ActiveLanguages, LanguageOption, apply_stop_word_removal, expand_plural_and_variant_forms,
    is_stop_word, parse_language_option_str,
};
pub use merchandising::{BoostNorm, MerchandisingRule, RuleAction};
pub use policy::{PageLimits, PolicyInfo};
pub use positions::PositionEntryInput;
pub use query::{
    DEFAULT_RATING_FACET_MAX, DistinctConfig, DiversityConfig, FacetBucket, FacetSortOrder,
    FacetStats, FilterPredicate, MAX_RATING_FACET_STARS, MatchKind, NumericRange, Query, QueryType,
    RankingInfo, RatingFacetSpec, RemoveWordsIfNoResults, ScoreExplain, SearchHit, SearchPolicy,
    SearchResponse, SortOrder, SortSpec, TermExplain, TypoToleranceMode, generate_query_id,
};
pub use reference::{
    ReferenceDocument, ReferenceEngine, ReferenceRule, ReferenceSchema, ReferenceSearchOptions,
    ReferenceTextField,
};
pub use search_log::{MAX_LOG_HIT_IDS, MAX_LOG_TEXT_BYTES, SearchLogRecord};
pub use synth::{CatalogPreset, SyntheticCatalogIter, SyntheticItem};
pub use types::{ByteOffset, CharSpan, DocId, FieldId, Number, TermId};
pub use wand::WandStats;

/// Magic bytes at the start of every `.silt` v1 file.
pub const FORMAT_MAGIC: [u8; 8] = *b"SILTIDX\0";

/// Magic bytes at the end of every `.silt` v1 file footer.
pub const FOOTER_MAGIC: [u8; 4] = *b"TLIS";

/// Current major format version supported by this engine.
pub const FORMAT_MAJOR: u16 = 1;

/// Current minor format version supported by this engine.
pub const FORMAT_MINOR: u16 = 0;

/// Fixed size of the `.silt` file header in bytes.
pub const HEADER_SIZE: usize = 64;

/// Fixed size of the `.silt` file footer in bytes.
pub const FOOTER_SIZE: usize = 16;
