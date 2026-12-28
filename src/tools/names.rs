//! The names that a call gives and expects

use crate::failure::{refused, Outcome};
use crate::workspace::is_name;

/// The words that Elm keeps for itself. None of them names anything.
const RESERVED: [&str; 14] = [
    "if", "then", "else", "case", "of", "let", "in", "type", "module", "where", "import",
    "exposing", "as", "port",
];

/// Refuse what is no name for something of this kind. A new name is written into
/// every file that uses the old one, so it stops here.
pub(crate) fn check_name(kind: &str, name: &str, is_upper: bool) -> Outcome<()> {
    if !is_name(name, is_upper) {
        let letter = match is_upper {
            true => "an upper-case letter",
            false => "a lower-case letter",
        };
        return refused(format!(
            "\"{name}\" is no name for a {kind}. It has to start with {letter} and hold only letters, digits and underscores"
        ));
    }
    match RESERVED.contains(&name) {
        true => refused(format!(
            "\"{name}\" is no name for a {kind}. It is one of Elm's reserved words"
        )),
        false => Ok(()),
    }
}

/// Refuse to go on where another name is `found` at a position than the caller
/// expects. A position that went stale after an earlier edit cannot hit another
/// symbol then.
pub(crate) fn check_found(kind: &str, expected: &str, found: &str, line: u32) -> Outcome<()> {
    if found == expected {
        return Ok(());
    }
    refused(format!(
        "Safety check failed: Expected {kind} '{expected}' but found '{found}' at line {}.\n\
         The line number may have shifted. Please verify the correct line for '{expected}'.",
        line + 1
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_what_elm_takes_as_one() {
        for (name, is_upper) in [
            ("view", false),
            ("été_2", false),
            ("alias", false),
            ("Éditeur", true),
        ] {
            assert_eq!(check_name("function", name, is_upper), Ok(()), "{name}");
            assert!(check_name("function", name, !is_upper).is_err(), "{name}");
        }
        for name in ["", "_a", "2a", "a b", "a-b", "a'", "if", "port"] {
            assert!(check_name("function", name, false).is_err(), "{name}");
        }
        assert_eq!(
            check_name("field", "of", false).unwrap_err().to_string(),
            "\"of\" is no name for a field. It is one of Elm's reserved words"
        );
    }

    #[test]
    fn a_position_that_holds_another_name_changes_nothing() {
        assert_eq!(check_found("variant", "Red", "Red", 4), Ok(()));
        assert_eq!(
            check_found("variant", "Red", "Blue", 4)
                .unwrap_err()
                .to_string(),
            "Safety check failed: Expected variant 'Red' but found 'Blue' at line 5.\nThe line number may have shifted. Please verify the correct line for 'Red'."
        );
    }
}
