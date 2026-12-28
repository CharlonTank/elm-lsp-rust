//! Where a project has some text, for who looks for it: the lines under their
//! files, those that are alike told once. Of what is in too many places it says
//! how often, and in which files.

use regex::{Regex, RegexBuilder};
use std::collections::HashMap;
use std::sync::Arc;
use lsp_types::Url;

use super::{is_evergreen, Workspace};
use crate::elm_scan::scan_elm_decls;
use crate::field_inference::is_ident_char;
use crate::parallel::in_parallel;
use crate::parser::{line_end, line_start};
use crate::text::pieces::{strings_in, without_strings};
use crate::wording::{cut, listed, name_from};

/// The most characters of an answer. Who looks for something wants to know
/// where it leads.
const LENGTH: usize = 20_000;
/// Of how many lines on nobody reads all, and how many of them are shown for
/// each file but the first where even one thing is in too many places
const MANY: usize = 2_000;
const LINES_OF_MANY: usize = 4;
/// From how many lines of a file on that differ in their strings alone one is
/// shown for all, the most others that are named with it, and the most
/// characters of the strings of one of those
const LEAST_ALIKE: usize = 3;
const MOST_ALIKE: usize = 15;
const STRINGS_LENGTH: usize = 80;
/// The most files that are named with how often they have something
const FILES: usize = 12;
/// The most bytes of a line in front of what was found, and behind
const IN_FRONT: usize = 60;
const BEHIND: usize = 140;

/// A regular expression that somebody looks for
struct Pattern {
    whole: Regex,
    /// The expressions that it consists of, any of which will do. It can be one.
    parts: Vec<(String, Regex)>,
    /// Whether what it matches can go on behind the end of a line
    goes_on: bool,
}

/// Which of those a line has, by their bits
type Parts = u64;

fn bit(part: usize) -> Parts {
    1 << part
}

/// A line that has what somebody looks for
struct Place {
    number: usize,
    start: usize,
    end: usize,
    /// Where in the text the match is
    at: usize,
    parts: Parts,
}

struct Found {
    name: String,
    /// Whether it is the file that somebody named with what they look for
    is_named: bool,
    source: Arc<str>,
    places: Vec<Place>,
}

/// A line as it is shown
struct Line<'f> {
    number: usize,
    /// The top-level declaration that it stands in, if it is in one
    declaration: Option<String>,
    whole: &'f str,
    /// What is shown of it
    code: String,
    /// The line with nothing in its strings
    shape: String,
    parts: Parts,
}

/// Some lines of a file as text
struct Told {
    count: usize,
    text: String,
}

impl Workspace {
    /// The lines of the project that match a regular expression, as text. Those
    /// of the file at `uri` come first.
    pub fn find_text(&self, uri: &Url, pattern: &str) -> Result<String, String> {
        let pattern = Pattern::read(pattern)?;
        let mut files: Vec<_> = self.iter_non_evergreen_modules().collect();
        files.sort_by_key(|(module, other)| (other != uri, &module.path));
        let found = in_parallel(&files, |(module, other)| {
            let source = self.source_arc(other.as_str())?;
            let places = pattern.places_in(&source);
            (!places.is_empty()).then(|| Found {
                name: name_from(&self.root_path, &module.path),
                is_named: other == uri,
                source,
                places,
            })
        });
        let found: Vec<Found> = found.into_iter().flatten().collect();
        let deployed = match self.modules.values().any(|one| is_evergreen(&one.path)) {
            true => " The types of deployed versions were not looked at.",
            false => "",
        };
        let count: usize = found.iter().map(|file| file.places.len()).sum();
        if count == 0 {
            return Ok(format!(
                "No line of the project's Elm files has that.{deployed}"
            ));
        }
        let told = pattern.told(&found);
        let files = found.len();
        Ok(format!(
            "{count} line(s) in {files} file(s).{deployed}\n{told}"
        ))
    }
}

