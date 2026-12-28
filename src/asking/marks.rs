//! The marks that show an agent which code a question is about

use regex::Regex;
use std::ops::Range;
use std::sync::LazyLock;

use super::draft::Question;
use crate::text::code::{replaced, without_text};

/// A stretch of a text with marks for the questions in it: "«3: code»" around the code
/// that question 3 is about, and "«4» " in front of a branch
pub(super) fn marked(text: &str, stretch: Range<usize>, questions: &[&Question]) -> String {
    let mut marks: Vec<(usize, isize, String)> = Vec::new();
    for question in questions.iter().filter(|question| !question.is_hole()) {
        let Some(Range { start, end }) = question.span else {
            continue;
        };
        if start < stretch.start || stretch.end < end {
            continue;
        }
        let number = question.number;
        if start == end {
            marks.push((start, 0, format!("«{number}» ")));
            continue;
        }
        // At one place what ends there comes first, and then what goes on for longer
        marks.push((end, isize::MIN, "»".to_string()));
        marks.push((start, start as isize - end as isize, format!("«{number}: ")));
    }
    marks.sort();
    let mut code = String::new();
    let mut last = stretch.start;
    for (at, _, mark) in marks {
        code.push_str(&text[last..at]);
        code.push_str(&mark);
        last = at;
    }
    code + &text[last..stretch.end]
}

/// The code without such marks. An agent copies them with the code that it was shown. In a
/// string or a comment there is none: what looks like one there is text of the project.
pub(super) fn without_marks(code: &str) -> String {
    match has_quotes(code) {
        true => without_those_in(code, &without_text(code)),
        false => code.to_string(),
    }
}

/// The same for a piece of code that goes to a place of a text. What stands around that
/// tells whether it is in a string.
pub(super) fn without_marks_at(text: &str, place: &Range<usize>, code: &str) -> String {
    if !has_quotes(code) {
        return code.to_string();
    }
    let plain = without_text(&replaced(text, place.clone(), code));
    without_those_in(code, &plain[place.start..place.start + code.len()])
}

/// The ways to read a piece of code that is to be there already, the likely ones first: as
/// it is given, without the marks in what reads as code, and without all that looks like one
pub(super) fn readings(code: &str) -> Vec<String> {
    let mut readings = vec![code.to_string()];
    if has_quotes(code) {
        readings.extend([without_marks(code), without_those_in(code, code)]);
    }
    readings
}

fn has_quotes(code: &str) -> bool {
    code.contains(['«', '»'])
}

/// The code without the marks that it has in `plain`, which is as long and may have blanks in
/// the place of some of it
fn without_those_in(code: &str, plain: &str) -> String {
    static MARK: LazyLock<Regex> = LazyLock::new(|| {
        let mark = Regex::new(r"«[0-9]+» |«[0-9]+: |[«»]");
        mark.expect("an expression that is always the same")
    });
    let (mut rest, mut last) = (String::with_capacity(code.len()), 0);
    // Of the marks and the quotes of that kind that are open, whether each is a mark
    let mut open = Vec::new();
    for found in MARK.find_iter(plain) {
        let is_mark = match found.as_str() {
            "»" => open.pop() == Some(true),
            in_front if in_front.ends_with("» ") => true,
            opening => {
                open.push(opening != "«");
                opening != "«"
            }
        };
        if is_mark {
            rest.push_str(&code[last..found.start()]);
            last = found.end();
        }
    }
    rest + &code[last..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asking::draft::Draft;
    use std::path::Path;
    use std::sync::Arc;

    #[test]
    fn a_question_marks_its_code_and_one_about_a_branch_stands_in_front_of_it() {
        let text = "a == B || c == B\n    _ ->\n";
        let path = Path::new("/p/src/A.elm");
        let mut draft = Draft::new(Path::new("/p"), String::new());
        draft.start_from(path, Some(Arc::from(text)));
        let why = || "why".to_string();
        draft.ask_about_code(path, 0..16, why(), None, None);
        draft.ask_about_code(path, 0..6, why(), None, None);
        draft.ask_about_code(path, 10..16, why(), None, None);
        draft.ask_about_branch(path, 21, 4, (vec!["_".to_string()], false, None));
        let questions: Vec<&Question> = draft.open().collect();
        let shown = marked(text, 0..text.len(), &questions);
        assert_eq!(shown, "«1: «2: a == B» || «3: c == B»»\n    «4» _ ->\n");
        assert_eq!(without_marks(&shown), text);
        // What is about more than the stretch is not marked in it
        assert_eq!(marked(text, 0..6, &questions), "«2: a == B»");
    }

    #[test]
    fn what_looks_like_a_mark_in_a_text_stays() {
        for code in [
            "text \"«1» of «3: end»\" -- «4» of all",
            "«\"a\"»",
            "{- «1: a» -} b",
        ] {
            assert_eq!(without_marks(code), code);
        }
        assert_eq!(
            without_marks("«12: \"«1»\" ++ «3» b» {- » -}"),
            "\"«1»\" ++ b {- » -}"
        );
        // A piece of a string does not show that it is one
        let text = "a = \"Press Enter\" ++ b";
        let given = "Press «3: Esc» ";
        let at = |code: &str| {
            let start = text.find(code).unwrap();
            without_marks_at(text, &(start..start + code.len()), given)
        };
        assert_eq!(at("Press "), given);
        assert_eq!(at("b"), "Press Esc ");
        assert_eq!(
            readings("\"«1: a» \" ++ «2: b»"),
            ["\"«1: a» \" ++ «2: b»", "\"«1: a» \" ++ b", "\"a \" ++ b"]
        );
        assert_eq!(readings("a").len(), 1);
    }
}
