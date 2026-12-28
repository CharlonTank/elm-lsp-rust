//! Changes of a text: those that somebody lists, those that are left between
//! two texts, and those that somebody else made in a file while a draft had a
//! change of its own for it.

use lsp_types::{self, Position, TextEdit};
use std::ops::Range;

use super::code::is_blank;

/// Two texts with more different lines than this are not looked through
const MAX_DIFFERENCES: usize = 2_000;

/// A stretch of a text and what takes its place
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Change {
    pub place: Range<usize>,
    pub new_text: String,
}

/// The text with some changes made in it, which are in its order and do not overlap
pub(crate) fn with_changes(text: &str, changes: &[Change]) -> String {
    let longer: usize = changes.iter().map(|change| change.new_text.len()).sum();
    let mut changed = String::with_capacity(text.len() + longer);
    let mut at = 0;
    for Change { place, new_text } in changes {
        changed.push_str(&text[at..place.start]);
        changed.push_str(new_text);
        at = place.end;
    }
    changed + &text[at..]
}

/// Where each line of a text begins
pub(crate) fn line_starts(text: &str) -> Vec<usize> {
    let line_breaks = text.match_indices('\n').map(|(at, _)| at + 1);
    std::iter::once(0).chain(line_breaks).collect()
}

/// Where a line and a column in bytes are in a text whose lines begin at `starts`
fn byte_of(text: &str, starts: &[usize], place: Position) -> usize {
    let line = place.line as usize;
    let Some(start) = starts.get(line) else {
        return text.len();
    };
    let end = starts.get(line + 1).map_or(text.len(), |next| next - 1);
    let mut at = end.min(start + place.character as usize);
    while !text.is_char_boundary(at) {
        at += 1;
    }
    at
}

/// Where stretches between two lines and columns are in a text
pub(crate) fn places_of(
    text: &str,
    ranges: impl IntoIterator<Item = lsp_types::Range>,
) -> Vec<Range<usize>> {
    let starts = line_starts(text);
    let byte_of = |place| byte_of(text, &starts, place);
    let places = ranges.into_iter();
    let places = places.map(|range| byte_of(range.start)..byte_of(range.end));
    places.collect()
}

/// Edits by lines as changes of the text, from the first to the last. They do
/// not overlap. Of two at one place, the one that only adds text comes first,
/// or else the one that is listed last.
pub(crate) fn changes_of(text: &str, edits: &[TextEdit]) -> Vec<Change> {
    let starts = line_starts(text);
    let is_behind = |place: Position| place.line as usize >= starts.len();
    let byte_of = |place| byte_of(text, &starts, place);
    let mut in_order: Vec<&TextEdit> = edits.iter().rev().collect();
    in_order.sort_by_key(|edit| (edit.range.start, edit.range.start != edit.range.end));
    // The line behind the last one is there once something is written into it
    let mut is_missing = true;
    let changes = in_order.into_iter().map(|edit| {
        let mut new_text = edit.new_text.clone();
        let is_first = is_behind(edit.range.end) && std::mem::take(&mut is_missing);
        if is_first && is_behind(edit.range.start) {
            new_text.insert(0, '\n');
        }
        Change {
            place: byte_of(edit.range.start)..byte_of(edit.range.end),
            new_text,
        }
    });
    changes.collect()
}

pub(crate) fn with_edits(text: &str, edits: &[TextEdit]) -> String {
    with_changes(text, &changes_of(text, edits))
}

/// Lines of a text by their numbers, and what another text has instead
#[derive(Debug, Clone, PartialEq)]
struct Difference<'t> {
    lines: Range<usize>,
    now: &'t str,
}

/// A text by its lines, each with its end
struct Lines<'t> {
    text: &'t str,
    lines: Vec<&'t str>,
    /// Where each begins, and the end of the last one
    starts: Vec<usize>,
}

impl<'t> Lines<'t> {
    fn of(text: &'t str) -> Self {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let mut starts = vec![0];
        starts.extend(lines.iter().scan(0, |end, line| {
            *end += line.len();
            Some(*end)
        }));
        Self {
            text,
            lines,
            starts,
        }
    }

