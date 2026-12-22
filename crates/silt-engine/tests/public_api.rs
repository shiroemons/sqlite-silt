#![forbid(unsafe_code)]
//! Signatures that other crates build on and that faster internal variants must not leak into.

use fst::Map;
use silt_engine::automaton::{
    ExpandedVocabMatch, TokenExpandOptions, expand_fst_token_with_options,
};
use silt_engine::format::TermTableEntry;
use silt_engine::infix::{KanaInfixDictionary, encode_kana_infix_section};
use silt_engine::query::MatchKind;
use silt_engine::wand::TermCursor;
use silt_engine::{CharSpan, Result, SiltError, TermId, WandStats};

type NewTermCursor<'a> =
    fn(String, MatchKind, TermTableEntry, &'a [u8], u32, &mut WandStats) -> Result<TermCursor<'a>>;

#[test]
fn term_cursors_open_from_an_owned_term() {
    let _: NewTermCursor<'static> = TermCursor::new;
}

#[test]
fn expanded_matches_always_carry_their_term() -> Result<()> {
    let terms = ["かっぷ", "かっぷめん", "まぐかっぷ"];
    let ids = terms.iter().zip(0_u64..);
    let vocabulary = Map::from_iter(ids).map_err(|e| SiltError::InvalidFormat(e.to_string()))?;
    let vocabulary = Map::new(vocabulary.as_fst().as_bytes())
        .map_err(|e| SiltError::InvalidFormat(e.to_string()))?;
    let section = encode_kana_infix_section(terms)?;
    let options = TokenExpandOptions {
        allow_prefix: true,
        max_typo_dist: 0,
        enable_synonyms: false,
    };

    let synonyms = std::collections::BTreeMap::new();
    let mut matches = expand_fst_token_with_options(&vocabulary, "かっぷ", options, &synonyms, 3)?;
    KanaInfixDictionary::parse(&section, 3)?.extend_matches(
        &vocabulary,
        "かっぷ",
        options,
        &mut matches,
    )?;

    let expected = |term: &str, id, kind, matched_chars| ExpandedVocabMatch {
        term: term.to_owned(),
        term_id: TermId(id),
        kind,
        matched_chars,
    };
    let inner = CharSpan { start: 2, len: 3 };
    assert_eq!(
        matches,
        [
            expected("かっぷ", 0, MatchKind::Exact, None),
            expected("かっぷめん", 1, MatchKind::Prefix, None),
            expected("まぐかっぷ", 2, MatchKind::Infix, Some(inner)),
        ]
    );
    Ok(())
}
