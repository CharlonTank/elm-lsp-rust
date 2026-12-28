//! The code of a draft in the layout of elm-format, in the files that have that layout

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use crate::failure::Outcome;
use crate::programs::{elm_format, Programs};
use crate::text::changes::{with_changes, Change};
use crate::text::file::{FileText, FilesRead};
use crate::workspace::DeclarationLines;

/// The longest file that is formatted. elm-format takes a second and a hundred megabytes of
/// memory for each megabyte.
const FORMATTED_LENGTH: usize = 3_000_000;

/// Of a file longer than this, it gets the declarations that change alone
const LONG_FILE: usize = 200_000;

/// Stands above the declarations of a module that has some of a file. Right below a module
/// line without imports, elm-format would take the comment of the first one for that of the
/// module.
const FIRST: &str = "type First\n    = First";

/// A text as elm-format has it, where the file was formatted before the change too. Beside
/// it is what the agent has to know of a text that stays as it is.
pub(super) fn formatted_as_before(
    programs: &Programs,
    read: &FilesRead,
    base: Option<&Arc<str>>,
    text: &Arc<str>,
    name: &str,
) -> (Arc<str>, Option<String>) {
    if text.len() > FORMATTED_LENGTH {
        let note = format!("Not formatted, for its size: {name}");
        return (Arc::clone(text), Some(note));
    }
    let format = |code: &str| elm_format(programs, code);
    let formatted = match base.filter(|_| text.len() > LONG_FILE) {
        Some(base) => Changed::between(&read.of(base), &read.of(text)).formatted(format),
        None => all_formatted(format, base.map(|base| &**base), text),
    };
    match formatted {
        Ok(formatted) => (formatted.unwrap_or_else(|| Arc::clone(text)), None),
        Err(failure) => {
            let note = format!("The new code is not formatted. {failure}");
            (Arc::clone(text), Some(note))
        }
    }
}

/// A new text as elm-format has it, or `None` where it is like that already, or where the one
/// from before was not
fn all_formatted(
    format: impl Fn(&str) -> Outcome<String>,
    before: Option<&str>,
    after: &str,
) -> Outcome<Option<Arc<str>>> {
    let formatted = format(after)?;
    if formatted == after {
        return Ok(None);
    }
    if let Some(before) = before {
        if format(before)? != before {
            return Ok(None);
        }
    }
    Ok(Some(Arc::from(formatted)))
}

/// What changes in a long file, as modules of their own: what stands above the declarations,
/// and those that the file did not have so before
struct Changed<'f> {
    file: &'f FileText,
    /// The place of each in the file
    places: Vec<Range<usize>>,
    before: String,
    after: String,
}

/// What stands above the declarations
fn head_of(file: &FileText) -> &str {
    file.head().trim_end()
}

fn as_module(file: &FileText, declarations: &[&DeclarationLines]) -> String {
    let codes = declarations.iter().map(|one| file.code_of(one));
    let parts: Vec<&str> = [head_of(file), FIRST].into_iter().chain(codes).collect();
    parts.join("\n\n\n") + "\n"
}

impl<'f> Changed<'f> {
    fn between(before: &FileText, after: &'f FileText) -> Self {
        let known: HashSet<&str> = before
            .declarations
            .iter()
            .map(|it| before.code_of(it))
            .collect();
        let is_new = |it: &&DeclarationLines| !known.contains(after.code_of(it));
        let changed: Vec<&DeclarationLines> = after.declarations.iter().filter(is_new).collect();
        let is_changed = |it: &&DeclarationLines| changed.iter().any(|one| one.name == it.name);
        let had: Vec<&DeclarationLines> = before.declarations.iter().filter(is_changed).collect();
        let places = changed.iter().map(|it| {
            let start = after.starts[it.start as usize];
            start..start + after.code_of(it).len()
        });
        Self {
            file: after,
            places: places.collect(),
            before: as_module(before, &had),
            after: as_module(after, &changed),
        }
    }

    /// The file with these declarations as elm-format has them
    fn formatted(&self, format: impl Fn(&str) -> Outcome<String>) -> Outcome<Option<Arc<str>>> {
        let Some(formatted) = all_formatted(format, Some(&self.before), &self.after)? else {
            return Ok(None);
        };
        let formatted = FileText::read(formatted);
        let declarations = formatted.declarations.get(1..).unwrap_or_default();
        if declarations.len() != self.places.len() {
            return Ok(None);
        }
        let head = Change {
            place: 0..head_of(self.file).len(),
            new_text: head_of(&formatted).to_string(),
        };
        let codes = self.places.iter().zip(declarations);
        let codes = codes.map(|(place, declaration)| Change {
            place: place.clone(),
            new_text: formatted.code_of(declaration).to_string(),
        });
        let changes: Vec<Change> = [head].into_iter().chain(codes).collect();
        Ok(Some(Arc::from(with_changes(&self.file.text, &changes))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::failure::refused;

    /// Stands for elm-format, which would have a 2 for every 1
    fn as_wanted(code: &str) -> Outcome<String> {
        Ok(code.replace("1", "2"))
    }

    fn text_of(head: &str, codes: &[(&str, &str)]) -> FileText {
        let codes = codes
            .iter()
            .map(|(name, code)| format!("\n\n\n{name} =\n    {code}"));
        let codes: String = codes.collect();
        FileText::read(Arc::from(format!("{head}{codes}\n")))
    }

    #[test]
    fn of_a_long_file_the_declarations_that_change_are_formatted() {
        let head = "module A exposing (..)\n\nimport B";
        let before = text_of(head, &[("a", "1"), ("b", "2"), ("c", "2")]);
        let after = text_of(head, &[("a", "1"), ("b", "1"), ("d", "1"), ("c", "2")]);
        let changed = Changed::between(&before, &after);
        assert_eq!(
            changed.after,
            format!("{head}\n\n\n{FIRST}\n\n\nb =\n    1\n\n\nd =\n    1\n")
        );
        assert_eq!(
            changed.before,
            format!("{head}\n\n\n{FIRST}\n\n\nb =\n    2\n")
        );
        let formatted = changed.formatted(as_wanted).unwrap().unwrap();
        // The one that was not formatted before, and that nobody touches, stays
        let whole = text_of(head, &[("a", "1"), ("b", "2"), ("d", "2"), ("c", "2")]);
        assert_eq!(formatted, whole.text);
    }

    #[test]
    fn a_text_that_had_another_layout_keeps_it() {
        let format = |before, after| all_formatted(as_wanted, before, after).unwrap();
        assert_eq!(format(Some("2"), "1"), Some(Arc::from("2")));
        assert_eq!(format(None, "1"), Some(Arc::from("2")));
        assert_eq!(format(Some("1"), "1"), None);
        assert_eq!(format(Some("1"), "2"), None);
        let broken = |_: &str| refused("no");
        assert_eq!(all_formatted(broken, None, "1"), refused("no"));
    }
}