    fn bytes(&self, lines: &Range<usize>) -> Range<usize> {
        self.starts[lines.start]..self.starts[lines.end]
    }
}

/// How far each diagonal gets with some differences: a place has the number of
/// lines before that are behind it, and those after by the diagonal it is on
struct Reach {
    lines: Vec<i32>,
    middle: i32,
}

impl Reach {
    fn on(&self, diagonal: i32) -> i32 {
        self.lines[(self.middle + diagonal) as usize]
    }

    /// Whether the way to a diagonal comes from the one above it, by a line that is added
    fn comes_from_above(&self, diagonal: i32, count: i32) -> bool {
        diagonal == -count || (diagonal != count && self.on(diagonal - 1) < self.on(diagonal + 1))
    }

    /// The part of it that so many differences can reach
    fn within(&self, count: i32) -> Self {
        let from = (self.middle - count - 1) as usize;
        Self {
            lines: self.lines[from..=from + 2 * (count as usize + 1)].to_vec(),
            middle: count + 1,
        }
    }
}

/// The stretches of lines that differ between two texts, from the first to the
/// last, or `None` where too many differ. This is the shortest way from one
/// text to the other, after E. Myers, "An O(ND) Difference Algorithm".
fn differences<'t>(before: &Lines, after: &Lines<'t>) -> Option<Vec<Difference<'t>>> {
    let same_ones = before.lines.iter().zip(&after.lines);
    let first = same_ones.take_while(|(one, other)| one == other).count();
    let (rest_before, rest_after) = (&before.lines[first..], &after.lines[first..]);
    let same_ones = rest_before.iter().rev().zip(rest_after.iter().rev());
    let last = same_ones.take_while(|(one, other)| one == other).count();
    let removable = &rest_before[..rest_before.len() - last];
    let addable = &rest_after[..rest_after.len() - last];

    let most = MAX_DIFFERENCES.min(removable.len() + addable.len()) as i32;
    let ends = (removable.len() as i32, addable.len() as i32);
    let mut reach = Reach {
        lines: vec![0; 2 * most as usize + 3],
        middle: most + 1,
    };
    // What was reached with one difference less, for the way back
    let mut steps = Vec::new();
    for count in 0..=most {
        steps.push(reach.within(count));
        for diagonal in (-count..=count).step_by(2) {
            let mut line = match reach.comes_from_above(diagonal, count) {
                true => reach.on(diagonal + 1),
                false => reach.on(diagonal - 1) + 1,
            };
            while line < ends.0
                && line - diagonal < ends.1
                && removable[line as usize] == addable[(line - diagonal) as usize]
            {
                line += 1;
            }
            reach.lines[(reach.middle + diagonal) as usize] = line;
            if line >= ends.0 && line - diagonal >= ends.1 {
                return Some(way_back(&steps, ends, first, after));
            }
        }
    }
    None
}

/// The way back from the end of both texts, with the differences that touch
/// each other as one. `first` is the number of the first line that differs.
fn way_back<'t>(
    steps: &[Reach],
    (mut line, mut other): (i32, i32),
    first: usize,
    after: &Lines<'t>,
) -> Vec<Difference<'t>> {
    let mut found: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    for (count, reached) in steps.iter().enumerate().skip(1).rev() {
        let diagonal = line - other;
        let is_added = reached.comes_from_above(diagonal, count as i32);
        let from = if is_added { diagonal + 1 } else { diagonal - 1 };
        line = reached.on(from);
        other = line - from;
        let (start, start_now) = (first + line as usize, first + other as usize);
        let (end, end_now) = match is_added {
            true => (start, start_now + 1),
            false => (start + 1, start_now),
        };
        match found.last_mut() {
            Some((lines, now)) if lines.start == end && now.start == end_now => {
                (lines.start, now.start) = (start, start_now);
            }
            _ => found.push((start..end, start_now..end_now)),
        }
    }
    let in_order = found.into_iter().rev();
    let with_text = in_order.map(|(lines, now)| Difference {
        lines,
        now: &after.text[after.bytes(&now)],
    });
    with_text.collect()
}