impl Pattern {
    fn read(pattern: &str) -> Result<Self, String> {
        let regex = |pattern: &str| RegexBuilder::new(pattern).multi_line(true).build();
        let whole = regex(pattern)
            .map_err(|error| format!("\"{pattern}\" cannot be looked for. {error}"))?;
        let marks = ["\n", "\\n", "(?s", "\\s\\S"];
        let goes_on = marks.iter().any(|mark| pattern.contains(mark));
        let flags = flags_of(pattern);
        let parts = alternatives(pattern).into_iter();
        let parts =
            parts.map(|part| Some((part.to_string(), regex(&format!("{flags}{part}")).ok()?)));
        let parts = parts.collect::<Option<Vec<_>>>();
        let are_told_apart = |parts: &Vec<_>| !goes_on && parts.len() <= Parts::BITS as usize;
        let parts = parts.filter(are_told_apart);
        Ok(Self {
            parts: parts.unwrap_or_else(|| vec![(pattern.to_string(), whole.clone())]),
            whole,
            goes_on,
        })
    }

    /// The lines of a text with a match. Each is looked at by itself, unless a
    /// match can go on behind its end.
    fn places_in(&self, source: &str) -> Vec<Place> {
        let mut places = Vec::new();
        // The number and the start of the last line, and where to go on
        let (mut number, mut start, mut from) = (0, 0, 0);
        while let Some(found) = (from <= source.len())
            .then(|| self.whole.find_at(source, from))
            .flatten()
        {
            let mut at = found.start();
            number += source[start..at].matches('\n').count();
            start = line_start(source, at);
            let end = line_end(source, at);
            from = end + 1;
            let mut parts = 1;
            if self.goes_on {
                from = from.max(found.end());
            } else {
                let line = &source[start..end];
                let Some(alone) = self.whole.find(line) else {
                    continue;
                };
                at = start + alone.start();
                parts = self.parts_in(line);
            }
            places.push(Place {
                number,
                start,
                end,
                at,
                parts,
            });
        }
        places
    }

    fn parts_in(&self, line: &str) -> Parts {
        if let [_] = &self.parts[..] {
            return 1;
        }
        let parts = self.parts.iter().enumerate();
        let matching = parts.filter(|(_, (_, regex))| regex.is_match(line));
        matching.fold(0, |all, (part, _)| all | bit(part))
    }

    /// What was found, as text. What is in few places says more than what is
    /// everywhere, so of several things the rarest come first, each with all of
    /// its lines, for as long as there is room.
    fn told(&self, found: &[Found]) -> String {
        let parts = 0..self.parts.len();
        let counted = parts.map(|part| {
            let counts = found.iter().map(|file| file.count_of(part));
            (counts.sum::<usize>(), part)
        });
        let mut counted: Vec<(usize, usize)> = counted.filter(|(count, _)| *count > 0).collect();
        counted.sort();
        let few = counted.iter().filter(|(count, _)| *count <= MANY);
        let few = few.fold(0, |all, (_, part)| all | bit(*part));
        let lines = in_parallel(found, |file| {
            file.lines(|place| file.is_named || place.parts & few != 0)
        });
        let of = |parts: Parts| {
            let files = found.iter().zip(&lines).filter_map(|(file, lines)| {
                let lines = lines.iter();
                let shown = lines.filter(|line| file.is_named || line.parts & parts != 0);
                let shown: Vec<&Line> = shown.collect();
                (!shown.is_empty()).then_some((file, shown))
            });
            each_kind_of_file(files.collect())
        };

        let mut shown = of(0);
        if length_of(&shown) > LENGTH {
            return first_of_each(found);
        }
        let (mut parts, mut left) = (0, Vec::new());
        for (count, part) in counted {
            let with = parts | bit(part);
            let text = (count <= MANY).then(|| of(with));
            match text.filter(|text| length_of(text) <= LENGTH) {
                Some(text) => (parts, shown) = (with, text),
                None => left.push((count, part)),
            }
        }
        if shown.is_empty() {
            return first_of_each(found);
        }
        if !left.is_empty() {
            shown.push_str("\nIn too many lines to show. Look for something longer, or name a file to have its lines:");
        }
        for (count, part) in left {
            let files = found
                .iter()
                .map(|file| (file.count_of(part), file.name.as_str()));
            let files: Vec<(usize, &str)> = files.filter(|(count, _)| *count > 0).collect();
            let (name, all) = (&self.parts[part].0, files.len());
            let files = most_first(files);
            shown.push_str(&format!(
                "\n- {name}: {count} line(s) in {all} file(s), {files}"
            ));
        }
        shown
    }
}

