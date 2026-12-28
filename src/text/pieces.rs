//! Pieces of code: the lines of a text that say what a place in it is about,
//! without the rest of the declaration. All of it goes by the layout that
//! elm-format gives code.

use regex::Regex;
use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::ops::Range as Span;
use std::sync::LazyLock;

use super::changes::line_starts;
use super::code::{indentation_of, is_blank};
use crate::field_inference::is_ident_char;
use crate::wording::cut;

/// The most lines that are shown of a branch, of a case with all its branches,
/// of other code and of what a condition leads to
const BRANCH_LINES: usize = 6;
const CASE_LINES: usize = 14;
const CODE_LINES: usize = 40;
const OUTCOME_LINES: usize = 2;
/// The most lines that say what a place is in, and that use a value
const OPENERS: usize = 3;
const USES: usize = 3;
/// The most fields at the start of a record that say which one it is, the most
/// fields that are called like one, and the most lines of each of those
const RECORD_LINES: usize = 3;
const LIKE_FIELDS: usize = 2;
const FIELD_LINES: usize = 4;

/// The most text of a line, and what one that is cut keeps in front of the mark
/// around code that something is asked about
pub(crate) const LINE_LENGTH: usize = 400;
const BEFORE_MARK: usize = 80;

/// A text by its lines
#[derive(Clone)]
pub(crate) struct CodeLines<'s> {
    pub(crate) text: &'s str,
    starts: Cow<'s, [usize]>,
}

/// The lines of a file that say what a place in it is about, by their numbers
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Piece {
    pub(crate) shown: BTreeSet<usize>,
    /// The line behind the last one of what they are a part of
    pub(crate) end: usize,
}

/// The lines of a declaration that has a name, by their numbers in a text
#[derive(Debug, Clone, Copy)]
pub(crate) struct Body {
    /// The first line of its code
    pub(crate) code: usize,
    /// The line behind its last one
    pub(crate) end: usize,
}

static STRINGS: LazyLock<Regex> = LazyLock::new(|| {
    let strings = r#"(?s)""".*?"""|"(?:[^"\\\n]|\\.)*""#;
    Regex::new(strings).expect("an expression that is always the same")
});

/// The strings in some code
pub(crate) fn strings_in(code: &str) -> Vec<&str> {
    STRINGS
        .find_iter(code)
        .map(|found| found.as_str())
        .collect()
}

/// The code with nothing in its strings
pub(crate) fn without_strings(code: &str) -> String {
    STRINGS.replace_all(code, "\"\"").into_owned()
}

/// Where a line has a word of its own
pub(crate) fn place_of_word(line: &str, word: &str) -> Option<usize> {
    line.match_indices(word).map(|(at, _)| at).find(|at| {
        let (before, behind) = (&line[..*at], &line[at + word.len()..]);
        !before.ends_with(|c| is_ident_char(c) || c == '.') && !behind.starts_with(is_ident_char)
    })
}

/// Whether some code ends with a word
fn ends_with_word(code: &str, word: &str) -> bool {
    let before = code.trim_end().strip_suffix(word);
    before.is_some_and(|before| !before.ends_with(is_ident_char))
}

/// Whether a line begins with `else`
fn is_otherwise(line: &str) -> bool {
    let behind = line.trim_start().strip_prefix("else");
    behind.is_some_and(|behind| !behind.starts_with(is_ident_char))
}

/// The name that a line gives a value: that of a field, of a value of a `let`
/// or of a declaration
fn named_by(line: &str) -> Option<&str> {
    let code = line.trim_start();
    let code = code.strip_prefix(['{', ',']).map_or(code, str::trim_start);
    let name = &code[..code.len() - code.trim_start_matches(is_ident_char).len()];
    let behind = &code[name.len()..];
    let is_name = name.starts_with(|c: char| c.is_lowercase());
    let end = behind.find('=')?;
    let is_value = behind[..end].ends_with(' ')
        && behind[end + 1..]
            .chars()
            .next()
            .is_none_or(char::is_whitespace)
        && behind.starts_with(' ');
    (is_name && is_value).then_some(name)
}