/// How many bytes two texts have in common, letter by letter
fn common<'t>(
    one: impl Iterator<Item = char> + 't,
    other: impl Iterator<Item = char> + 't,
) -> usize {
    let same = one.zip(other).take_while(|(one, other)| one == other);
    same.map(|(letter, _)| letter.len_utf8()).sum()
}

/// The changes that make one text of the other: the lines that differ, without
/// what these have in common in front and behind. All of the text is one
/// change where too many differ.
pub(crate) fn changes_by_line(before: &str, after: &str) -> Vec<Change> {
    let lines = Lines::of(before);
    let Some(found) = differences(&lines, &Lines::of(after)) else {
        return vec![Change {
            place: 0..before.len(),
            new_text: after.to_string(),
        }];
    };
    let changes = found.into_iter().map(|one| {
        let place = lines.bytes(&one.lines);
        change_at(place.start, &before[place], one.now)
    });
    changes.collect()
}

/// The change of the lines that begin at a place, without what the new ones have in common
/// with them in front and behind
fn change_at(start: usize, old: &str, now: &str) -> Change {
    let first = common(old.chars(), now.chars());
    let (start, old, now) = (start + first, &old[first..], &now[first..]);
    let last = common(old.chars().rev(), now.chars().rev());
    Change {
        place: start..start + old.len() - last,
        new_text: now[..now.len() - last].to_string(),
    }
}

/// Whether the lines that one adds belong to those right above or below that
/// the other one takes away: indented ones go on with what stands above them,
/// and what no blank line follows is about the next one, unless it is an import
fn goes_with(one: &Difference, other: &Difference) -> bool {
    let only_adds = one.lines.is_empty();
    let takes_away = other.now.split_inclusive('\n').count() < other.lines.len();
    if !only_adds || !takes_away {
        return false;
    }
    let first = one.now.lines().find(|line| !is_blank(line));
    let is_indented = first.is_some_and(|line| line.starts_with(char::is_whitespace));
    let last = one.now.strip_suffix('\n');
    let last = last.and_then(|text| text.rsplit('\n').next());
    let is_import = |line: &str| {
        let behind = line.strip_prefix("import");
        behind.is_some_and(|behind| behind.starts_with(char::is_whitespace))
    };
    let stands_apart = last.is_some_and(|line| is_blank(line) || is_import(line));
    other.lines.end == one.lines.start && is_indented
        || other.lines.start == one.lines.end && !stands_apart
}

