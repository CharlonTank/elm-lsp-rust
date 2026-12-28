//! Small readings of Elm code that somebody writes: enough to put it in its
//! place, without a parser.

use std::collections::BTreeSet;
use std::ops::{Range, RangeInclusive};

use crate::elm_scan::{pieces_of_code, place_in};
use crate::field_inference::{is_ident_char, words};
use crate::parser::line_start;

/// Code with every string and comment blanked out, byte for byte
struct Blanked {
    plain: String,
    /// The numbers of the lines that begin inside a string. They belong to the
    /// string, so no indentation of the code around it may change them.
    lines_in_strings: BTreeSet<usize>,
}

impl Blanked {
    fn of(code: &str) -> Self {
        let line_breaks = |text: &str| text.bytes().filter(|byte| *byte == b'\n').count();
        let mut plain = String::with_capacity(code.len());
        let mut lines_in_strings = BTreeSet::new();
        let mut line = 0;
        let end = &code[code.len()..];
        for piece in pieces_of_code(code).0.into_iter().chain([end]) {
            let text = &code[plain.len()..place_in(code, piece)];
            let lines = line_breaks(text);
            if text.starts_with("\"\"\"") {
                lines_in_strings.extend(line + 1..=line + lines);
            }
            line += lines + line_breaks(piece);
            plain.extend(text.bytes().map(|byte| match byte {
                b'\n' => '\n',
                _ => ' ',
            }));
            plain.push_str(piece);
        }
        Self {
            plain,
            lines_in_strings,
        }
    }

    /// The letters of the code, each with where it is and how many brackets are
    /// open behind it
    fn with_depth(&self) -> impl Iterator<Item = (usize, char, i32)> + '_ {
        self.plain.char_indices().scan(0, |depth, (at, letter)| {
            match letter {
                '(' | '[' | '{' => *depth += 1,
                ')' | ']' | '}' => *depth -= 1,
                _ => {}
            }
            Some((at, letter, *depth))
        })
    }
}

/// Code with every string and comment blanked out, byte for byte
pub(crate) fn without_text(code: &str) -> String {
    Blanked::of(code).plain
}

/// How many blanks a line begins with. The others that a text can have, such as the wide one
/// of Japanese, are none for Elm, and take several bytes each.
pub(crate) fn indentation_of(line: &str) -> usize {
    line.len() - line.trim_ascii_start().len()
}

pub(crate) fn is_blank(line: &str) -> bool {
    line.trim().is_empty()
}

/// Whether a name is that of a type or a variant, and not of a function, a
/// field or an operator
pub(crate) fn is_upper_name(name: &str) -> bool {
    name.starts_with(char::is_uppercase)
}

/// A text with something else in the place of a stretch of it
pub(crate) fn replaced(text: &str, place: Range<usize>, new_text: &str) -> String {
    [&text[..place.start], new_text, &text[place.end..]].concat()
}

/// Where the block comment ends that opens at a place, with those inside it,
/// or `None` where nothing closes it
pub(crate) fn block_end(code: &str, open: usize) -> Option<usize> {
    let bytes = code.as_bytes();
    let (mut at, mut depth) = (open, 0usize);
    while at + 1 < bytes.len() {
        match &bytes[at..at + 2] {
            b"{-" => depth += 1,
            b"-}" if depth <= 1 => return Some(at + 2),
            b"-}" => depth -= 1,
            _ => {
                at += 1;
                continue;
            }
        }
        at += 2;
    }
    None
}

/// Whether a comment begins a text that is about no declaration, as the title of a section is
pub(crate) fn is_title(text: &str) -> bool {
    text.starts_with("--") || (text.starts_with("{-") && !text.starts_with("{-|"))
}

/// Whether lines end with such a comment
fn end_with_title(lines: &[&str]) -> bool {
    let Some(last) = lines.last() else {
        return false;
    };
    let first = match last.trim_end().ends_with("-}") {
        true => lines.iter().rposition(|line| line.starts_with("{-")),
        false => Some(lines.len() - 1),
    };
    let comment = lines[first.unwrap_or(0)..].join("\n");
    let comment = comment.trim_end();
    is_title(comment) && (comment.starts_with("--") || block_end(comment, 0) == Some(comment.len()))
}

/// The lines of a text without some of them. The blank lines above and below
/// meet where these stood. The longer of the two runs stays, and at the end of
/// the file no more than its last line end. elm-format has two blank lines
/// behind a title and three in front of one, and none between two.
pub(crate) fn without_lines<'t>(lines: &[&'t str], gone: RangeInclusive<usize>) -> Vec<&'t str> {
    let is_written = |line: &&str| !is_blank(line);
    let above = lines[..*gone.start()].iter().rposition(is_written);
    let above = above.map_or(0, |last| last + 1);
    let first_below = gone.end() + 1;
    let below = lines[first_below..].iter().position(is_written);
    let below = below.map_or(lines.len(), |first| first_below + first);

    let (before, after) = (gone.start() - above, below - first_below);
    let is_between_titles = before == 2
        && after == 3
        && lines.get(below).is_some_and(|line| is_title(line))
        && end_with_title(&lines[..above]);
    let blank = match below == lines.len() {
        true => after.min(1),
        false if is_between_titles => 0,
        false => before.max(after),
    };
    [&lines[..above], &vec![""; blank], &lines[below..]].concat()
}