/// Whether a line says nothing of what it begins
fn is_bare(line: &str) -> bool {
    let bare = ["", "let", "in", "then", "else", "(", "[", "{", "<|", "|>"];
    bare.contains(&line.trim())
}

/// Whether a line is the pattern of a branch, which elm-format gives a line of
/// its own
fn is_pattern(line: &str) -> bool {
    line.trim_end().ends_with("->") && !line.contains(['"', '\\'])
}

/// The words in the name of a value: "ticket", "Status" and "Open" of ticketStatusOpen
fn words_of(name: &str) -> Vec<&str> {
    let begins = name
        .char_indices()
        .filter(|(_, letter)| letter.is_ascii_uppercase());
    let mut begins: Vec<usize> = begins.map(|(at, _)| at).filter(|at| *at > 0).collect();
    begins.insert(0, 0);
    begins.push(name.len());
    begins
        .windows(2)
        .map(|pair| &name[pair[0]..pair[1]])
        .collect()
}

/// The name of the field that a line begins
fn field_on(line: &str) -> Option<&str> {
    let is_field = line.trim_start().starts_with(['{', ',']);
    named_by(line).filter(|_| is_field)
}

impl<'s> CodeLines<'s> {
    pub(crate) fn of(text: &'s str) -> Self {
        CodeLines {
            text,
            starts: line_starts(text).into(),
        }
    }

    /// The same for a text whose lines begin at places that are known
    pub(crate) fn known(text: &'s str, starts: &'s [usize]) -> Self {
        CodeLines {
            text,
            starts: starts.into(),
        }
    }

    pub(crate) fn count(&self) -> usize {
        self.starts.len()
    }