/// The changes of `mine` that bring what `theirs` has and `base` had not, or
/// `None` where both have changed the same lines, or one of them some that the
/// other takes away. What both have the same is no change. Where both add
/// lines, those of `mine` come first.
pub(crate) fn changes_beside(base: &str, mine: &str, theirs: &str) -> Option<Vec<Change>> {
    let before = Lines::of(base);
    let changed = differences(&before, &Lines::of(mine))?;
    let wanted = differences(&before, &Lines::of(theirs))?;

    let mut changes = Vec::new();
    let mut changed = changed.iter().peekable();
    let mut longer: isize = 0;
    for one in &wanted {
        let (mut is_mine, mut is_torn) = (false, false);
        let mut meet = |own: &Difference| {
            is_mine |= own == one;
            is_torn |= goes_with(one, own) || goes_with(own, one);
        };
        while let Some(own) = changed.next_if(|own| own.lines.end <= one.lines.start) {
            meet(own);
            longer += own.now.len() as isize - before.bytes(&own.lines).len() as isize;
        }
        let next = changed.peek();
        if let Some(own) = next {
            meet(own);
        }
        if is_mine {
            continue;
        }
        if is_torn || next.is_some_and(|own| own.lines.start < one.lines.end) {
            return None;
        }
        let place = before.bytes(&one.lines);
        let start = place.start.checked_add_signed(longer)?;
        changes.push(change_at(start, &base[place], one.now));
    }
    Some(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_types::Range as Stretch;

    fn change(place: Range<usize>, new_text: &str) -> Change {
        Change {
            place,
            new_text: new_text.to_string(),
        }
    }

    #[test]
    fn edits_become_changes_of_the_text_in_its_order() {
        let edit = |start: (u32, u32), end: (u32, u32), new_text: &str| TextEdit {
            range: Stretch::new(Position::new(start.0, start.1), Position::new(end.0, end.1)),
            new_text: new_text.to_string(),
        };
        let text = "é = 1\nb = 2";
        // A column counts bytes
        let edits = [
            edit((1, 4), (1, 5), "3"),
            edit((0, 0), (0, 2), "a"),
            edit((0, 0), (0, 0), "-- "),
            edit((2, 0), (2, 0), "c = 4"),
        ];
        assert_eq!(
            changes_of(text, &edits),
            [
                change(0..0, "-- "),
                change(0..2, "a"),
                change(11..12, "3"),
                change(12..12, "\nc = 4"),
            ]
        );
        assert_eq!(with_edits(text, &edits), "-- a = 1\nb = 3\nc = 4");
        assert_eq!(with_changes(text, &[]), text);
        // A column behind the end of its line, and in the middle of a letter
        assert_eq!(
            with_edits("é\nb\n", &[edit((0, 1), (0, 9), "!")]),
            "é!\nb\n"
        );
    }

    fn merged(base: &str, mine: &str, theirs: &str) -> Option<String> {
        changes_beside(base, mine, theirs).map(|changes| with_changes(mine, &changes))
    }

    #[test]
    fn the_lines_of_both_stay_where_only_one_of_them_changed_something() {
        let base = "a\nb\nc\nd\ne\n";
        for (mine, theirs, both) in [
            (base, "a\nb\nC\nd\ne\n", "a\nb\nC\nd\ne\n"),
            ("a\nB\nc\nd\ne\n", base, "a\nB\nc\nd\ne\n"),
            (
                "a\nB\nc\nd\ne\n",
                "a\nb\nc\nd\nf\ne\ng",
                "a\nB\nc\nd\nf\ne\ng",
            ),
            (
                "a\nx\ny\nb\nc\nd\ne\n",
                "a\nb\nc\ne\n",
                "a\nx\ny\nb\nc\ne\n",
            ),
            ("b\nc\nd\ne\n", "a\nb\nc\nd\nE\n", "b\nc\nd\nE\n"),
            // Lines that touch, and lines at the same place
            ("a\nB\nc\nd\ne\n", "a\nb\nC\nd\ne\n", "a\nB\nC\nd\ne\n"),
            (
                "a\nmine\nb\nc\nd\ne\n",
                "a\ntheirs\nb\nc\nd\ne\n",
                "a\nmine\ntheirs\nb\nc\nd\ne\n",
            ),
            // What both have the same is there once
            (
                "a\nx\nb\nC\nd\ne\n",
                "a\nx\nb\nC\nd\nE\n",
                "a\nx\nb\nC\nd\nE\n",
            ),
            ("", "", ""),
        ] {
            let merged = merged(base, mine, theirs);
            assert_eq!(merged.as_deref(), Some(both), "{mine} beside {theirs}");
        }
    }

    #[test]
    fn a_new_declaration_and_a_new_import_stay_beside_what_the_other_one_takes_away() {
        let module = |parts: &str| {
            let parts = parts.chars().map(|part| format!("{part} =\n    1\n"));
            parts.collect::<Vec<_>>().join("\n\n")
        };
        for (mine, theirs, both) in [
            ("ac", "abnc", "anc"),
            ("ac", "anbc", "anc"),
            ("abnc", "ac", "anc"),
        ] {
            assert_eq!(
                merged(&module("abc"), &module(mine), &module(theirs)),
                Some(module(both))
            );
        }
        let base = "import A\nimport B\nx\n";
        let both = |mine, theirs| merged(base, mine, theirs).unwrap();
        let theirs = "import A\nimport A2\nimport B\nx\n";
        assert_eq!(both("import B\nx\n", theirs), "import A2\nimport B\nx\n");
        assert_eq!(both("import A\nx\n", theirs), "import A\nimport A2\nx\n");
    }

    #[test]
    fn lines_that_both_have_changed_and_another_text_are_not_merged() {
        for (base, mine, theirs) in [
            ("a\nb\nc\n", "a\nB\nc\n", "a\nd\nc\n"),
            ("a\nb\nc\n", "a\nc\n", "a\nd\nc\n"),
            ("a\nb\nc\nd\n", "a\nb\nx\nc\nd\n", "a\nd\n"),
        ] {
            assert_eq!(merged(base, mine, theirs), None);
        }
        // A line that belongs to what the other one takes away would go on with what stands above that
        let base = "a =\n    1\n\n\nb =\n    2\n";
        let without = "a =\n    1\n";
        let longer = "a =\n    1\n\n\nb =\n    2\n        |> c\n";
        let noted = "a =\n    1\n\n\n-- About b\nb =\n    2\n";
        for (mine, theirs) in [
            (without, longer),
            (longer, without),
            (without, noted),
            (noted, without),
        ] {
            assert_eq!(merged(base, mine, theirs), None, "{mine} beside {theirs}");
        }
        let numbered = |word: &str| -> String {
            (0..3000)
                .map(|number| format!("{word} {number}\n"))
                .collect()
        };
        assert_eq!(merged(&numbered("a"), &numbered("a"), &numbered("b")), None);
    }

    #[test]
    fn texts_of_many_lines_are_merged_for_what_differs_in_them() {
        let with = |added: &[(&str, usize)]| -> String {
            let lines = (0..5000).map(|number| {
                let new = added.iter().filter(|(_, at)| number % 100 == *at);
                let new: String = new.map(|(word, _)| format!("{word} {number}\n")).collect();
                format!("{}\n{new}", number % 7)
            });
            lines.collect()
        };
        assert_eq!(
            merged(&with(&[]), &with(&[("mine", 3)]), &with(&[("theirs", 50)])),
            Some(with(&[("mine", 3), ("theirs", 50)]))
        );
    }

    #[test]
    fn the_changes_between_two_texts_are_the_words_that_differ_in_their_lines() {
        let before = "import A\n\nfirst =\n    A.one\n\nsecond =\n    2\n";
        assert_eq!(changes_by_line(before, before), []);
        assert_eq!(
            changes_by_line(before, &before.replace("A.one", "B.one")),
            [change(22..23, "B")]
        );
        assert_eq!(
            changes_by_line(before, &before.replace("first =\n    A.one\n\n", "")),
            [change(10..29, "")]
        );
        assert_eq!(changes_by_line("", "a\n"), [change(0..0, "a\n")]);

        // A generator of its own, so that a text that fails is the same the next time
        let mut seed: u64 = 7;
        let mut random = |most: usize| {
            seed = (seed * 48271) % 2147483647;
            seed as usize % most
        };
        let line = |random: &mut dyn FnMut(usize) -> usize| {
            let end = ["🙏\r\n", "\n"][usize::from(random(9) != 0)];
            format!("{}{end}", ["", "a", "ab", "  a b", "b"][random(5)])
        };
        for _ in 0..500 {
            let count = random(12);
            let lines: Vec<String> = (0..count).map(|_| line(&mut random)).collect();
            let mut other = String::new();
            for one in &lines {
                match random(6) {
                    3 => {}
                    4 => other.push_str(&line(&mut random)),
                    5 => other.extend([one.clone(), line(&mut random)]),
                    _ => other.push_str(one),
                }
            }
            if random(4) == 0 {
                other.pop();
            }
            let text = lines.concat();
            let changes = changes_by_line(&text, &other);
            assert_eq!(with_changes(&text, &changes), other, "{text:?}");
        }
    }
}
