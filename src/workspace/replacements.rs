//! Code that takes the place of other code: given for that code alone, or made
//! of it by a template. In a template `_` stands for the code that is there, so
//! `Id _` puts a constructor around any code.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::ops::Range;

use super::brackets::as_argument;
use crate::elm_scan::{code_of, place_in};

/// The key of the template for all code that nothing else is given for
const ANY: &str = "_";

/// New code by the code that it takes the place of
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(from = "BTreeMap<String, String>")]
pub struct Replacements(BTreeMap<String, String>);

impl From<BTreeMap<String, String>> for Replacements {
    fn from(given: BTreeMap<String, String>) -> Self {
        let given = given.into_iter();
        Replacements(
            given
                .map(|(old, new)| (in_one_line(&old), new.trim().to_string()))
                .collect(),
        )
    }
}

impl Replacements {
    /// What takes the place of a piece of code at a column, behind which its
    /// lines stand, where anything does. The code is `written` by now, with
    /// other changes in it.
    pub fn of(&self, code: &str, written: &str, column: usize) -> Option<String> {
        Some(match self.given_for(code) {
            Some(given) => with_margin(given, column),
            None => filled(&with_margin(self.template()?, column), written),
        })
    }

    /// The same for code of which nobody knows what it is
    pub fn of_any(&self, written: &str) -> Option<String> {
        Some(filled(self.template()?, written))
    }

    /// The same for a pattern. An `Err` is the code for it where that is none.
    pub fn of_pattern(&self, pattern: &str, written: &str) -> Result<Option<String>, String> {
        match self.given_for(pattern).filter(|_| pattern.trim() != ANY) {
            Some(given) => where_a_pattern(given, given.to_string()),
            None => self.of_parameter(written),
        }
    }

    /// The same for the parameter of a function, which no code is given for.
    /// What passes over a value does so whatever its type is.
    pub fn of_parameter(&self, written: &str) -> Result<Option<String>, String> {
        match self.template().filter(|_| written.trim() != ANY) {
            Some(template) => where_a_pattern(template, filled(template, written)),
            None => Ok(None),
        }
    }

    /// What is given for a piece of code, whatever its spaces and line breaks
    pub fn given_for(&self, code: &str) -> Option<&str> {
        self.0.get(&in_one_line(code)).map(String::as_str)
    }

    /// The template for all other code
    fn template(&self) -> Option<&str> {
        self.0.get(ANY).map(String::as_str)
    }