impl Found {
    /// How many of the lines have a part of what somebody looks for
    fn count_of(&self, part: usize) -> usize {
        let places = self.places.iter();
        places.filter(|place| place.parts & bit(part) != 0).count()
    }

    fn lines(&self, is_shown: impl Fn(&Place) -> bool) -> Vec<Line<'_>> {
        let shown: Vec<&Place> = self.places.iter().filter(|place| is_shown(place)).collect();
        if shown.is_empty() {
            return Vec::new();
        }
        let scanned = scan_elm_decls(&self.source).map_or(Vec::new(), |scanned| scanned.entries);
        let holder_of = |at: usize| {
            let behind = scanned.partition_point(|one| one.span.start_byte <= at);
            let holder = &scanned[behind.checked_sub(1)?];
            (at < holder.span.end_byte).then(|| holder.name.clone())
        };
        let line_of = |place: &Place| {
            let whole = &self.source[place.start..place.end];
            Line {
                number: place.number,
                declaration: holder_of(place.at),
                whole,
                code: around(whole, place.at - place.start),
                shape: without_strings(whole.trim()),
                parts: place.parts,
            }
        };
        shown.into_iter().map(line_of).collect()
    }

    fn with(&self, told: Vec<Told>) -> String {
        let lines = told.into_iter().map(|one| one.text);
        let name = std::iter::once(self.name.clone());
        name.chain(lines).collect::<Vec<_>>().join("\n")
    }
}

impl Line<'_> {
    /// The line with the declaration that it stands in, unless it begins with
    /// the name of that one
    fn told(&self) -> String {
        let number = self.number + 1;
        let words = ["type alias ", "type ", "port "].into_iter();
        let mut words = words.filter_map(|word| self.code.strip_prefix(word));
        let code = words.next().unwrap_or(&self.code);
        let begins_with = |name: &str| {
            let behind = code.strip_prefix(name);
            behind.is_some_and(|behind| !behind.starts_with(is_ident_char))
        };
        match &self.declaration {
            Some(name) if !begins_with(name) => format!("  {number} {name}: {}", self.code),
            _ => format!("  {number}: {}", self.code),
        }
    }
}

/// Files as text, each with its lines. Of several that have the same ones, as
/// those that import a module have, the first is there and the names of the
/// others with the number of the line.
fn each_kind_of_file(files: Vec<(&Found, Vec<&Line>)>) -> String {
    let mut place_of: HashMap<Vec<(Option<&str>, &str)>, usize> = HashMap::new();
    let mut kinds: Vec<(String, Vec<String>)> = Vec::new();
    for (file, lines) in &files {
        let read = lines
            .iter()
            .map(|line| (line.declaration.as_deref(), line.whole.trim()));
        let place = *place_of.entry(read.collect()).or_insert(kinds.len());
        if place == kinds.len() {
            kinds.push((file.with(told_once(lines)), Vec::new()));
        } else {
            let place_there = format!("{}:{}", file.name, lines[0].number + 1);
            kinds[place].1.push(place_there);
        }
    }
    let told = kinds.into_iter().map(|(text, others)| match &others[..] {
        [] => text,
        _ => format!("{text}\n    and the same in {}", others.join(", ")),
    });
    told.collect::<Vec<_>>().join("\n")
}