    /// The line with a number, without its end
    pub(crate) fn line(&self, number: usize) -> &'s str {
        self.text[self.starts[number]..self.end_of(number)].trim_end_matches('\r')
    }

    /// Where the line with a number ends
    pub(crate) fn end_of(&self, number: usize) -> usize {
        let next = self.starts.get(number + 1);
        next.map_or(self.text.len(), |next| next - 1)
    }

    /// Where the line with a number begins
    pub(crate) fn start_of(&self, number: usize) -> usize {
        self.starts[number]
    }

    /// The number of the line that holds a place of the text
    pub(crate) fn line_at(&self, at: usize) -> usize {
        self.starts.partition_point(|start| *start <= at) - 1
    }

    /// The first lines of a stretch that are not blank
    pub(crate) fn first_of(
        &self,
        stretch: Span<usize>,
        most: usize,
    ) -> impl Iterator<Item = usize> + '_ {
        let written = stretch.filter(|number| !is_blank(self.line(*number)));
        written.take(most)
    }

    /// The first line from one on that `is_wanted`
    pub(crate) fn line_from(
        &self,
        first: usize,
        is_wanted: impl Fn(&str) -> bool,
    ) -> Option<usize> {
        (first..self.count()).find(|number| is_wanted(self.line(*number)))
    }

    /// The lines above one that it is in, from the nearest out, as the branch
    /// of a case and the `case` itself, up to the one that gives all of it a
    /// name. `top` is the first line that counts.
    fn openers_of(&self, at: usize, top: usize) -> Vec<usize> {
        let mut openers = Vec::new();
        let mut indentation = indentation_of(self.line(at));
        for number in (top..at).rev() {
            if indentation == 0 || openers.len() == OPENERS {
                break;
            }
            let line = self.line(number);
            if is_blank(line) || indentation_of(line) >= indentation {
                continue;
            }
            indentation = indentation_of(line);
            if !is_bare(line) {
                openers.push(number);
            }
            if named_by(line).is_some() {
                break;
            }
        }
        openers
    }

    /// The case around the branch that begins on a line, as far as it helps to
    /// read or to write a branch: all of a short one, and of others the head, so
    /// many branches `above`, the branch itself and those below with one of the
    /// patterns in `others`. `top` is the first line of the declaration.
    pub(crate) fn around_branch(
        &self,
        at: usize,
        top: usize,
        above: usize,
        others: &[String],
    ) -> Piece {
        let indentation = indentation_of(self.line(at));
        let is_outside = |line: &str| !is_blank(line) && indentation_of(line) < indentation;
        let outside = (top..at)
            .rev()
            .find(|number| is_outside(self.line(*number)));
        let head = outside.unwrap_or(top);
        let has_case = |number: &usize| place_of_word(self.line(*number), "case").is_some();
        let highest = top.max(head.saturating_sub(BRANCH_LINES));
        let first = (highest..=head).rev().find(has_case).unwrap_or(highest);
        let end = self.line_from(at + 1, is_outside).unwrap_or(self.count());

        let mut shown: BTreeSet<usize> = self.openers_of(first, top).into_iter().collect();
        shown.extend(first..=head);
        let all: Vec<usize> = self.first_of(head + 1..end, CASE_LINES + 1).collect();
        if all.len() <= CASE_LINES {
            shown.extend(all);
            return Piece { shown, end };
        }
        let begins = |number: &usize| {
            let line = self.line(*number);
            let code = line.trim_start();
            let is_comment = code.starts_with("--") || code.starts_with("{-");
            !is_blank(line) && indentation_of(line) == indentation && !is_comment
        };
        let branches: Vec<usize> = (head + 1..end).filter(begins).collect();
        let own = branches.partition_point(|branch| *branch < at);
        let mut end_of_last = end;
        for (index, branch) in branches.iter().enumerate() {
            let code = self.line(*branch).trim_start();
            let is_asked = |pattern: &String| {
                let behind = code.strip_prefix(pattern.as_str());
                behind.is_some_and(|behind| behind.starts_with(" ->"))
            };
            let is_near = index <= own && own <= index + above;
            if is_near || index > own && others.iter().any(is_asked) {
                end_of_last = branches.get(index + 1).copied().unwrap_or(end);
                shown.extend(self.first_of(*branch..end_of_last, BRANCH_LINES));
            }
        }
        Piece {
            shown,
            end: end_of_last,
        }
    }

    /// The code in a stretch of the text, with what it is in, what it leads to
    /// and what uses it
    pub(crate) fn around_code(&self, span: Span<usize>, body: Body) -> Piece {
        let (first, last) = (self.line_at(span.start), self.line_at(span.end));
        let mut shown: BTreeSet<usize> = self.openers_of(first, body.code).into_iter().collect();
        shown.extend(self.first_of(first..last + 1, CODE_LINES));
        shown.extend(self.outcomes_of(&span));
        shown.extend(self.uses_of(first, last, body));
        let end = last + 1;
        Piece { shown, end }
    }

    /// The lines that say what a place in the code of a declaration is about:
    /// what it is in and what comes of it, which is the branch below a pattern,
    /// both ways of a condition, or where the value is used that it is part of
    pub(crate) fn around(&self, span: Span<usize>, body: Body) -> Piece {
        let number = self.line_at(span.start);
        if is_pattern(self.line(number)) {
            return self.around_branch(number, body.code, 0, &[]);
        }
        self.around_code(span, body)
    }

    /// The place of a value that is still to be written, with what says which one
    /// it is and what it is like: the first fields of its record and those that
    /// are called alike, or the line above
    pub(crate) fn around_value(&self, span: Span<usize>, top: usize) -> Piece {
        let (at, end) = (self.line_at(span.start), self.line_at(span.end) + 1);
        let mut shown: BTreeSet<usize> = self.openers_of(at, top).into_iter().collect();
        match self.first_item(at) {
            Some(first) => shown.extend(self.first_of(first..at, RECORD_LINES)),
            None if at > top && !is_blank(self.line(at - 1)) => {
                shown.insert(at - 1);
            }
            None => {}
        }
        shown.extend(self.fields_like(at));
        shown.extend(self.first_of(at..end, BRANCH_LINES));
        Piece { shown, end }
    }

    /// The lines of a declaration that have some places, each with the one above
    /// where that says what for, as the pattern of a branch does. Without places
    /// it is the first lines.
    pub(crate) fn around_places(&self, body: Body, places: &[Span<usize>]) -> Piece {
        if places.is_empty() {
            return Piece {
                shown: self.first_of(body.code..body.end, CODE_LINES).collect(),
                end: body.end,
            };
        }
        let mut shown = BTreeSet::new();
        for place in places {
            let line = self.line_at(place.start);
            let above = line.checked_sub(1).filter(|above| {
                let code = self.line(*above).trim_end();
                *above > body.code && (code.ends_with("->") || code.ends_with('='))
            });
            shown.extend(above);
            shown.insert(line);
        }
        let shown: BTreeSet<usize> = shown.into_iter().take(CODE_LINES).collect();
        let end = shown.last().map_or(body.end, |last| last + 1);
        Piece { shown, end }
    }

    /// The first line of the record or list whose item begins on a line, or none
    /// where the line begins no item
    fn first_item(&self, at: usize) -> Option<usize> {
        let indentation = indentation_of(self.line(at));
        let begins_item =
            |line: &str| indentation_of(line) == indentation && line.trim_start().starts_with(',');
        if !begins_item(self.line(at)) {
            return None;
        }
        let goes_on =
            |line: &str| is_blank(line) || indentation_of(line) > indentation || begins_item(line);
        let above = (1..at).rev().find(|number| !goes_on(self.line(*number)));
        Some(above.unwrap_or(0))
    }

    /// The fields above one that are called most like it, each with its value:
    /// the text for ticketStatusPaused is written after the one for ticketStatusOpen
    fn fields_like(&self, at: usize) -> Vec<usize> {
        let indentation = indentation_of(self.line(at));
        let name_on = |number: usize| {
            let line = self.line(number);
            field_on(line).filter(|_| indentation_of(line) == indentation)
        };
        let (Some(first), Some(name)) = (self.first_item(at), name_on(at)) else {
            return Vec::new();
        };
        let words = words_of(name);
        let alike = (first..at).filter_map(|number| {
            let other = words_of(name_on(number)?);
            let same = words
                .iter()
                .zip(other)
                .take_while(|(one, other)| *one == other);
            Some((same.count(), number))
        });
        let mut alike: Vec<(usize, usize)> = alike.filter(|(shared, _)| *shared > 0).collect();
        // The nearest of those that share the most
        alike.sort_by_key(|(shared, number)| (Reverse(*shared), Reverse(*number)));
        let most = alike.first().map_or(0, |(shared, _)| *shared);
        let nearest = alike.iter().take_while(|(shared, _)| *shared == most);
        let is_part = |number: &usize| {
            let line = self.line(*number);
            !is_blank(line) && indentation_of(line) > indentation
        };
        let lines = nearest.take(LIKE_FIELDS).flat_map(|(_, number)| {
            let below = number + 1..at.min(number + FIELD_LINES);
            std::iter::once(*number).chain(below.take_while(is_part))
        });
        lines.collect()
    }

    /// The lines of a long declaration, which is the lines `within`, around a
    /// place of the text, as many as there is `room` for: some above it, which
    /// say what it is in, and the others below
    pub(crate) fn around_place(
        &self,
        within: Span<usize>,
        place: usize,
        room: usize,
    ) -> Span<usize> {
        let at = self.line_at(place);
        let is_short = |first: usize, last: usize, most: usize| {
            self.end_of(last) - self.start_of(first) <= most
        };
        let (mut first, mut last) = (at, at);
        while first > within.start && at - first < CODE_LINES && is_short(first - 1, last, room / 3)
        {
            first -= 1;
        }
        while last + 1 < within.end && is_short(first, last + 1, room) {
            last += 1;
        }
        first..last + 1
    }

    /// The lines of a piece as they are in the file, so that an answer can name
    /// the code that it is shown, and "…" for those that are left out between them
    /// and up to its end. `marked` gives a stretch of the text with marks in it.
    pub(crate) fn written(
        &self,
        piece: &Piece,
        marked: impl Fn(Span<usize>) -> String,
    ) -> Vec<String> {
        let (Some(first), Some(last)) = (piece.shown.first(), piece.shown.last()) else {
            return Vec::new();
        };
        let code = marked(self.start_of(*first)..self.end_of(*last));
        let code: Vec<&str> = code.split('\n').collect();
        let mut written = Vec::new();
        let mut next = *first;
        for number in &piece.shown {
            written.extend(self.left_out(next..*number));
            written.push(match is_blank(self.line(*number)) {
                true => String::new(),
                false => cut_line(code[number - first].trim_end_matches('\r')),
            });
            next = number + 1;
        }
        let behind = next..piece.end.min(self.count());
        if behind.clone().any(|number| !is_blank(self.line(number))) {
            written.extend(self.left_out(behind));
        }
        written
    }

    /// What stands for lines that are left out. Blank ones are no loss, and are
    /// there all the same.
    fn left_out(&self, lines: Span<usize>) -> Vec<String> {
        let mut written = lines.clone().map(|number| self.line(number));
        match written.find(|line| !is_blank(line)) {
            Some(line) => vec![format!("{}…", " ".repeat(indentation_of(line)))],
            None => lines.map(|_| String::new()).collect(),
        }
    }

    /// What a condition leads to: the first lines below the `then` and the
    /// `else` of the `if` that it belongs to, or none where the code in `span`
    /// is no part of one. elm-format has `if`, the condition and `then` on one
    /// line or each on lines of its own.
    fn outcomes_of(&self, span: &Span<usize>) -> Vec<usize> {
        let last = self.line_at(span.end);
        let (mut head, mut then) = (self.line_at(span.start), Some(last));
        let behind = &self.line(last)[(span.end - self.starts[last]).min(self.line(last).len())..];
        if !ends_with_word(behind, "then") {
            let mut steps = 0;
            for number in (0..head).rev() {
                if steps == 3 || ends_with_word(self.line(head), "if") {
                    break;
                }
                let line = self.line(number);
                if !is_blank(line) && indentation_of(line) < indentation_of(self.line(head)) {
                    (head, steps) = (number, steps + 1);
                }
            }
            then = self.line_from(last + 1, |line| line.trim() == "then");
        }
        let line = self.line(head);
        let (Some(at), Some(then)) = (place_of_word(line, "if"), then) else {
            return Vec::new();
        };
        let column = if is_otherwise(line) {
            indentation_of(line)
        } else {
            at
        };
        let is_below = |line: &str| !is_blank(line) && indentation_of(line) <= column;
        let Some(below) = self.line_from(then + 1, is_below) else {
            return Vec::new();
        };
        let mut outcomes: Vec<usize> = self.first_of(then + 1..below, OUTCOME_LINES).collect();
        if is_otherwise(self.line(below)) {
            outcomes.extend(self.first_of(below..self.count(), OUTCOME_LINES));
        }
        outcomes
    }

    /// The first lines of a declaration that use the value which the code from
    /// one line to another is all of, or a part of: what `closed` decides says
    /// more than `closed =`
    fn uses_of(&self, first: usize, last: usize, body: Body) -> Vec<usize> {
        let binding = [first, first.saturating_sub(1)]
            .into_iter()
            .find_map(|number| {
                let line = self.line(number);
                let is_field = line.trim_start().starts_with(['{', ',']);
                let name = named_by(line).filter(|_| number > body.code && !is_field)?;
                Some((number, name))
            });
        let Some((binding, name)) = binding else {
            return Vec::new();
        };
        let is_use = |number: &usize| {
            (*number < binding || *number > last)
                && place_of_word(self.line(*number), name).is_some()
        };
        let uses = (body.code..body.end).filter(is_use).take(USES);
        let with_outcome = uses.flat_map(|number| {
            let is_condition = ends_with_word(self.line(number), "then");
            number..number + 1 + usize::from(is_condition)
        });
        with_outcome.filter(|number| *number < body.end).collect()
    }
}

/// A line of code, and of a long one what is around its mark
fn cut_line(line: &str) -> String {
    static MARK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"«\d+: ").expect("an expression that is always the same"));
    if line.chars().nth(LINE_LENGTH).is_none() {
        return line.to_string();
    }
    let mark = MARK.find(line).map_or(0, |mark| mark.start());
    let before = line[..mark].char_indices().rev().nth(BEFORE_MARK - 1);
    match before {
        Some((from, _)) if from > 0 => format!("…{}", cut(&line[from..], LINE_LENGTH)),
        _ => cut(line, LINE_LENGTH),
    }
}