/// The code with each line in the two parts that `change` makes of it, except
/// those that belong to a string
fn with_lines<'c>(code: &'c str, change: impl Fn(usize, &'c str) -> [&'c str; 2]) -> String {
    let in_strings = Blanked::of(code).lines_in_strings;
    let lines = code.split('\n').enumerate();
    let lines = lines.map(|(number, line)| match in_strings.contains(&number) {
        true => line.to_string(),
        false => change(number, line).concat(),
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// The code without the blank lines around it and the margin that all its lines share
pub(crate) fn without_margin(code: &str) -> String {
    let code = code.replace("\r\n", "\n");
    let code = code.trim_end();
    let code = &code[line_start(code, indentation_of(code))..];
    let in_strings = Blanked::of(code).lines_in_strings;
    let lines = code.split('\n').enumerate();
    let of_code = lines.filter(|(number, line)| !is_blank(line) && !in_strings.contains(number));
    let margin = of_code.map(|(_, line)| indentation_of(line)).min();
    let margin = margin.unwrap_or(0);
    with_lines(code, |_, line| {
        ["", &line[margin.min(indentation_of(line))..]]
    })
}

/// The code with every line but the first moved to the right, to go behind that
/// many columns
pub(crate) fn indented(code: &str, columns: usize) -> String {
    let margin = " ".repeat(columns);
    with_lines(code, |number, line| match number {
        0 => ["", line],
        _ if is_blank(line) => ["", ""],
        _ => [&margin, line],
    })
}

/// The pattern of code that is a whole case branch, as `Blocked reason -> text
/// reason` is. It is `None` for the expression of one: a branch has an arrow
/// outside of brackets that belongs to no lambda and to no case.
pub(crate) fn pattern_of(code: &str) -> Option<&str> {
    let code_words = ["case", "of", "if", "then", "else", "let", "in"];
    let blanked = Blanked::of(code);
    let plain = &blanked.plain;
    let mut letters = blanked.with_depth();
    let (arrow, ..) =
        letters.find(|(at, _, depth)| *depth == 0 && plain[*at..].starts_with("->"))?;
    let before = &plain[..arrow];
    let is_in_code = before.contains('\\') || words(before).any(|word| code_words.contains(&word));
    (!is_in_code).then(|| code[..arrow].trim())
}

/// Whether an expression can be an argument as it is, without brackets around it
pub(crate) fn is_one_piece(code: &str) -> bool {
    let is_name = |letter: char| is_ident_char(letter) || letter == '.';
    if !code.is_empty() && code.chars().all(is_name) {
        return true;
    }
    let blanked = Blanked::of(code);
    if code.starts_with(['"', '\'']) {
        return is_blank(&blanked.plain);
    }
    let mut closed = blanked.with_depth().filter(|(.., depth)| *depth == 0);
    let closes_all = |(at, ..): (usize, char, i32)| at + 1 == code.len();
    code.starts_with(['(', '[', '{']) && closed.next().is_some_and(closes_all)
}

/// Whether a stretch of a text holds an expression that nothing around it can
/// tear apart, such as the value of a field, an item of a list, or all that a
/// declaration ends with
pub(crate) fn stands_alone(text: &str, place: &Range<usize>) -> bool {
    let before = text[..place.start].trim_end();
    let is_value = |before: &str| {
        !before.ends_with(|letter: char| !letter.is_whitespace() && !is_ident_char(letter))
    };
    let is_opened = before.ends_with(['(', '[', ',']) || before.ends_with("->");
    let is_opened = is_opened || before.strip_suffix('=').is_some_and(is_value);

    let behind = &text[place.end..];
    let next = behind.trim_start();
    let is_first_in_its_line = behind[..behind.len() - next.len()].ends_with('\n');
    is_opened
        && (next.is_empty()
            || next.starts_with([')', ']', ',', '}'])
            || is_first_in_its_line && next.starts_with(char::is_alphabetic))
}

/// An expression in brackets. A comment at its end would take in the one that closes them.
pub(crate) fn in_brackets(code: &str) -> String {
    let plain = Blanked::of(code).plain;
    let has_comment_behind = code[plain.trim_end().len()..].contains("--");
    let line_end = if has_comment_behind { "\n" } else { "" };
    format!("({code}{line_end})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_margin_of_code_goes_and_the_lines_of_a_string_stay_as_they_are() {
        for (code, bare) in [
            (
                "\n    let\n        x =\n            1\n    in\n    x\n\n",
                "let\n    x =\n        1\nin\nx",
            ),
            (
                "    \"\"\"\n  a\nb\n    \"\"\"\n",
                "\"\"\"\n  a\nb\n    \"\"\"",
            ),
            ("a\r\n    b", "a\n    b"),
            ("  \n\n", ""),
            // What only looks like a margin is none
            ("  a\n \u{3000}b", " a\n\u{3000}b"),
            ("\u{a0}a\n  b", "\u{a0}a\n  b"),
        ] {
            assert_eq!(without_margin(code), bare);
        }
        assert_eq!(
            indented("text \"\"\"\n  a\n\"\"\"\n    [ b ]\n\n  c", 8),
            "text \"\"\"\n  a\n\"\"\"\n            [ b ]\n\n          c"
        );
    }

    #[test]
    fn a_branch_is_told_from_an_expression_by_an_arrow_of_its_own() {
        for (code, pattern) in [
            ("OnHold reason -> text reason", "OnHold reason"),
            (
                "( OnHold, Just \"->\" ) ->\n    1",
                "( OnHold, Just \"->\" )",
            ),
            ("{ x } :: rest -> x", "{ x } :: rest"),
            ("_ -> \\x -> x", "_"),
            ("'>' -> 1", "'>'"),
            ("-- why ->\nOnHold ->\n    1", "-- why ->\nOnHold"),
        ] {
            assert_eq!(pattern_of(code), Some(pattern), "{code}");
        }
        for code in [
            "text reason",
            "\\x -> x",
            "List.map (\\x -> x) list",
            "case x of\n    A -> 1",
            "if a then\n    \\b -> b\nelse\n    c",
            "let\n    f = \\x -> x\nin\nf",
            "\"a -> b\"",
            "{- a -> {- b -} c -} d",
            "\"never closed -> 1",
        ] {
            assert_eq!(pattern_of(code), None, "{code}");
        }
    }

    #[test]
    fn an_expression_is_an_argument_as_it_is_where_it_is_one_piece() {
        for code in [
            "name",
            "Page.view",
            "ticket.title",
            "12",
            "1.5",
            "\"a b\"",
            "'x'",
            "( a, b )",
            "[ 1 ]",
            "{ a = (1) }",
            "(f \")\")",
            "()",
        ] {
            assert!(is_one_piece(code), "{code}");
        }
        for code in [
            "",
            "f a",
            "-1",
            "\"a\" ++ \"b\"",
            "(a) + (b)",
            "[ 1 ] ++ [ 2 ]",
            "\\_ -> 1",
            "(f \"(\") b",
        ] {
            assert!(!is_one_piece(code), "{code}");
        }
        assert_eq!(in_brackets("a ++ \"b\""), "(a ++ \"b\")");
        assert_eq!(in_brackets("a -- why"), "(a -- why\n)");
    }

    #[test]
    fn an_expression_that_nothing_can_tear_apart_is_told_by_what_is_around_it() {
        const TODO: &str = "Debug.todo \"?1\"";
        let alone = |text: &str| {
            let start = text.find(TODO).unwrap();
            stands_alone(text, &(start..start + TODO.len()))
        };
        for text in [
            "{ a = Debug.todo \"?1\"\n    , b = 1 }",
            "[ 1, Debug.todo \"?1\" ]",
            "(\\x -> Debug.todo \"?1\")",
            "a =\n    { b =\n        Debug.todo \"?1\"\n    }",
            "a =\n    Debug.todo \"?1\"\n\n\nb =",
            "a =\n    Debug.todo \"?1\"\n",
        ] {
            assert!(alone(text), "{text}");
        }
        for text in [
            "[ f Debug.todo \"?1\" ]",
            "[ a == Debug.todo \"?1\" ]",
            "( 1 + Debug.todo \"?1\" )",
            "[ Debug.todo \"?1\" ++ a ]",
            "a =\n    Debug.todo \"?1\"\n        + b",
            "a =\n    Debug.todo \"?1\"\n-- and\n        + b",
            "[ a <= Debug.todo \"?1\" ]",
        ] {
            assert!(!alone(text), "{text}");
        }
    }

    #[test]
    fn the_blank_lines_around_lines_that_go_become_those_of_one_gap() {
        let without = |text: &str, gone| {
            let lines: Vec<&str> = text.split('\n').collect();
            without_lines(&lines, gone).join("\n")
        };
        assert_eq!(without("a\n\n\nb\n\n\nc\n", 3..=3), "a\n\n\nc\n");
        assert_eq!(without("a\n\nb\n\n\nc\n", 2..=2), "a\n\n\nc\n");
        assert_eq!(without("a\n\n\nb\n\n", 3..=3), "a\n");
        assert_eq!(without("a\nb\n", 0..=0), "b\n");
        assert_eq!(
            without("-- ONE\n\n\na\n\n\n\n-- TWO\n\n\nb\n", 3..=3),
            "-- ONE\n-- TWO\n\n\nb\n"
        );
        assert_eq!(
            without("{- ONE\n-}\n\n\na\n\n\n\n-- TWO\n", 4..=4),
            "{- ONE\n-}\n-- TWO\n"
        );
    }
}
