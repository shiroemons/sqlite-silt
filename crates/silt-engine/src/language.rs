#![forbid(unsafe_code)]
//! Language-aware query processing: configurable stop-word removal (`removeStopWords`) and
//! English / Japanese plural & orthographic variant expansion (`ignorePlurals`).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::text::QueryTokenSpec;

/// Per-query language toggle mirroring Algolia `removeStopWords` and `ignorePlurals`.
///
/// Deserializes from:
/// - `false` (`Disabled`, default)
/// - `true` (`EnabledAll`, applies `query_languages` or defaults to `["en", "ja"]`)
/// - `["en"]`, `["ja"]`, `["en", "ja"]` (`Languages`)
/// - comma-separated string `"en,ja"` (URL-encoded `InstantSearch` params)
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum LanguageOption {
    /// Feature disabled (default).
    #[default]
    Disabled,
    /// Enabled for `Query::query_languages` (or `["en", "ja"]` when `query_languages` is empty).
    EnabledAll,
    /// Enabled strictly for the listed ISO 639-1 language codes (e.g., `["en"]`, `["ja"]`).
    Languages(Vec<String>),
}

impl LanguageOption {
    /// Returns `true` when this option is enabled for at least one language.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        !matches!(self, Self::Disabled)
    }

    /// Resolves which built-in language processors (`en`, `ja`) are active, using
    /// `query_languages` when [`Self::EnabledAll`] is configured.
    #[must_use]
    pub fn resolve(&self, query_languages: &[String]) -> ActiveLanguages {
        match self {
            Self::Disabled => ActiveLanguages::NONE,
            Self::EnabledAll => {
                if query_languages.is_empty() {
                    ActiveLanguages { en: true, ja: true }
                } else {
                    ActiveLanguages::from_codes(query_languages)
                }
            }
            Self::Languages(codes) => ActiveLanguages::from_codes(codes),
        }
    }
}

impl Serialize for LanguageOption {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Disabled => serializer.serialize_bool(false),
            Self::EnabledAll => serializer.serialize_bool(true),
            Self::Languages(langs) => langs.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for LanguageOption {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RawLangOpt {
            Bool(bool),
            List(Vec<String>),
            Str(String),
        }

        match RawLangOpt::deserialize(deserializer)? {
            RawLangOpt::Bool(false) => Ok(Self::Disabled),
            RawLangOpt::Bool(true) => Ok(Self::EnabledAll),
            RawLangOpt::List(list) => {
                let normalized = normalize_language_list(&list);
                if normalized.is_empty() {
                    Ok(Self::Disabled)
                } else {
                    Ok(Self::Languages(normalized))
                }
            }
            RawLangOpt::Str(raw) => Ok(parse_language_option_str(&raw)),
        }
    }
}

/// Parses a string form of `removeStopWords` / `ignorePlurals` (`"true"`, `"false"`, `"en,ja"`).
#[must_use]
pub fn parse_language_option_str(raw: &str) -> LanguageOption {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("false") || trimmed == "0" {
        return LanguageOption::Disabled;
    }
    if trimmed.eq_ignore_ascii_case("true") || trimmed == "1" {
        return LanguageOption::EnabledAll;
    }
    let parts: Vec<String> = trimmed.split(',').map(str::to_owned).collect();
    let normalized = normalize_language_list(&parts);
    if normalized.is_empty() {
        LanguageOption::Disabled
    } else {
        LanguageOption::Languages(normalized)
    }
}

fn normalize_language_code(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    let primary = trimmed.split(['-', '_']).next().unwrap_or(trimmed.as_str());
    match primary {
        "jp" | "jpn" | "ja" => Some("ja".to_owned()),
        "en" | "eng" => Some("en".to_owned()),
        other => Some(other.to_owned()),
    }
}

fn normalize_language_list(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in raw {
        if let Some(code) = normalize_language_code(item)
            && !out.contains(&code)
        {
            out.push(code);
        }
    }
    out
}

/// Resolved built-in language flags for query processing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActiveLanguages {
    /// English (`en`) stop words / plural rules enabled.
    pub en: bool,
    /// Japanese (`ja`) stop words / orthographic & plural rules enabled.
    pub ja: bool,
}

impl ActiveLanguages {
    /// No languages active.
    pub const NONE: Self = Self {
        en: false,
        ja: false,
    };