    pub fn has_template(&self) -> bool {
        self.template().is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// All the code that it brings
    pub fn new_code(&self) -> impl Iterator<Item = &str> {
        self.0.values().map(String::as_str)
    }
}

/// The code that a template makes of the code that is there. It gets parentheses where
/// it needs them and the template has none around it.
fn filled(template: &str, code: &str) -> String {
    let (code, argument) = (code.trim(), as_argument(code));
    with_its_code(template, |template| {
        let mut written = String::new();
        let mut before = ' ';
        let mut rest = template.chars().peekable();
        while let Some(letter) = rest.next() {
            let is_part_of_a_name = |other: char| other.is_alphanumeric() || other == '_';
            let stands_alone = letter == '_'
                && !is_part_of_a_name(before)
                && !rest.peek().is_some_and(|next| is_part_of_a_name(*next));
            if stands_alone {
                let is_in_parentheses = before == '(' && rest.peek() == Some(&')');
                written.push_str(if is_in_parentheses { code } else { &argument });
            } else {
                written.push(letter);
            }
            before = letter;
        }
        written
    })
}

/// A text with something done to its code, and with its strings and comments as they are
fn with_its_code(text: &str, change: impl Fn(&str) -> String) -> String {
    let mut changed = String::new();
    let mut at = 0;
    for piece in code_of(text) {
        let start = place_in(text, piece);
        changed.push_str(&text[at..start]);
        changed.push_str(&change(piece));
        at = start + piece.len();
    }
    changed + &text[at..]
}

/// Code with a margin in front of each line but the first. What stands in the
/// lines of a string stays as it is.
pub(super) fn with_margin(code: &str, column: usize) -> String {
    let margin = format!("\n{}", " ".repeat(column));
    with_its_code(code, |code| code.replace('\n', &margin))
}

/// Whether code has several lines, and not only a string in it. It begins a
/// line of its own then, as those of a `let` have to stand further right than it.
pub(super) fn has_lines(code: &str) -> bool {
    code_of(code).iter().any(|code| code.contains('\n'))
}

/// The pattern that `code` makes, and an `Err` where it makes none
fn where_a_pattern(code: &str, made: String) -> Result<Option<String>, String> {
    match is_pattern(code) {
        true => Ok(Some(made)),
        false => Err(made),
    }
}

/// Whether code is made of constructors and literals only, so that it is a
/// pattern too. A name would be a variable there, and no longer what it is.
fn is_pattern(code: &str) -> bool {
    let is_name = |letter: char| letter.is_alphanumeric() || matches!(letter, '_' | '.');
    let is_mark = |letter: char| "()[], \n".contains(letter);
    code_of(code).into_iter().all(|code| {
        // What stands behind the qualifiers says whether a name is a constructor
        let mut names = code
            .split(|letter: char| !is_name(letter))
            .filter(|name| !name.is_empty())
            .map(|name| name.rsplit('.').next().unwrap_or(name));
        let is_constant = |first: char| first.is_uppercase() || first.is_numeric();
        code.chars()
            .all(|letter| is_name(letter) || is_mark(letter))
            && names.all(|name| name == ANY || name.starts_with(is_constant))
    })
}

/// Code with one space where it has any number of spaces and line breaks
pub(super) fn in_one_line(code: &str) -> String {
    code.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Edits of a text by bytes, of which some come to lie in the code that others change
#[derive(Debug, Default)]
pub(super) struct NestedEdits(BTreeMap<usize, (usize, String)>);

impl NestedEdits {
    /// The code of a stretch of the text with the edits in it
    pub fn written(&self, source: &str, stretch: &Range<usize>) -> String {
        let mut code = String::new();
        let mut at = stretch.start;
        // At its end that is what goes behind it, and not what takes the place of the code there
        let inside = self.0.range(stretch.start..=stretch.end);
        for (start, (end, new_text)) in inside.filter(|(_, (end, _))| *end <= stretch.end) {
            code.push_str(&source[at..*start]);
            code.push_str(new_text);
            at = *end;
        }
        code + &source[at..stretch.end]
    }

    /// New code for a stretch, which takes the place of the edits in it too
    pub fn replace(&mut self, stretch: Range<usize>, new_text: String) {
        self.0
            .retain(|start, (end, _)| *start < stretch.start || stretch.end < *end);
        self.0.insert(stretch.start, (stretch.end, new_text));
    }

    pub fn into_edits(self) -> Vec<(Range<usize>, String)> {
        let edits = self.0.into_iter();
        edits
            .map(|(start, (end, new_text))| (start..end, new_text))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl<const COUNT: usize> From<[(&str, &str); COUNT]> for Replacements {
        fn from(given: [(&str, &str); COUNT]) -> Self {
            let given = given.map(|(old, new)| (old.to_string(), new.to_string()));
            BTreeMap::from(given).into()
        }
    }

    #[test]
    fn code_is_replaced_by_what_is_given_for_it_and_else_by_the_template() {
        let ids = Replacements::from([("0", "noId"), ("f  x", "known"), ("_", "Id _")]);
        let of = |code: &str| ids.of(code, code, 0);
        assert_eq!(of("0").as_deref(), Some("noId"));
        assert_eq!(of("f\n    x").as_deref(), Some("known"));
        assert_eq!(of("user.id").as_deref(), Some("Id user.id"));
        assert_eq!(of("a + 1").as_deref(), Some("Id (a + 1)"));
        assert_eq!(
            ids.of("user.id", "user.key", 0).as_deref(),
            Some("Id user.key")
        );
        assert_eq!(Replacements::from([("0", "noId")]).of("1", "1", 0), None);
    }

    #[test]
    fn a_template_of_constructors_is_a_pattern_and_leaves_what_passes_over_a_value() {
        let ids = Replacements::from([("_", "Ids.Id _")]);
        let of = |ids: &Replacements, pattern: &str| ids.of_pattern(pattern, pattern);
        assert_eq!(of(&ids, "id"), Ok(Some("Ids.Id id".to_string())));
        assert_eq!(of(&ids, "_"), Ok(None));
        for (template, code) in [("Ids.fromInt _", "Ids.fromInt id"), ("_ |> Id", "id |> Id")] {
            let ids = Replacements::from([("_", template)]);
            assert_eq!(of(&ids, "id"), Err(code.to_string()));
        }
    }

    #[test]
    fn code_that_is_given_for_a_pattern_is_none_with_a_name_in_it() {
        let of = |given: &str| Replacements::from([("0", given)]).of_pattern("0", "0");
        for given in ["None", "Later 1", "( Ids.Known, \"an id\" )", "[]", "'0'"] {
            assert_eq!(of(given), Ok(Some(given.to_string())));
        }
        // It would match every value
        for given in ["noId", "Ids.none", "Just noId", "1 + 1"] {
            assert_eq!(of(given), Err(given.to_string()));
        }
        assert_eq!(
            Replacements::from([("0", "noId")]).of_pattern("1", "1"),
            Ok(None)
        );
    }

    #[test]
    fn only_an_underscore_that_stands_alone_is_the_code() {
        assert_eq!(filled("a_b _ b_ (_)", "x"), "a_b x b_ (x)");
        assert_eq!(
            filled("f _ (_) (_ + 1)", "a b"),
            "f (a b) (a b) ((a b) + 1)"
        );
        assert_eq!(
            filled("f \"_ _\" _ '_' {- _ -}", "x"),
            "f \"_ _\" x '_' {- _ -}"
        );
    }

    #[test]
    fn an_edit_around_others_has_them_in_its_code() {
        let source = "set (old + get x) old";
        let mut edits = NestedEdits::default();
        edits.replace(5..8, "new".to_string());
        edits.replace(18..21, "new".to_string());
        let code = edits.written(source, &(4..17));
        edits.replace(4..17, format!("Id {code}"));
        assert_eq!(
            edits.into_edits(),
            [
                (4..17, "Id (new + get x)".to_string()),
                (18..21, "new".to_string())
            ]
        );
    }

    #[test]
    fn what_goes_behind_code_belongs_to_it() {
        let source = "f a b";
        let mut edits = NestedEdits::default();
        edits.replace(3..3, " c".to_string());
        assert_eq!(edits.written(source, &(2..3)), "a c");
        assert_eq!(edits.written(source, &(0..5)), "f a c b");
        edits.replace(2..3, "d".to_string());
        assert_eq!(edits.into_edits(), [(2..3, "d".to_string())]);
    }
}