/// Lines of a file as text. Of those that are alike but for their strings, as a
/// field in each language or a pattern in many cases, the first one is there,
/// and where the others are. Where the same declarations have several of them,
/// as the records of all languages have, those are named once.
fn told_once<'l>(lines: &[&'l Line]) -> Vec<Told> {
    let mut alike: HashMap<&str, Vec<&'l Line>> = HashMap::new();
    for line in lines {
        alike.entry(&line.shape).or_default().push(line);
    }
    let mut kinds: Vec<Vec<&'l Line>> = Vec::new();
    for kind in alike.into_values() {
        if kind.len() < LEAST_ALIKE {
            kinds.extend(kind.into_iter().map(|line| vec![line]));
        } else {
            kinds.push(kind);
        }
    }
    kinds.sort_by_key(|kind| kind[0].number);

    let mut told = Vec::new();
    let mut rest = &kinds[..];
    while let [first, ..] = rest {
        let holders = holders_of(first);
        let alike = rest
            .iter()
            .take_while(|kind| holders.is_some() && holders_of(kind) == holders);
        let (run, behind) = rest.split_at(alike.count().max(1));
        rest = behind;
        let mut text: Vec<String> = run.iter().map(|kind| kind[0].told()).collect();
        if let [_, _, ..] = run {
            let others = first[1..].iter().map(|line| {
                let name = line.declaration.as_deref().unwrap_or_default();
                format!("{name} from {}", line.number + 1)
            });
            let others = listed(&others.collect::<Vec<_>>(), MOST_ALIKE, "more");
            text.push(format!(
                "    and these {} with other texts in {others}",
                run.len()
            ));
        } else if let [_, others @ ..] = &first[..] {
            let others = others.iter().map(|line| {
                let strings = cut(&strings_in(line.whole).join(" "), STRINGS_LENGTH);
                let number = (line.number + 1).to_string();
                let parts = [
                    number,
                    line.declaration.clone().unwrap_or_default(),
                    strings,
                ];
                let parts = parts.into_iter().filter(|part| !part.is_empty());
                parts.collect::<Vec<_>>().join(" ")
            });
            let others: Vec<String> = others.collect();
            if !others.is_empty() {
                text.push(format!("    and like it {}", listed(&others, MOST_ALIKE, "more")));
            }
        }
        told.push(Told {
            count: run.iter().map(Vec::len).sum(),
            text: text.join("\n"),
        });
    }
    told
}

/// The declarations that some lines which are alike stand in, where each has
/// one of its own
fn holders_of<'l>(kind: &[&'l Line]) -> Option<Vec<&'l str>> {
    let holders = kind.iter().map(|line| line.declaration.as_deref());
    let holders = holders.collect::<Option<Vec<&str>>>()?;
    let is_new = |(at, name): (usize, &&str)| !holders[..at].contains(name);
    (holders.len() > 1 && holders.iter().enumerate().all(is_new)).then_some(holders)
}

/// The first lines of each file where there are too many, as far as there is
/// room, and more of the file that somebody named
fn first_of_each(found: &[Found]) -> String {
    let mut told = Vec::new();
    let mut left = Vec::new();
    let mut room = LENGTH;
    for file in found {
        let most = if file.is_named {
            usize::MAX
        } else {
            LINES_OF_MANY
        };
        let mut shown = Vec::new();
        let mut count = 0;
        // What is alike in a file is told once, so more are read than are shown
        let read = file.places.get(MANY);
        let read = read.map_or(usize::MAX, |place| place.number);
        let lines = file.lines(|place| place.number < read);
        let lines: Vec<&Line> = lines.iter().collect();
        for one in told_once(&lines).into_iter().take(most) {
            let length = length_of(&one.text) + 1;
            if length > room {
                // What is left of it holds nothing of the next files that is worth a look
                room = 0;
                break;
            }
            room -= length;
            count += one.count;
            shown.push(one);
        }
        if count == 0 {
            left.push((file.places.len(), file.name.as_str()));
            continue;
        }
        told.push(file.with(shown));
        if count < file.places.len() {
            told.push(format!("  and {} more", file.places.len() - count));
        }
    }
    told.push("Not all lines are shown. Look for something longer, or name a file to have its lines first.".to_string());
    if !left.is_empty() {
        told.push(format!("More are in {}", most_first(left)));
    }
    told.join("\n")
}