    /// Parses a slice of ISO 639-1 language codes (`"en"`, `"ja"`, `"jp"`, `"en-US"`, `"ja-JP"`).
    #[must_use]
    pub fn from_codes(codes: &[String]) -> Self {
        let mut en = false;
        let mut ja = false;
        for raw in codes {
            if let Some(code) = normalize_language_code(raw) {
                match code.as_str() {
                    "en" => en = true,
                    "ja" => ja = true,
                    _ => {}
                }
            }
        }
        Self { en, ja }
    }

    /// Returns `true` if at least one supported language is active.
    #[must_use]
    pub const fn any(self) -> bool {
        self.en || self.ja
    }
}

/// Strictly sorted English stop words (lowercase).
const EN_STOP_WORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "for", "from", "has", "have", "he",
    "her", "his", "i", "in", "into", "is", "it", "its", "of", "on", "or", "our", "she", "that",
    "the", "their", "them", "there", "these", "they", "this", "to", "was", "we", "were", "what",
    "when", "where", "which", "who", "will", "with", "you", "your",
];

/// Strictly sorted Japanese stop words (normalized Hiragana particles & fillers).
const JA_STOP_WORDS: &[&str] = &[
    "ある",
    "いる",
    "お",
    "か",
    "から",
    "が",
    "こと",
    "この",
    "これ",
    "さ",
    "し",
    "しかし",
    "する",
    "せ",
    "その",
    "それ",
    "た",
    "たち",
    "ため",
    "だ",
    "て",
    "で",
    "です",
    "では",
    "でも",
    "と",
    "という",
    "として",
    "とも",
    "な",
    "ない",
    "ながら",
    "など",
    "なら",
    "なる",
    "に",
    "にて",
    "による",
    "の",
    "ので",
    "のみ",
    "は",
    "ば",
    "へ",
    "ほか",
    "ほど",
    "ます",
    "また",
    "まで",
    "も",
    "もの",
    "や",
    "よう",
    "より",
    "ら",
    "られ",
    "られる",
    "れ",
    "を",
    "ん",
];

/// Bidirectional English irregular `(singular, plural)` pairs.
const EN_IRREGULARS: &[(&str, &str)] = &[
    ("analysis", "analyses"),
    ("basis", "bases"),
    ("cactus", "cacti"),
    ("calf", "calves"),
    ("child", "children"),
    ("crisis", "crises"),
    ("criterion", "criteria"),
    ("datum", "data"),
    ("focus", "foci"),
    ("foot", "feet"),
    ("goose", "geese"),
    ("half", "halves"),
    ("index", "indices"),
    ("knife", "knives"),
    ("leaf", "leaves"),
    ("life", "lives"),
    ("loaf", "loaves"),
    ("man", "men"),
    ("matrix", "matrices"),
    ("medium", "media"),
    ("mouse", "mice"),
    ("ox", "oxen"),
    ("person", "people"),
    ("phenomenon", "phenomena"),
    ("scarf", "scarves"),
    ("shelf", "shelves"),
    ("tooth", "teeth"),
    ("vertex", "vertices"),
    ("wife", "wives"),
    ("wolf", "wolves"),
    ("woman", "women"),
];

/// Bidirectional Japanese kana orthographic pairs (already Hiragana-folded).
const JA_KANA_ORTHO_PAIRS: &[(&str, &str)] = &[
    ("ゔぁ", "ば"),
    ("ゔぃ", "び"),
    ("ゔぇ", "べ"),
    ("ゔぉ", "ぼ"),
    ("ゔ", "ぶ"),
    ("ぢ", "じ"),
    ("づ", "ず"),
    ("ゐ", "い"),
    ("ゑ", "え"),
];

/// Returns `true` if normalized `token` is a stop word in any of `langs`.
#[must_use]
pub fn is_stop_word(token: &str, langs: ActiveLanguages) -> bool {
    if langs.en && EN_STOP_WORDS.binary_search(&token).is_ok() {
        return true;
    }
    if langs.ja && JA_STOP_WORDS.binary_search(&token).is_ok() {
        return true;
    }
    false
}

/// Removes stop words from unquoted positive tokens while preserving quoted/exact tokens.
///
/// If removing stop words would eliminate all tokens (and there are no required phrases),
/// returns the original token slice unchanged so pure stop-word queries never become browse-all.
#[must_use]
pub fn apply_stop_word_removal(
    tokens: &[QueryTokenSpec],
    has_phrases: bool,
    langs: ActiveLanguages,
) -> Vec<QueryTokenSpec> {
    if !langs.any() || tokens.is_empty() {
        return tokens.to_vec();
    }
    let filtered: Vec<QueryTokenSpec> = tokens
        .iter()
        .filter(|tok| tok.exact_only || tok.from_phrase || !is_stop_word(&tok.text, langs))
        .cloned()
        .collect();
    if filtered.is_empty() && !has_phrases {
        return tokens.to_vec();
    }
    filtered
}

