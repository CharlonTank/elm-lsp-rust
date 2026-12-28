//! A long declaration without the code that says nothing of what somebody works
//! on: who reads three places of a function needs the way to each of them, and
//! not all of its three hundred lines.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range as Span;

use super::declarations::TopLevel;
use crate::elm_scan::{code_of, place_in};
use crate::field_inference::words;
use crate::text::code::{indentation_of, is_blank};
use crate::text::pieces::{Body, CodeLines};

/// From how many lines and bytes on a declaration is folded, and from how many
/// bytes on where nothing in it is about the subject
const LONG_LINES: usize = 60;
const LONG_TEXT: usize = 3_000;
const LONG_WITHOUT_PLACES: usize = 12_000;
/// The most lines that show what a declaration consists of, and how many more
/// there are for each place that is about the subject
const OUTLINE_LINES: usize = 30;
const LINES_FOR_A_PLACE: usize = 2;
/// The most lines that are shown of the first of many alike, as the branches of
/// a long case are
const SAMPLE_LINES: usize = 9;
/// The longest doc comment that is shown whole, and what is left of another one
const COMMENT_LINES: usize = 6;
const LINES_OF_A_LONG_COMMENT: usize = 2;
/// The most lines that are shown because they stand between two others
const GAP_LINES: usize = 3;
/// The shortest variant that is looked for in other names
const LEAST_LETTERS: usize = 4;

/// What somebody works on, by the names that stand for it in the code
#[derive(Debug, Default)]
pub(super) struct Subject {
    names: BTreeSet<String>,
    /// Those of the names that other names are made with
    variants: BTreeSet<String>,
}

impl Subject {
    pub(super) fn add(&mut self, name: &str) {
        self.names.insert(name.to_string());
    }

