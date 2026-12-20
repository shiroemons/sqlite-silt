#![forbid(unsafe_code)]
//! Offline `.silt` index builder and TOML schema definitions.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Convenience result alias for `silt-builder`.
pub type Result<T> = std::result::Result<T, BuildError>;

/// Errors returned during offline index compilation.
#[derive(Debug, Error)]
pub enum BuildError {
    /// Underlying filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Invalid TOML schema configuration.
    #[error("schema parse error: {0}")]
    SchemaParse(#[from] toml::de::Error),

    /// Source SQLite query failure.
    #[error("sqlite source error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// Schema validation error.
    #[error("invalid schema: {0}")]
    InvalidSchema(String),
}

/// Top-level `schema.toml` configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaConfig {
    /// Source extraction configuration.
    pub source: SourceConfig,
    /// Tokenizer preset configuration.
    pub tokenizer: TokenizerConfig,
    /// Indexed text, facet, and fast fields.
    pub fields: FieldsConfig,
}

/// Source database query configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceConfig {
    /// SQL `SELECT` query used to stream documents.
    pub query: String,
    /// Name of the integer primary ID column.
    pub id_column: String,
}

/// Tokenizer selection configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenizerConfig {
    /// Preset identifier (e.g., `"ja_en_default"`).
    pub preset: String,
}

/// Grouped field declarations.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FieldsConfig {
    /// Full-text searchable fields with BM25F weights.
    #[serde(default)]
    pub text: Vec<TextFieldConfig>,
    /// Categorical fields backed by Roaring Bitmaps.
    #[serde(default)]
    pub facet: Vec<TypedFieldConfig>,
    /// Columnar fast fields for range filters and business boosts.
    #[serde(default)]
    pub fast: Vec<TypedFieldConfig>,
}

/// Configuration for a searchable text field.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextFieldConfig {
    /// Column name.
    pub name: String,
    /// Relative BM25F field weight.
    pub weight: f32,
}

/// Configuration for a typed facet or fast field.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypedFieldConfig {
    /// Column name.
    pub name: String,
    /// Field scalar type (`"u32"`, `"i64"`, `"f32"`).
    #[serde(rename = "type")]
    pub kind: String,
}

impl SchemaConfig {
    /// Parses a TOML string into a validated [`SchemaConfig`].
    ///
    /// # Errors
    /// Returns [`BuildError::SchemaParse`] on TOML syntax errors or
    /// [`BuildError::InvalidSchema`] if required fields are empty.
    pub fn from_toml_str(input: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(input)?;
        if cfg.source.query.trim().is_empty() {
            return Err(BuildError::InvalidSchema(
                "source.query must not be empty".to_owned(),
            ));
        }
        if cfg.fields.text.is_empty() {
            return Err(BuildError::InvalidSchema(
                "at least one fields.text entry is required".to_owned(),
            ));
        }
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sample_schema_toml() {
        let raw = include_str!("../../../docker/examples/schema.toml");
        let parsed = SchemaConfig::from_toml_str(raw).unwrap();
        assert_eq!(parsed.source.id_column, "id");
        assert_eq!(parsed.fields.text.len(), 3);
        assert_eq!(parsed.fields.facet.len(), 2);
        assert_eq!(parsed.fields.fast.len(), 2);
    }
}
