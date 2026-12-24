#![forbid(unsafe_code)]
//! What an operator should know about the search defaults of an index.

use std::io::{self, Write};

use silt_engine::{Index, SearchDefaults, SearchPolicy};

/// Most characters that a warning has for names from an index.
const MAX_NAMES_LEN: usize = 200;

/// Prints a warning for each default of `index` that has no effect, or another one under `policy`.
///
/// # Errors
/// Returns an error if `stderr` cannot be written to.
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) fn warn_about_defaults(
    index: &Index,
    policy: Option<&SearchPolicy>,
    stderr: &mut impl Write,
) -> io::Result<()> {
    let defaults = index.search_defaults();
    for warning in warnings(defaults, index.ignored_search_defaults(), policy) {
        writeln!(stderr, "warning: {warning}")?;
    }
    Ok(())
}

fn warnings(
    defaults: &SearchDefaults,
    ignored: &[String],
    policy: Option<&SearchPolicy>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    if !ignored.is_empty() {
        // Whoever made the index chose the names. They must not reach the terminal as control characters,
        // or fill the log.
        let names = ignored.join(", ");
        let names: String = names.escape_debug().take(MAX_NAMES_LEN).collect();
        warnings.push(format!(
            "this version of Silt does not know these search defaults of the index, so they have no effect: {names}"
        ));
    }
    for lowered in policy
        .into_iter()
        .flat_map(|policy| defaults.lowered_by(policy))
    {
        let (key, to) = (lowered.key, lowered.to);
        let from = match lowered.from {
            0 => "no limit".to_owned(),
            from => from.to_string(),
        };
        let mut warning =
            format!("queries without `{key}` get {to} instead of {from}, which the policy refuses");
        if key == "limit" {
            warning.push_str(". Those with an `offset` fail");
        }
        warnings.push(warning);
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_that_change_or_have_no_effect_give_a_warning() {
        let defaults = SearchDefaults {
            limit: Some(200),
            candidate_limit: Some(0),
            ..SearchDefaults::default()
        };
        let policy = SearchPolicy::strict_public();
        let ignored = ["query_type".to_owned(), "semantic_ratio".to_owned()];
        let expected = [
            "this version of Silt does not know these search defaults of the index, so they have no effect: query_type, semantic_ratio",
            "queries without `limit` get 50 instead of 200, which the policy refuses. Those with an `offset` fail",
            "queries without `candidate_limit` get 1000 instead of no limit, which the policy refuses",
        ];
        assert_eq!(warnings(&defaults, &ignored, Some(&policy)), expected);
        assert_eq!(warnings(&defaults, &[], None), [""; 0]);
        let hostile = ["\u{1b}[2J\nwarning: ".to_owned() + &"x".repeat(1000)];
        let hostile = warnings(&defaults, &hostile, None).concat();
        assert!(
            !hostile.contains(char::is_control) && hostile.len() < 300,
            "{hostile}"
        );
        for policy in [SearchPolicy::default(), policy] {
            let warnings = warnings(&SearchDefaults::default(), &[], Some(&policy));
            assert_eq!(warnings, [""; 0]);
        }
    }
}