/// Files with how often each has something, the most frequent first
fn most_first(mut files: Vec<(usize, &str)>) -> String {
    files.sort_by_key(|(count, _)| std::cmp::Reverse(*count));
    let files = files
        .iter()
        .map(|(count, name)| format!("{name} ({count})"));
    listed(&files.collect::<Vec<_>>(), FILES, "more")
}

fn length_of(text: &str) -> usize {
    text.chars().count()
}

/// The flags that a regular expression begins with
fn flags_of(pattern: &str) -> &str {
    let is_flag = |letter: char| letter.is_ascii_alphabetic() || letter == '-';
    let flags = pattern.strip_prefix("(?");
    let behind = flags.map(|flags| flags.trim_start_matches(is_flag));
    match behind.and_then(|behind| behind.strip_prefix(')')) {
        Some(behind) => &pattern[..pattern.len() - behind.len()],
        None => "",
    }
}

/// The expressions that a regular expression consists of, any of which will
/// do, without the flags that it begins with. Flags in the middle hold for all
/// that follows, so an expression with some is taken for one.
fn alternatives(pattern: &str) -> Vec<&str> {
    let flags = flags_of(pattern);
    let pattern = &pattern[flags.len()..];
    let mut inner = pattern.match_indices("(?");
    if flags.contains('x') || inner.any(|(at, _)| !flags_of(&pattern[at..]).is_empty()) {
        return vec![pattern];
    }
    let mut parts = Vec::new();
    let (mut start, mut groups, mut classes) = (0, 0, 0);
    let mut letters = pattern.char_indices();
    while let Some((at, letter)) = letters.next() {
        match letter {
            '\\' => {
                letters.next();
            }
            '[' => {
                classes += 1;
                // A bracket closes nothing where a class begins
                let behind = pattern[at + 1..].strip_prefix('^');
                if behind.unwrap_or(&pattern[at + 1..]).starts_with(']') {
                    letters.nth(usize::from(behind.is_some()));
                }
            }
            ']' if classes > 0 => classes -= 1,
            '(' if classes == 0 => groups += 1,
            ')' if classes == 0 => groups -= 1,
            '|' if classes == 0 && groups == 0 => {
                parts.push(&pattern[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(&pattern[start..]);
    parts
}

/// A line without its margin, or of a long one what is around a place in it
fn around(line: &str, at: usize) -> String {
    let cut = |at: usize| (0..=at).rev().find(|at| line.is_char_boundary(*at));
    let from = if line.len() <= IN_FRONT + BEHIND {
        0
    } else {
        cut(at.saturating_sub(IN_FRONT)).unwrap_or(0)
    };
    let to = cut(line.len().min(from + IN_FRONT + BEHIND)).unwrap_or(0);
    let more = |is_cut: bool| if is_cut { "…" } else { "" };
    let shown = line[from..to].trim();
    format!("{}{shown}{}", more(from > 0), more(to < line.len()))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{project, uri_of};
    use super::*;

    /// What is found in some modules, of which the first one is named with it
    fn find(files: &[(&str, &str)], pattern: &str) -> String {
        let (dir, workspace) = project(files);
        let found = workspace.find_text(&uri_of(&dir, files[0].0), pattern);
        found.unwrap()
    }

    #[test]
    fn a_text_is_found_with_the_declaration_that_has_it() {
        let long = format!("{}needle{}", "é".repeat(200), "x".repeat(300));
        let palette = format!(
            "module Palette exposing (..)

import Needle


{{-| A needle, or a second needle -}}
colors : List String
colors =
    [ \"needle\"
    , \"{long}\"
    ]
"
        );
        let needle = "module Needle exposing (..)\n\n\nother =\n    1\n";
        let deployed = "module Evergreen.V1.Types exposing (..)\n\n\nneedle =\n    1\n";
        let files = [
            ("Needle.elm", needle),
            ("Palette.elm", palette.as_str()),
            ("Evergreen/V1/Types.elm", deployed),
        ];
        let find = |pattern: &str| find(&files, pattern);
        let note = "The types of deployed versions were not looked at.";
        let cut = format!("…{}needle{}…", "é".repeat(30), "x".repeat(134));
        assert_eq!(
            find(r"\bneedle|needlex"),
            format!(
                "3 line(s) in 1 file(s). {note}
src/Palette.elm
  6: {{-| A needle, or a second needle -}}
  9 colors: [ \"needle\"
  10 colors: {cut}"
            )
        );
        assert!(find("(?i)^import needle$").contains("\n  3: import Needle"));
        assert_eq!(
            find("a needle\nthat"),
            format!("No line of the project's Elm files has that. {note}")
        );
        let both = find("(?i)needle");
        assert!(
            both.contains(
                "\nsrc/Needle.elm\n  1: module Needle exposing (..)\nsrc/Palette.elm\n  3: import"
            ),
            "{both}"
        );

        let (dir, workspace) = project(&files);
        let error = workspace.find_text(&uri_of(&dir, "Needle.elm"), "needle(");
        let error = error.unwrap_err();
        assert!(
            error.starts_with("\"needle(\" cannot be looked for."),
            "{error}"
        );
    }

    #[test]
    fn a_line_is_looked_at_by_itself_unless_the_pattern_goes_on() {
        let text = "a =\n    f \"x\" b \"needle\"\n\n\nneedle =\n    \"y\"\n";
        let found = |pattern: &str, goes_on: bool| {
            let pattern = Pattern::read(pattern).unwrap();
            let places = Pattern { goes_on, ..pattern }.places_in(text);
            places.iter().map(|one| one.number).collect::<Vec<usize>>()
        };
        assert_eq!(found("\"[^\"]*needle[^\"]*\"", false), [1]);
        assert_eq!(found("\"\\s*needle =\\s*\"", false), Vec::<usize>::new());
        assert_eq!(found("\"\\s*needle =\\s*\"", true), [1]);
        assert_eq!(found("needle", false), [1, 4]);
        assert_eq!(found("(?m)$", false).len(), 7);
        assert_eq!(found("", false).len(), 7);
        assert!(Pattern::read("a\\nb").unwrap().goes_on);
        assert!(!Pattern::read("a b").unwrap().goes_on);
    }

    #[test]
    fn an_expression_is_told_apart_into_those_of_which_any_will_do() {
        for (pattern, parts) in [
            ("one", &["one"][..]),
            (
                "one|t(w|v)o|[|]three|fo\\|ur",
                &["one", "t(w|v)o", "[|]three", "fo\\|ur"],
            ),
            (
                "[]|]a|[^]|]b|[[:alpha:]|]c|\\[|d",
                &["[]|]a", "[^]|]b", "[[:alpha:]|]c", "\\[", "d"],
            ),
            ("(?i)one|two", &["one", "two"]),
            ("(?:one|two)|three", &["(?:one|two)", "three"]),
            // Here the flag holds for what follows, and here a space means nothing
            ("one|(?i)two|three", &["one|(?i)two|three"]),
            ("(?x)one | two", &["one | two"]),
        ] {
            assert_eq!(alternatives(pattern), parts, "{pattern}");
            assert!(Pattern::read(pattern).is_ok(), "{pattern}");
        }
        let pattern = Pattern::read("(?i)one|two|t").unwrap();
        assert_eq!(pattern.parts_in("ONE and TWO"), 0b111);
        assert_eq!(pattern.parts_in("one"), 0b001);
        assert_eq!(Pattern::read("one\\n|two").unwrap().parts.len(), 1);
    }

    #[test]
    fn what_is_in_few_lines_is_shown_and_of_the_rest_only_where_it_is() {
        let comments = |count: usize| {
            "-- a word in progress, one of very many that stand in the comments\n".repeat(count)
        };
        let home = format!(
            "module Home exposing (..)\n\n{}\n\nkey =\n    \"in_progress\"\n",
            comments(300)
        );
        let page = format!(
            "module Page exposing (..)\n\n{}\n\nkey =\n    \"in-progress\"\n",
            comments(700)
        );
        let numbers: String = (0..700)
            .map(|n| format!("-- number {n} of the many that are in progress\n"))
            .collect();
        let other = format!("module Other exposing (..)\n\n{numbers}");
        let files = [
            ("Start.elm", "module Start exposing (..)\n"),
            ("Home.elm", &home),
            ("Other.elm", &other),
            ("Page.elm", &page),
        ];
        assert_eq!(
            find(&files, "in_progress|in progress|in-progress"),
            "1702 line(s) in 3 file(s).
src/Home.elm
  306 key: \"in_progress\"
src/Page.elm
  706 key: \"in-progress\"
In too many lines to show. Look for something longer, or name a file to have its lines:
- in progress: 1700 line(s) in 3 file(s), src/Other.elm (700), src/Page.elm (700), src/Home.elm (300)"
        );
        // Of one thing that is everywhere, the first places
        let first = find(&files, "in progress$");
        assert!(
            first.starts_with("700 line(s) in 1 file(s).\nsrc/Other.elm\n  3: -- number 0 of the many that are in progress\n"),
            "{first}"
        );
        assert!(
            first.contains("\n  6: -- number 3 of the many that are in progress\n  and 696 more\nNot all lines are shown."),
            "{first}"
        );
        // And of the file that somebody names, all there is room for
        let files = [files[2], files[0]];
        let named = find(&files, "in progress$");
        assert!(
            named.contains("\n  300: -- number 297 of the many that are in progress\n"),
            "{named}"
        );
    }

    #[test]
    fn lines_that_are_alike_are_told_once() {
        let record = |language: &str, open: &str, closed: &str| {
            format!("\n\n{language} : Words\n{language} =\n    {{ open = \"{open}\"\n    , other = 1\n    , closed = \"{closed}\"\n    }}\n")
        };
        let words = format!(
            "module Words exposing (..)\n{}{}{}",
            record("english", "Open", "Closed"),
            record("french", "Ouvert", "Fermé"),
            record("german", "Offen", "Zu"),
        );
        let user = |name: &str| {
            format!("module {name} exposing (..)\n\nimport Html\nimport Words exposing (english)\n")
        };
        let files = [
            ("Words.elm", words.as_str()),
            ("A.elm", &user("A")),
            ("B.elm", &user("B")),
            ("C.elm", "module C exposing (..)\n\nimport Words\n"),
        ];
        assert_eq!(
            find(&files, "open =|closed =|import Words"),
            "9 line(s) in 4 file(s).
src/Words.elm
  6 english: { open = \"Open\"
  8 english: , closed = \"Closed\"
    and these 2 with other texts in french from 14, german from 22
src/A.elm
  4: import Words exposing (english)
    and the same in src/B.elm:4
src/C.elm
  3: import Words"
        );
        assert_eq!(
            find(&files, "closed ="),
            "3 line(s) in 1 file(s).
src/Words.elm
  8 english: , closed = \"Closed\"
    and like it 16 french \"Fermé\", 24 german \"Zu\""
        );
    }
}