/// Generates normalized singular/plural and orthographic variants for `token` under `langs`
/// (excluding `token` itself).
#[must_use]
pub fn expand_plural_and_variant_forms(token: &str, langs: ActiveLanguages) -> Vec<String> {
    if !langs.any() || token.is_empty() {
        return Vec::new();
    }
    let mut variants = BTreeSet::new();
    if langs.en {
        collect_english_plural_variants(token, &mut variants);
    }
    if langs.ja {
        collect_japanese_variants(token, &mut variants);
    }
    variants.remove(token);
    variants.into_iter().collect()
}

const fn is_ascii_vowel(b: u8) -> bool {
    matches!(b, b'a' | b'e' | b'i' | b'o' | b'u')
}

fn collect_english_plural_variants(token: &str, out: &mut BTreeSet<String>) {
    if token.len() < 2 || !token.bytes().all(|b| b.is_ascii_lowercase()) {
        return;
    }

    for &(sing, plur) in EN_IRREGULARS {
        if token == sing {
            out.insert(plur.to_owned());
            return;
        }
        if token == plur {
            out.insert(sing.to_owned());
            return;
        }
    }

    let bytes = token.as_bytes();
    if bytes.len() < 3 {
        return;
    }

    // Plural -> Singular candidates
    if let Some(stem) = token.strip_suffix("ies")
        && stem.len() >= 2
    {
        out.insert(format!("{stem}y"));
    }
    if let Some(stem) = token.strip_suffix("ves")
        && stem.len() >= 2
    {
        out.insert(format!("{stem}f"));
        out.insert(format!("{stem}fe"));
    }
    if (token.ends_with("ches")
        || token.ends_with("shes")
        || token.ends_with("xes")
        || token.ends_with("zes")
        || token.ends_with("sses"))
        && let Some(stem) = token.strip_suffix("es")
        && stem.len() >= 2
    {
        out.insert(stem.to_owned());
    } else if let Some(stem) = token.strip_suffix("es")
        && stem.len() >= 3
    {
        out.insert(stem.to_owned());
        if let Some(s_stem) = token.strip_suffix('s') {
            out.insert(s_stem.to_owned());
        }
    } else if let Some(stem) = token.strip_suffix('s')
        && !token.ends_with("ss")
        && !token.ends_with("us")
        && !token.ends_with("is")
        && stem.len() >= 2
    {
        out.insert(stem.to_owned());
    }

    // Singular -> Plural candidates
    if let Some(stem) = token.strip_suffix('y')
        && let Some(&prev) = stem.as_bytes().last()
        && !is_ascii_vowel(prev)
    {
        out.insert(format!("{stem}ies"));
    } else if token.ends_with('s')
        || token.ends_with('x')
        || token.ends_with('z')
        || token.ends_with("ch")
        || token.ends_with("sh")
    {
        out.insert(format!("{token}es"));
    } else {
        out.insert(format!("{token}s"));
    }
}

fn is_hiragana_token(token: &str) -> bool {
    !token.is_empty()
        && token
            .chars()
            .all(|c| matches!(c, '\u{3041}'..='\u{3096}' | '\u{30FC}'))
}

const fn is_kanji_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' | '\u{F900}'..='\u{FAFF}'
    )
}