    /// Add a variant, which stands for itself and in other names
    pub(super) fn add_variant(&mut self, name: &str) {
        self.add(name);
        if name.chars().count() >= LEAST_LETTERS {
            self.variants.insert(name.to_string());
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    fn has(&self, name: &str) -> bool {
        self.names.contains(name)
            || self
                .variants
                .iter()
                .any(|variant| is_made_with(name, variant))
    }

    /// Where the code of a text is about it, in order
    fn places_in(&self, text: &str) -> Vec<Span<usize>> {
        let named = code_of(text).into_iter().flat_map(words);
        let about = named.filter(|name| self.has(name)).map(|name| {
            let start = place_in(text, name);
            start..start + name.len()
        });
        about.collect()
    }
}

/// Whether a name is made with that of a variant, as `isInProgress` and
/// `inProgressTickets` are with InProgress
fn is_made_with(name: &str, variant: &str) -> bool {
    let is_end = |at: usize| !name[at..].starts_with(char::is_lowercase);
    let mut inside = name.match_indices(variant);
    if inside.any(|(at, _)| is_end(at + variant.len())) {
        return true;
    }
    let mut letters = variant.chars();
    let first = letters.next().into_iter().flat_map(char::to_lowercase);
    let as_first: String = first.chain(letters).collect();
    name.starts_with(&as_first) && is_end(as_first.len())
}

/// The numbers of the lines that begin with code, and not in a comment or in a
/// string of several lines
fn lines_of_code(text: &str, lines: &CodeLines) -> Vec<usize> {
    let pieces = code_of(text).into_iter().map(|piece| {
        let start = place_in(text, piece);
        start..start + piece.len()
    });
    let pieces: Vec<Span<usize>> = pieces.collect();
    let begins_code = |number: &usize| {
        let line = lines.line(*number);
        let at = lines.start_of(*number) + indentation_of(line);
        let is_literal = line.trim_start().starts_with(['"', '\'']);
        // A literal begins where a piece ends, and what stands in one is in none
        let before = pieces.partition_point(|piece| piece.start <= at);
        let piece = before.checked_sub(1).map(|index| &pieces[index]);
        !is_blank(line)
            && piece.is_some_and(|piece| at < piece.end || is_literal && at == piece.end)
    };
    (0..lines.count()).filter(begins_code).collect()
}

/// The text of a declaration with "…" and the numbers of the lines for each part
/// that is left out: all but its head, the outer layers of its code and what is
/// around the places that are about the `subject`. `line` is the number of its
/// first line in the file. It is `None` for one that is to be read whole.
pub(super) fn folded(
    source: &str,
    declaration: &TopLevel,
    line: usize,
    subject: &Subject,
) -> Option<String> {
    let text = source[declaration.start..declaration.end].trim_end();
    let lines = CodeLines::of(text);
    if subject.is_empty() || lines.count() < LONG_LINES || text.len() < LONG_TEXT {
        return None;
    }
    let code = lines.line_at(declaration.code - declaration.start);
    let annotation = declaration.annotation.as_ref();
    let below = annotation.map(|type_| lines.line_at(type_.end - declaration.start) + 1);
    let is_outermost = |line: &str| !is_blank(line) && indentation_of(line) == 0;
    let value = below.and_then(|below| lines.line_from(below, is_outermost));
    let body = Body {
        code: value.unwrap_or(code),
        end: lines.count(),
    };
    // The type of a value says nothing of where its code is about something
    let mut places = subject.places_in(text);
    places.retain(|place| lines.line_at(place.start) >= body.code);
    if places.is_empty() && text.len() < LONG_WITHOUT_PLACES {
        return None;
    }

    let is_long_comment = code > COMMENT_LINES;
    let comment = if is_long_comment {
        LINES_OF_A_LONG_COMMENT
    } else {
        code
    };
    let mut shown: BTreeSet<usize> = (0..comment).chain(code..=body.code).collect();
    for place in &places {
        if !shown.contains(&lines.line_at(place.start)) {
            shown.extend(lines.around(place.clone(), body).shown);
        }
    }
    show_outline(&mut shown, text, &lines, body, places.len());
    let numbers: Vec<usize> = shown.iter().copied().collect();
    for pair in numbers.windows(2) {
        if pair[1] - pair[0] <= GAP_LINES + 1 {
            shown.extend(pair[0]..pair[1]);
        }
    }

    let told = with_gaps(&lines, &shown, line);
    // A little less is not worth another question
    (told.len() * 4 < text.len() * 3).then_some(told)
}

/// Show the layers of the code from the outermost in, as long as there is room
/// for them, and of the first one without it how it begins
fn show_outline(
    shown: &mut BTreeSet<usize>,
    text: &str,
    lines: &CodeLines,
    body: Body,
    places: usize,
) {
    let most = OUTLINE_LINES + LINES_FOR_A_PLACE * places;
    let mut layers: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for number in lines_of_code(text, lines) {
        if number > body.code {
            let indentation = indentation_of(lines.line(number));
            layers.entry(indentation).or_default().push(number);
        }
    }
    for layer in layers.values() {
        let more = layer.iter().filter(|number| !shown.contains(number));
        let more: Vec<usize> = more.copied().collect();
        if shown.len() + more.len() > most {
            // One of them that is there already says what they are like
            if more.len() == layer.len() {
                shown.extend(lines.first_of(layer[0]..body.end, SAMPLE_LINES));
            }
            break;
        }
        shown.extend(more);
    }
}

/// The lines that are `shown`, with "…" for those between them. `line` is the
/// number of the first one in the file.
fn with_gaps(lines: &CodeLines, shown: &BTreeSet<usize>, line: usize) -> String {
    let left_out = |stretch: Span<usize>| -> Vec<String> {
        let mut written = stretch
            .clone()
            .filter(|number| !is_blank(lines.line(*number)));
        let Some(first) = written.next() else {
            return stretch.map(|_| String::new()).collect();
        };
        let last = written.next_back().unwrap_or(first);
        let numbers = match line + first + 1 {
            from if first == last => from.to_string(),
            from => format!("{from}-{}", line + last + 1),
        };
        let indentation = " ".repeat(indentation_of(lines.line(first)));
        vec![format!("{indentation}… {numbers}")]
    };
    let mut told = Vec::new();
    let mut next = 0;
    for number in shown {
        told.extend(left_out(next..*number));
        told.push(lines.line(*number).to_string());
        next = number + 1;
    }
    told.extend(left_out(next..lines.count()));
    told.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::ElmParser;
    use crate::workspace::declarations::top_level;

    /// A module whose second declaration has some code, and that one folded
    fn told(source: &str, name: &str, subject: &Subject) -> Option<String> {
        let tree = ElmParser::new().parse(source).unwrap();
        let declarations = top_level(&tree, source).unwrap();
        let declaration = declarations.iter().find(|one| one.name == name).unwrap();
        let line = source[..declaration.start].matches('\n').count();
        folded(source, declaration, line, subject)
    }

    fn status() -> Subject {
        let mut subject = Subject::default();
        subject.add("Status");
        for variant in ["Open", "InProgress", "New"] {
            subject.add_variant(variant);
        }
        subject
    }

    /// Some fields of a record that say nothing, on lines of their own
    fn fields(name: &str, count: usize) -> String {
        let field =
            |n: usize| format!("            , {name}{n} = \"{name} of the ticket, number {n}\"\n");
        (0..count).map(field).collect()
    }

    #[test]
    fn a_name_is_made_with_a_variant() {
        for name in [
            "InProgress",
            "isInProgress",
            "inProgressTickets",
            "inProgress",
            "InProgress2",
        ] {
            assert!(status().has(name), "{name}");
        }
        // New is too short to say something in another name
        for name in [
            "reopened",
            "openedAt",
            "OpenedAt",
            "NewTicket",
            "newTicket",
            "Statuses",
        ] {
            assert!(!status().has(name), "{name}");
        }
        assert!(status().has("New"));
    }

    fn page() -> String {
        format!(
            "module Page exposing (..)

import Html


{{-| The card of a ticket.
It has a title.
It has a color.
It has a body.
It has a footer.
It has a menu.
It has a shadow.
-}}
card : Config -> Ticket -> Html msg
card config ticket =
    let
        -- Open is only named here
        labels =
            {{ first = \"first\"
{}            }}

        color =
            case ticket.status of
                Open ->
                    \"red\"

                _ ->
                    \"grey\"

        sizes =
            {{ first = \"first\"
{}            }}
    in
    div [ style color ]
        [ text labels.first
        , text sizes.first
        ]


other =
    1
",
            fields("label", 30),
            fields("size", 30)
        )
    }

    #[test]
    fn a_long_declaration_keeps_what_is_about_the_subject() {
        let expected = "{-| The card of a ticket.
It has a title.
… 8-13
card : Config -> Ticket -> Html msg
card config ticket =
    let
        -- Open is only named here
        labels =
            … 19-50
        color =
            case ticket.status of
                Open ->
                    \"red\"

                _ ->
                    \"grey\"

        sizes =
            … 61-92
    in
    div [ style color ]
        [ text labels.first
        , text sizes.first
        ]";
        assert_eq!(told(&page(), "card", &status()).unwrap(), expected);
    }

    #[test]
    fn what_is_short_or_about_something_else_is_read_whole() {
        assert_eq!(told(&page(), "other", &status()), None);
        assert_eq!(told(&page(), "card", &Subject::default()), None);
        let mut subject = Subject::default();
        subject.add("Invoice");
        assert_eq!(told(&page(), "card", &subject), None);
        // As is one that is about it nearly everywhere
        let branch = |n: usize| {
            format!("        ( Open, {n} ) ->\n            Just \"the text of number {n}\"\n\n")
        };
        let branches: String = (0..40).map(branch).collect();
        let dense = format!("module A exposing (..)\n\n\nname status n =\n    case ( status, n ) of\n{branches}        _ ->\n            Nothing\n");
        assert_eq!(told(&dense, "name", &status()), None);
    }

    #[test]
    fn of_many_alike_the_first_are_there() {
        let branch = |n: usize| {
            format!("        Error{n} ->\n            \"The text of error number {n}, which is a long one\"\n\n")
        };
        let branches: String = (0..200).map(branch).collect();
        let source = format!("module A exposing (..)\n\n\nnameOf : Error -> String\nnameOf error =\n    case error of\n{branches}        Last ->\n            \"\"\n");
        let expected = "nameOf : Error -> String
nameOf error =
    case error of
        Error0 ->
            \"The text of error number 0, which is a long one\"

        Error1 ->
            \"The text of error number 1, which is a long one\"

        Error2 ->
            \"The text of error number 2, which is a long one\"

        Error3 ->
            \"The text of error number 3, which is a long one\"

        Error4 ->
            … 20-608";
        assert_eq!(told(&source, "nameOf", &status()).unwrap(), expected);
    }

    #[test]
    fn lines_in_comments_and_long_strings_are_no_code() {
        let text =
            "a =\n    \"\"\"\n  b\n\"\"\"\n    -- c\n    ++ \"d\"\n    {- e\n  f -}\n    ++ g";
        assert_eq!(lines_of_code(text, &CodeLines::of(text)), [0, 1, 5, 8]);
    }
}
