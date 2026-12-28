//! The search for some names in the texts of a project, all of them at once: a
//! type can have a thousand variants, and an application millions of lines.

use aho_corasick::{AhoCorasick, MatchKind};

use crate::elm_scan::{scan_elm_decls, DeclKind};
use crate::failure::Outcome;
use crate::field_inference::is_ident_char;

/// Names to look for in a text
pub(super) struct Names(AhoCorasick);

impl Names {
    pub(super) fn of<'n>(names: impl IntoIterator<Item = &'n str>) -> Outcome<Self> {
        // Of two names that begin alike only the longer one can end where the word does
        let mut search = AhoCorasick::builder();
        let search = search.match_kind(MatchKind::LeftmostLongest).build(names);
        Ok(Names(search.map_err(|error| error.to_string())?))
    }

    /// Whether a text has one of the names as a word of its own
    pub(super) fn is_any_in(&self, text: &str) -> bool {
        self.0.find_iter(text).any(|found| {
            let (before, after) = (&text[..found.start()], &text[found.end()..]);
            !before.ends_with(is_ident_char) && !after.starts_with(is_ident_char)
        })
    }

    /// Whether the code of a value has one of the names in it, as that of each
    /// has which uses a constructor
    pub(super) fn is_any_in_a_value(&self, source: &str) -> bool {
        let Some(scanned) = scan_elm_decls(source) else {
            return true;
        };
        let mut values = scanned.entries.iter();
        values.any(|entry| {
            let code = entry.span.start_byte..entry.span.end_byte;
            entry.kind == DeclKind::Value && self.is_any_in(&source[code])
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Names;

    #[test]
    fn a_name_is_found_as_a_word_of_its_own() {
        let names = Names::of(["post", "postEntry", "été"]).unwrap();
        for text in [
            "post",
            "Ledger.post x",
            "(posted, post)",
            "postEntry.at",
            "\n été\n",
        ] {
            assert!(names.is_any_in(text), "{text}");
        }
        for text in [
            "",
            "posted",
            "repost",
            "post_",
            "postEntry2",
            "étés",
            "éété",
        ] {
            assert!(!names.is_any_in(text), "{text}");
        }
        assert!(!Names::of([]).unwrap().is_any_in("post"));
    }

    #[test]
    fn only_the_code_of_a_value_uses_a_constructor() {
        let names = Names::of(["Named"]).unwrap();
        let with = |code: &str| {
            format!("module A exposing (..)\n\nimport B exposing (Named)\n\n\n{code}\n")
        };
        let is_there = |code: &str| names.is_any_in_a_value(&with(code));
        assert!(is_there("one =\n    Named 1"));
        assert!(!is_there("type alias All =\n    List Named"));
        assert!(!is_there("{-| Not a Named -}\none =\n    1"));
    }
}