fn collect_japanese_variants(token: &str, out: &mut BTreeSet<String>) {
    let char_count = token.chars().count();
    if char_count < 2 {
        return;
    }

    // 1. Hiragana/Katakana prolonged sound mark (`ー`) trailing variation (e.g., サーバー <-> サーバ)
    //    and kana orthographic variants (e.g., ヴァイオリン <-> バイオリン).
    if is_hiragana_token(token) {
        let mut seeds = vec![token.to_owned()];
        for &(left, right) in JA_KANA_ORTHO_PAIRS {
            if token.contains(left) {
                let swapped = token.replace(left, right);
                out.insert(swapped.clone());
                seeds.push(swapped);
            }
            if token.contains(right) {
                let swapped = token.replace(right, left);
                out.insert(swapped.clone());
                seeds.push(swapped);
            }
        }
        for seed in seeds {
            let seed_chars = seed.chars().count();
            if seed_chars >= 3 {
                if let Some(stripped) = seed.strip_suffix('\u{30FC}') {
                    out.insert(stripped.to_owned());
                } else {
                    out.insert(format!("{seed}\u{30FC}"));
                }
            }
        }

        // Japanese Hiragana plural suffixes (`たち`, `ども`)
        for suffix in ["たち", "ども"] {
            if let Some(stem) = token.strip_suffix(suffix)
                && stem.chars().count() >= 2
            {
                out.insert(stem.to_owned());
            }
        }
        if !token.ends_with("たち") && !token.ends_with("ども") {
            out.insert(format!("{token}たち"));
        }
        return;
    }

    // 2. Kanji plural suffix (`達`) and iteration mark (`々`) normalization (e.g., 人々 <-> 人人)
    if token.chars().all(|c| is_kanji_char(c) || c == '\u{3005}') {
        if let Some(stem) = token.strip_suffix('達')
            && stem.chars().count() >= 2
        {
            out.insert(stem.to_owned());
        } else {
            out.insert(format!("{token}達"));
        }

        let chars: Vec<char> = token.chars().collect();
        if chars.contains(&'\u{3005}') {
            let mut expanded = String::with_capacity(token.len());
            let mut prev: Option<char> = None;
            for &ch in &chars {
                if ch == '\u{3005}'
                    && let Some(p) = prev
                {
                    expanded.push(p);
                } else {
                    expanded.push(ch);
                    prev = Some(ch);
                }
            }
            out.insert(expanded);
        } else if chars.len() >= 2 {
            let mut folded = String::with_capacity(token.len());
            let mut prev: Option<char> = None;
            let mut changed = false;
            for &ch in &chars {
                if prev == Some(ch) && is_kanji_char(ch) {
                    folded.push('\u{3005}');
                    changed = true;
                } else {
                    folded.push(ch);
                }
                prev = Some(ch);
            }
            if changed {
                out.insert(folded);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_word_tables_are_strictly_sorted() {
        assert!(EN_STOP_WORDS.windows(2).all(|w| w[0] < w[1]));
        assert!(JA_STOP_WORDS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn removes_english_and_japanese_stop_words_safely() {
        let langs_all = LanguageOption::EnabledAll.resolve(&[]);
        assert!(is_stop_word("the", langs_all));
        assert!(is_stop_word("for", langs_all));
        assert!(is_stop_word("の", langs_all));
        assert!(!is_stop_word("coffee", langs_all));
        assert!(!is_stop_word("陶器", langs_all));

        // Pure stop-word query retains original tokens
        let only_stop = vec![QueryTokenSpec {
            text: "the".to_owned(),
            exact_only: false,
            from_phrase: false,
        }];
        assert_eq!(
            apply_stop_word_removal(&only_stop, false, langs_all).len(),
            1
        );

        // Quoted stop words are preserved
        let mixed = vec![
            QueryTokenSpec {
                text: "the".to_owned(),
                exact_only: false,
                from_phrase: false,
            },
            QueryTokenSpec {
                text: "coffee".to_owned(),
                exact_only: false,
                from_phrase: false,
            },
            QueryTokenSpec {
                text: "for".to_owned(),
                exact_only: true,
                from_phrase: true,
            },
        ];
        let kept = apply_stop_word_removal(&mixed, false, langs_all);
        let kept_texts: Vec<&str> = kept.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(kept_texts, vec!["coffee", "for"]);
    }

    #[test]
    fn expands_english_and_japanese_plural_and_orthographic_variants() {
        let en = ActiveLanguages {
            en: true,
            ja: false,
        };
        assert!(expand_plural_and_variant_forms("mugs", en).contains(&"mug".to_owned()));
        assert!(expand_plural_and_variant_forms("mug", en).contains(&"mugs".to_owned()));
        assert!(expand_plural_and_variant_forms("boxes", en).contains(&"box".to_owned()));
        assert!(expand_plural_and_variant_forms("berries", en).contains(&"berry".to_owned()));
        assert!(expand_plural_and_variant_forms("knives", en).contains(&"knife".to_owned()));
        assert!(expand_plural_and_variant_forms("children", en).contains(&"child".to_owned()));

        let ja = ActiveLanguages {
            en: false,
            ja: true,
        };
        assert!(expand_plural_and_variant_forms("さーばー", ja).contains(&"さーば".to_owned()));
        assert!(expand_plural_and_variant_forms("さーば", ja).contains(&"さーばー".to_owned()));
        assert!(
            expand_plural_and_variant_forms("ゔぁいおりん", ja).contains(&"ばいおりん".to_owned())
        );
        assert!(expand_plural_and_variant_forms("人々", ja).contains(&"人人".to_owned()));
        assert!(expand_plural_and_variant_forms("職人達", ja).contains(&"職人".to_owned()));
    }
}
