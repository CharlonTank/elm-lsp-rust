//! The head of a file as elm-format has it: the names that the module exposes,
//! its docs and its imports.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::ops::{Range, RangeInclusive};

use super::code::{block_end, is_blank, is_title, is_upper_name, replaced, without_lines};
use super::head::{bare_name, doc_comments_in, Head, List};
use crate::parser::line_end;

/// Operators, types and then the others, each by the code of their characters,
/// as elm-format has them
fn in_order(one: &str, other: &str) -> Ordering {
    let kind = |name: &str| match name.starts_with('(') {
        true => 0,
        false if is_upper_name(name) => 1,
        false => 2,
    };
    (kind(one), one).cmp(&(kind(other), other))
}

/// What a list consists of, by the places in the text
struct Parts {
    /// Where the list opens, where what stands behind that can be about its first part
    open: Option<usize>,
    parts: Vec<(String, Range<usize>)>,
    end: usize,
}

impl Parts {
    fn of(list: &List) -> Self {
        let items = list.items.iter();
        Self {
            open: Some(list.open),
            parts: items
                .map(|item| (item.name.clone(), item.name_place.clone()))
                .collect(),
            end: list.close,
        }
    }

    fn is_in_order(&self) -> bool {
        let pairs = self.parts.windows(2);
        let mut orders = pairs.map(|pair| in_order(&pair[0].0, &pair[1].0));
        orders.all(Ordering::is_le)
    }

    /// The names of what is listed, without the variants of the types
    fn names(&self) -> Vec<&str> {
        self.parts.iter().map(|(name, _)| bare_name(name)).collect()
    }

    /// The text with the parts in order, each at the place of another. What
    /// stands between them stays, and where that is a comment, so do they: it
    /// can be about the one behind it, or the one in front. So can a comment
    /// behind the last of them, up to the end of the list, and one in front of
    /// the first. `code` is the text without its comments.
    fn sorted(&self, text: String, code: &str) -> String {
        let starts = self.parts.iter().map(|(_, place)| place.start);
        let ends = self.parts.iter().map(|(_, place)| place.end);
        let mut gaps = self.open.into_iter().chain(ends);
        let mut behind = starts
            .chain([self.end])
            .skip(usize::from(self.open.is_none()));
        let has_comment = gaps
            .by_ref()
            .zip(behind.by_ref())
            .any(|(from, to)| text[from..to] != code[from..to]);
        if has_comment || self.is_in_order() {
            return text;
        }
        let mut ordered: Vec<&(String, Range<usize>)> = self.parts.iter().collect();
        ordered.sort_by(|one, other| in_order(&one.0, &other.0));
        let mut sorted = text.clone();
        for ((_, place), (_, taken)) in self.parts.iter().zip(ordered).rev() {
            sorted.replace_range(place.clone(), &text[taken.clone()]);
        }
        sorted
    }
}

/// The lists of a head that elm-format puts in order
struct Lists<'t> {
    head: Head<'t>,
    exposed: Option<Parts>,
    /// The lines of the comment that documents the module
    doc: Option<RangeInclusive<usize>>,
    /// The lines on which "@docs" lists names in that comment
    docs: Vec<(usize, Vec<&'t str>)>,
}

/// The names behind "@docs". A line whose list goes on below, which elm-format
/// never leaves, has none.
fn listed_in_docs(line: &str) -> Option<Vec<&str>> {
    let names = line.strip_prefix("@docs")?;
    let names = names.strip_prefix(char::is_whitespace)?;
    let names: Vec<&str> = names.split(',').map(str::trim).collect();
    (!names.contains(&"")).then_some(names)
}

impl<'t> Lists<'t> {
    fn of(text: &'t str) -> Self {
        let head = Head::of(text);
        let lines: Vec<&str> = head.text.split('\n').collect();
        let first_import = head.imports.first();
        let end = first_import.map_or(lines.len(), |import| head.line_at(import.place.start));
        let doc = doc_comments_in(&lines, head.below_module()..end, 0);
        let doc = doc.into_iter().next();
        let docs = doc.clone().into_iter().flatten().filter_map(|at| {
            let is_inside = doc.as_ref().is_some_and(|doc| at < *doc.end());
            let names = listed_in_docs(lines[at]).filter(|_| is_inside)?;
            Some((at, names))
        });
        Self {
            docs: docs.collect(),
            exposed: head.exposed().map(Parts::of),
            doc,
            head,
        }
    }

    /// What each import takes from its module
    fn taken(&self) -> Vec<Parts> {
        let lists = self.head.imports.iter().filter_map(|one| one.list.as_ref());
        lists.map(Parts::of).collect()
    }

    fn imports(&self) -> Parts {
        let imports = self.head.imports.iter();
        let last = self.head.imports.last().map_or(0, |one| one.place.end);
        // A comment that the last import opens goes on below it
        let mut end = line_end(self.head.text, last);
        while end < self.head.text.len() {
            let below = line_end(self.head.text, end + 1);
            if is_blank(&self.head.text[end..below]) {
                break;
            }
            end = below;
        }
        Parts {
            open: None,
            parts: imports
                .map(|one| (one.module.clone(), one.place.clone()))
                .collect(),
            end,
        }
    }

    fn names(&self) -> Vec<&str> {
        self.exposed.as_ref().map_or(Vec::new(), Parts::names)
    }

    /// Where the exposing list of the module stands, with the word in front of it
    fn place_of_exposed(&self) -> Option<Range<usize>> {
        let list = self.head.exposed()?;
        let word = self.head.code[..list.open].rfind("exposing")?;
        Some(word..list.close + 1)
    }

    /// The exposing list as elm-format writes it: on a line for each "@docs"
    /// and a last one for the names that are in none. Without any, a list of
    /// several lines has one for each name. What takes a single line of these is
    /// on that of the module.
    fn list_in_form(&self) -> String {
        let parts = self.exposed.iter().flat_map(|list| &list.parts);
        let mut left: Vec<&str> = parts.map(|(name, _)| name.as_str()).collect();
        let mut lines: Vec<String> = Vec::new();
        for (_, names) in &self.docs {
            let taken = names.iter().filter_map(|name| {
                let at = left.iter().position(|item| bare_name(item) == *name)?;
                Some(left.remove(at))
            });
            lines.push(taken.collect::<Vec<_>>().join(", "));
        }
        left.sort_by(|one, other| in_order(one, other));
        let list = self.head.exposed();
        let has_lines = list.is_some_and(|it| self.head.text[it.open..it.close].contains('\n'));
        match self.docs.is_empty() && has_lines {
            true => lines.extend(left.into_iter().map(String::from)),
            false => lines.push(left.join(", ")),
        }
        lines.retain(|line| !line.is_empty());
        match &lines[..] {
            [_, _, ..] => format!("exposing\n    ( {}\n    )", lines.join("\n    , ")),
            _ => format!("exposing ({})", lines.concat()),
        }
    }

    /// Whether the exposing list has that form
    fn is_in_form(&self) -> bool {
        let place = self.place_of_exposed();
        place.is_some_and(|place| self.head.text[place] == self.list_in_form())
    }
}

/// The names of a list that another one lacks, by the last name before them that both have
fn lacking_in<'n>(other: &[&str], names: &[&'n str]) -> HashMap<&'n str, Vec<&'n str>> {
    let mut lacking: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut shared = "";
    for name in names {
        if other.contains(name) {
            shared = name;
        } else {
            lacking.entry(shared).or_default().push(name);
        }
    }
    lacking
}

/// What a module exposed before and does not now, each with the name that took
/// its place, if one did
fn gone_from<'n>(before: &[&'n str], after: &[&'n str]) -> HashMap<&'n str, Option<&'n str>> {
    let come = lacking_in(before, after);
    let gone = lacking_in(after, before).into_iter();
    let gone = gone.flat_map(|(shared, names)| {
        let others = come.get(shared).map_or(&[][..], Vec::as_slice);
        let mut pairs = names.iter().zip(others);
        let are_renamed = names.len() == others.len()
            && pairs.all(|(name, other)| is_upper_name(name) == is_upper_name(other));
        let others = others.iter().copied().map(Some).filter(|_| are_renamed);
        let others: Vec<Option<&str>> = others
            .chain(std::iter::repeat(None))
            .take(names.len())
            .collect();
        names.into_iter().zip(others)
    });
    gone.collect()
}

/// The head with its "@docs" after a change of what the module exposes: a name
/// that took the place of another takes it there too, and one that is exposed no
/// more is none of the docs
fn with_docs_renewed(head: &str, was: &Lists) -> String {
    let now = Lists::of(head);
    let (before, after) = (was.names(), now.names());
    if before.contains(&"..") || after.contains(&"..") {
        return head.to_string();
    }
    let gone = gone_from(&before, &after);
    let changed = now.docs.iter().filter_map(|(at, names)| {
        if !names.iter().any(|name| gone.contains_key(name)) {
            return None;
        }
        let left = names
            .iter()
            .filter_map(|name| gone.get(name).copied().unwrap_or(Some(*name)));
        let left = left.collect::<Vec<_>>().join(", ");
        Some((*at, (!left.is_empty()).then(|| format!("@docs {left}"))))
    });
    let changed: Vec<(usize, Option<String>)> = changed.collect();
    let mut lines: Vec<&str> = head.split('\n').collect();
    for (at, line) in changed.iter().rev() {
        match line {
            Some(line) => lines[*at] = line,
            None => lines = without_lines(&lines, *at..=*at),
        }
    }
    with_doc_closed(lines.join("\n"), &now)
}

/// The head with the comment that documents the module closed right below what
/// it says, if the last "@docs" has left that a single paragraph
fn with_doc_closed(head: String, was: &Lists) -> String {
    let now = Lists::of(&head);
    let Some(doc) = now
        .doc
        .filter(|_| !was.docs.is_empty() && now.docs.is_empty())
    else {
        return head;
    };
    let lines: Vec<&str> = head.split('\n').collect();
    let comment = lines[doc.clone()].join("\n");
    let inside = comment.strip_prefix("{-|");
    let Some(inside) = inside.and_then(|inside| inside.strip_suffix("-}")) else {
        return head;
    };
    let said = inside.trim_end();
    let is_apart = inside[said.len()..].matches('\n').count() > 1 && inside.ends_with('\n');
    let closed = match said.lines().any(is_blank) {
        _ if said.is_empty() => "{-| -}".to_string(),
        false if is_apart => format!("{{-|{said}\n-}}"),
        _ => return head,
    };
    let (above, below) = (&lines[..*doc.start()], &lines[doc.end() + 1..]);
    [above, &[&closed], below].concat().join("\n")
}

/// The head with its exposing list in the form of elm-format where it had that before
fn with_exposed_in_form(head: String, was: Option<&Lists>) -> String {
    let now = Lists::of(&head);
    let (Some(place), Some(exposed)) = (now.place_of_exposed(), &now.exposed) else {
        return head;
    };
    // A comment in the list keeps it as it is
    let is_plain = head[place.clone()] == now.head.code[place.clone()];
    if is_plain && was.is_none_or(Lists::is_in_form) {
        return replaced(&head, place, &now.list_in_form());
    }
    let was_in_order = |was: &Lists| was.exposed.as_ref().is_none_or(Parts::is_in_order);
    match now.docs.is_empty() && was.is_none_or(was_in_order) {
        true => exposed.sorted(head.clone(), &now.head.code),
        false => head,
    }
}

/// The comment that stands right below the imports of a head, or below the
/// module and its docs where it has none, as the title of a section does: its
/// line, and that of the end of what is above it
fn title_in(lists: &Lists) -> Option<(usize, usize)> {
    let head = &lists.head;
    let lines: Vec<&str> = head.text.split('\n').collect();
    let first_behind = |above: Option<usize>| {
        let first = above.map_or(0, |above| above + 1);
        (first..lines.len()).find(|at| !is_blank(lines[*at]))
    };
    let above = match head.imports.last() {
        Some(last) => Some(head.line_at(last.place.end)),
        None => {
            let module = head.below_module().checked_sub(1);
            let doc = first_behind(module).filter(|at| lines[*at].starts_with("{-|"));
            let doc = doc.and_then(|at| {
                doc_comments_in(&lines, at..lines.len(), 0)
                    .into_iter()
                    .next()
            });
            doc.map(|doc| *doc.end()).or(module)
        }
    };
    let title = first_behind(above).filter(|at| is_title(lines[*at]))?;
    Some((above?, title))
}

/// The head with its first import, or without its last one, and the blank lines
/// that elm-format then has above a title: three below an import, and one
/// elsewhere
fn with_title_apart(head: String, was: &Lists) -> String {
    let now = Lists::of(&head);
    let blanks = |lists: &Lists| if lists.head.imports.is_empty() { 1 } else { 3 };
    let (Some(before), Some(title)) = (title_in(was), title_in(&now)) else {
        return head;
    };
    if blanks(was) == blanks(&now) || before.1 - before.0 - 1 != blanks(was) {
        return head;
    }
    let lines: Vec<&str> = head.split('\n').collect();
    let gap = vec![""; blanks(&now)];
    [&lines[..=title.0], &gap, &lines[title.1..]]
        .concat()
        .join("\n")
}

/// The head of a file without an import, whose first declaration has a doc
/// comment right above it. To the compiler and to elm-format that is the one of
/// the module, and elm-format sets it apart from the declaration. `None` where
/// the head is another one.
fn with_doc_apart(lists: &Lists) -> Option<String> {
    let list = lists
        .head
        .exposed()
        .filter(|_| lists.head.imports.is_empty())?;
    let (above, below) = lists.head.text.split_at(list.close + 1);
    let doc = below.trim_start();
    let is_glued = doc.starts_with("{-|") && block_end(doc, 0) == Some(doc.len());
    is_glued.then(|| format!("{above}\n\n{doc}\n\n"))
}

/// The text that a file gets, with its head as elm-format has it where it had
/// that `before`: the names that the module exposes, its imports, and what these
/// take are in order, so one that is new or has changed is at its place. The
/// "@docs" of the module go by what it exposes. `before` is `None` for a file
/// that is new. All lines end as those of the file did, whatever file their code
/// is from.
pub(crate) fn head_in_order(before: Option<&str>, after: &str) -> String {
    let has_returns = before.unwrap_or(after).contains("\r\n");
    let is_mixed = has_returns
        && before.is_some_and(|text| {
            let mut lines = text.split_inclusive('\n');
            lines.any(|line| line.ends_with('\n') && !line.ends_with("\r\n"))
        });
    if is_mixed || !has_returns && !after.contains("\r\n") {
        return ordered(before, after);
    }
    let before = before.map(|text| text.replace("\r\n", "\n"));
    let text = ordered(before.as_deref(), &after.replace("\r\n", "\n"));
    match has_returns {
        true => text.replace('\n', "\r\n"),
        false => text,
    }
}

fn ordered(before: Option<&str>, after: &str) -> String {
    let head = Head::of(after).text;
    let was = before.map(Lists::of);
    let was = was.as_ref();
    if was.is_some_and(|was| was.head.text == head) {
        return after.to_string();
    }
    let renewed = was.map_or(head.to_string(), |was| with_docs_renewed(head, was));
    let mut text = with_exposed_in_form(renewed, was);
    let was_in_order =
        |was: &Lists| was.imports().is_in_order() && was.taken().iter().all(Parts::is_in_order);
    if was.is_none_or(was_in_order) {
        // Names change places within their list, so all that is around it stays where it is
        let now = Lists::of(&text);
        let sorted = now.taken().iter().fold(text.clone(), |text, names| {
            names.sorted(text, &now.head.code)
        });
        let now = Lists::of(&sorted);
        text = now.imports().sorted(sorted.clone(), &now.head.code);
    }
    if was.is_none_or(|was| with_doc_apart(was).is_none()) {
        let apart = with_doc_apart(&Lists::of(&text));
        text = apart.unwrap_or(text);
    }
    if let Some(was) = was {
        text = with_title_apart(text, was);
    }
    text + &after[head.len()..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::assert_formatted;

    const BELOW: &str = "\n\nzed : Int\nzed =\n    1\n";

    fn changed(before: &str, after: &str) -> String {
        head_in_order(Some(before), after)
    }

    #[test]
    fn what_a_change_adds_or_renames_in_the_head_goes_where_elm_format_has_it() {
        let before = "module Shop exposing (Size(..), b, d)

import Cart exposing (Item, add)
import Html
import Price
    exposing
        ( Price
        , shown
        )
";
        let after = "module Shop exposing (Size(..), b, d, Kind, b2, (|=))

import Zed as Z
import Html.Attributes
import Alpha
import Shelf exposing (Item, all)
import Html
import Price
    exposing
        ( Price
        , shown
        , Discount(..)
        , asText
        )
";
        let expected = "module Shop exposing ((|=), Kind, Size(..), b, b2, d)

import Alpha
import Html
import Html.Attributes
import Price
    exposing
        ( Discount(..)
        , Price
        , asText
        , shown
        )
import Shelf exposing (Item, all)
import Zed as Z
";
        let [before, after, expected] =
            [before, after, expected].map(|head| format!("{head}{BELOW}"));
        assert_eq!(changed(&before, &after), expected);
        assert_formatted(&expected);
        // A new file has no order to keep
        assert_eq!(head_in_order(None, &after), expected);
        // Nothing of the head has changed
        let more = format!("{after}more");
        assert_eq!(changed(&after, &more), more);
    }

    #[test]
    fn a_head_that_was_in_another_order_keeps_it() {
        // The names as the docs of a package have them, and the imports in order
        let grouped = format!(
            "module Shop exposing
    ( zed, one
    , Size, two
    )

{{-| Shop

@docs zed, one

@docs Size, two

-}}

import Html
import Price
{BELOW}"
        );
        let more = grouped
            .replace("Size, two\n    )", "Size, two\n    , added\n    )")
            .replace("import Html\n", "import Zed\nimport Html\n");
        assert_eq!(
            changed(&grouped, &more),
            more.replace(
                "import Zed\nimport Html\nimport Price\n",
                "import Html\nimport Price\nimport Zed\n"
            )
        );

        // One import list out of order says that nobody orders the imports
        let free = format!("module Shop exposing (one, two)\n\nimport Html exposing (text, div)\nimport Price\n{BELOW}");
        let added = free
            .replace("one, two", "one, two, three")
            .replace("import Html", "import Zed\nimport Html");
        assert_eq!(
            changed(&free, &added),
            added.replace("one, two, three", "one, three, two")
        );
    }

    #[test]
    fn names_and_imports_with_a_comment_between_them_stay_where_they_are() {
        let before = format!(
            "module Shop exposing
    ( one -- the first
    , two
    )

import Html
-- About prices
import Price exposing (Price)
{BELOW}"
        );
        let after = before
            .replace(", two\n", ", two\n    , three\n")
            .replace("import Html\n", "import Zed\nimport Html\n")
            .replace("(Price)", "(Price, Discount)");
        assert_eq!(
            changed(&before, &after),
            after.replace("(Price, Discount)", "(Discount, Price)")
        );
    }

    #[test]
    fn a_comment_behind_the_last_name_or_import_keeps_them_where_they_are() {
        let before = format!(
            "module Shop exposing
    ( one
    , two -- the last one
    )

import Html {{- as we have it
in all of them -}}
{BELOW}"
        );
        let after = before
            .replace("( one\n", "( three\n    , one\n")
            .replace("import Html", "import Zed\nimport Html");
        assert_eq!(changed(&before, &after), after);
        // One that stands apart is about something else
        let apart = format!("module Shop exposing (one)\n\nimport Html\n\n\n-- PRICES\n{BELOW}");
        assert_eq!(
            changed(
                &apart,
                &apart.replace("import Html", "import Zed\nimport Html")
            ),
            apart.replace("import Html", "import Html\nimport Zed")
        );
    }

    #[test]
    fn a_doc_comment_that_a_change_leaves_as_that_of_the_module_stands_apart() {
        let doc = "{-| What a status is.\n\n  - {- one -} of two\n\n-}";
        let of_type = "type Status\n    = Active\n    | Gone\n";
        let glued = format!("module Status exposing (Status(..))\n\n\n{doc}\n{of_type}");
        let formatted = format!("module Status exposing (Status(..))\n\n{doc}\n\n\n{of_type}");
        assert_eq!(head_in_order(None, &glued), formatted);
        assert_formatted(&formatted);
        // The declaration above it goes, or the only import
        let with_one = glued.replace(doc, &format!("one =\n    1\n\n\n{doc}"));
        assert_eq!(changed(&with_one, &glued), formatted);
        let with_import = glued.replace("\n\n\n", "\n\nimport Html\n\n\n");
        assert_eq!(changed(&with_import, &glued), formatted);
        // A file that had it so before keeps it, as does one with a comment of its own
        let other = glued.replace("(Status(..))", "(Other, Status(..))");
        assert_eq!(changed(&glued, &other), other);
        let both = formatted.replace(of_type, &format!("{{-| Of somebody -}}\n{of_type}"));
        assert_eq!(head_in_order(None, &both), both);
    }

    /// The names of a module whose docs list some of them, and the comment that does
    fn documented(names: &str, docs: &str) -> String {
        format!(
            "module Shop exposing{names}\n\n{{-| A shop.\n\n{docs}\n\n-}}\n\nimport Html\n{BELOW}"
        )
    }

    #[test]
    fn the_names_of_a_module_are_in_the_groups_of_its_docs_and_these_go_by_the_names() {
        let docs = "@docs open, Shop, close\n\n\n# Prices\n\n@docs Price, format";
        let before = documented(
            "\n    ( open, Shop, close\n    , Price(..), format\n    , extra\n    )",
            docs,
        );
        assert_formatted(&before);
        let with = |from: &str, to: &str| changed(&before, &before.replacen(from, to, 1));

        // What the docs do not list stands together on the last line
        let added = with("    , extra\n", "    , extra\n    , Size\n    , brand\n");
        assert_eq!(added, before.replace("extra", "Size, brand, extra"));
        assert_formatted(&added);
        // A name that takes the place of another takes it in the docs too
        let renamed = with("close\n    ,", "shut\n    ,");
        assert_eq!(renamed, before.replace("close", "shut"));
        assert_formatted(&renamed);
        // So it does where the same change exposes more names
        let both = before
            .replace("close\n    ,", "shut\n    ,")
            .replace("    , extra\n", "    , extra\n    , Size\n");
        assert_eq!(
            changed(&before, &both),
            renamed.replace("extra", "Size, extra")
        );
        // One that goes leaves them, with the line where it was alone there
        let without = with(", format\n", "\n");
        assert_eq!(without, before.replace(", format", ""));
        let less = without.replace("    , Price(..)\n", "");
        assert_eq!(
            changed(&without, &less),
            less.replace("@docs Price\n\n", "")
        );
        // What is left of the names can fit on one line
        let small = documented(" (open)", "@docs open");
        assert_formatted(&small);
        let (two, one) = ("\n    ( open\n    , close\n    )", "\n    ( open\n    )");
        let docs_of_two = "@docs open\n@docs close";
        assert_eq!(
            changed(&documented(two, docs_of_two), &documented(one, docs_of_two)),
            small
        );

        // A new file has that form from the start, unless a comment is in its list
        let unordered = documented(" (extra, close, open, Shop, format, Price(..))", docs);
        assert_eq!(head_in_order(None, &unordered), before);
        let noted = documented("\n    ( extra\n    -- first\n    , open\n    )", docs);
        assert_eq!(head_in_order(None, &noted), noted);

        // Names in another form than that of the docs stay in it
        let free = before.replace("open, Shop, close\n    ,", "Shop, open, close\n    ,");
        let more = free.replace("    , extra\n", "    , extra\n    , brand\n");
        assert_eq!(changed(&free, &more), more);
        // The names of docs that go on below stay as well
        let long = before.replace("@docs open, Shop, close", "@docs open, Shop,\n  close");
        let other = long.replace("open, Shop, close\n    ,", "start, Shop, close\n    ,");
        assert_eq!(changed(&long, &other), other);
        // And so do the docs where the module exposes everything
        let all = documented(" (..)", docs);
        assert_eq!(
            changed(
                &all,
                &all.replace("import Html", "import Html\nimport Alpha")
            ),
            all.replace("import Html", "import Alpha\nimport Html")
        );
    }

    #[test]
    fn a_comment_in_front_of_the_first_name_keeps_the_names_where_they_are() {
        let list = "module Shop exposing\n    ( -- Where it starts\n      start\n    , t\n    )\n";
        let taken = "\nimport Html exposing ({- the text -} text, wbr)\n";
        let before = format!("{list}{taken}{BELOW}");
        for (old, new) in [
            ("    , t\n", "    , t\n    , b\n"),
            ("      start\n", "      zero\n"),
            ("wbr)", "wbr, div)"),
        ] {
            let after = before.replace(old, new);
            assert_eq!(changed(&before, &after), after);
        }
    }

    #[test]
    fn types_come_before_functions_in_the_letters_of_any_script() {
        let before = format!("module Shop exposing (Zed, t)\n{BELOW}");
        let expected = format!("module Shop exposing (Zed, Élan(..), t, été)\n{BELOW}");
        let after = before.replace("Zed, t", "Zed, t, été, Élan(..)");
        assert_eq!(changed(&before, &after), expected);
        assert_formatted(&expected);
    }

    #[test]
    fn one_name_that_is_left_alone_has_no_line_to_itself() {
        let before = format!("module Shop exposing\n    ( one\n    , two\n    )\n\nimport Html\n    exposing\n        ( div\n        , text\n        )\n{BELOW}");
        let after = before
            .replace("( one\n    , two\n", "( two\n")
            .replace("( div\n        , text\n", "( text\n");
        let expected = after.replace("exposing\n    ( two\n    )", "exposing (two)");
        assert_eq!(changed(&before, &after), expected);
        assert_formatted(&expected);
        // So does one that is in no docs, with those of the others gone
        let documented = |list: &str, docs: &str| {
            format!("module Shop exposing{list}\n\n{{-| Shop{docs}\n-}}\n{BELOW}")
        };
        for (said, left) in [("", ""), ("\n\nAll of it.", "\n\nAll of it.\n")] {
            let grouped = documented(
                "\n    ( one, Two\n    , zed\n    )",
                &format!("{said}\n\n@docs one, Two\n"),
            );
            let single = documented(" (zed)", left);
            assert_formatted(&grouped);
            assert_formatted(&single);
            let after = grouped.replace("one, Two\n    , zed", "zed");
            assert_eq!(changed(&grouped, &after), single);
        }
        // Several that are left have one each
        let grouped = documented("\n    ( one\n    , Two(..), zed\n    )", "\n\n@docs one\n");
        let apart = documented("\n    ( Two(..)\n    , zed\n    )", "");
        assert_formatted(&grouped);
        assert_formatted(&apart);
        let without = grouped.replace("one\n    , Two", "Two");
        assert_eq!(changed(&grouped, &without), apart);
        // Where it stood so before, that is how its author has it
        assert_eq!(
            changed(
                &after,
                &after.replace("import Html", "import Zed\nimport Html")
            ),
            after.replace("text\n        )\n", "text\n        )\nimport Zed\n")
        );
    }

    #[test]
    fn a_title_stands_below_the_first_import_and_where_the_last_one_was() {
        for docs in ["", "{-| Shop\n\n@docs zed\n\n-}\n\n"] {
            for title in ["-- PRICES", "{- PRICES\n   of all\n-}"] {
                let module = format!("module Shop exposing (zed)\n\n{docs}");
                let without = format!("{module}{title}\n{BELOW}");
                let with_one = format!("{module}import Html\n\n\n\n{title}\n{BELOW}");
                assert_formatted(&without);
                assert_formatted(&with_one);
                let added = without.replace(title, &format!("import Html\n\n{title}"));
                assert_eq!(changed(&without, &added), with_one);
                assert_eq!(
                    changed(&with_one, &with_one.replace("import Html\n", "")),
                    without
                );
                assert_eq!(
                    changed(
                        &with_one,
                        &with_one.replace("import Html\n", "import Html\nimport Alpha\n")
                    ),
                    with_one.replace("import Html\n", "import Alpha\nimport Html\n")
                );
                // The blank lines of a file that has others stay
                let loose = with_one.replace("import Html\n\n\n\n", "import Html\n\n");
                let less = loose.replace("import Html\n", "");
                assert_eq!(changed(&loose, &less), less);
            }
        }
    }

    #[test]
    fn all_lines_of_a_file_end_as_they_did_before() {
        let before = format!("module Shop exposing (b, zed)\n\nimport Html\n{BELOW}");
        let after = before
            .replace("b, zed", "b, zed, a")
            .replace("import Html", "import Zed\nimport Html")
            + "\n\na =\n    2\n";
        let expected = after
            .replace("b, zed, a", "a, b, zed")
            .replace("import Zed\nimport Html", "import Html\nimport Zed");
        let returned = |text: &str| text.replace('\n', "\r\n");
        assert_eq!(changed(&before, &after), expected);
        // With what is new as the server writes it, or as the file has it that the code comes from
        assert_eq!(changed(&returned(&before), &after), returned(&expected));
        let added = "\n\na =\n    2\n";
        let with_added = format!("{before}{added}");
        assert_eq!(
            changed(&returned(&before), &(returned(&before) + added)),
            returned(&with_added)
        );
        let mixed = format!("{before}{}", returned(added));
        assert_eq!(changed(&before, &mixed), with_added);
        assert_eq!(head_in_order(None, &mixed), returned(&with_added));
        // One with lines of both kinds keeps them
        let mixed = before.replace("import Html\n", "import Html\r\n");
        let after = mixed.replace("b, zed", "zed, b");
        assert_eq!(changed(&mixed, &after), mixed);
    }

    #[test]
    fn the_head_of_a_long_file_is_told_from_the_rest() {
        let names: Vec<String> = (0..5_000)
            .map(|number| format!("name{number:05}"))
            .collect();
        let listing = |items: &str| format!("module Shop exposing\n    ( {items}\n    )\n{BELOW}");
        let names = names.join("\n    , ");
        assert_eq!(
            changed(&listing(&names), &listing(&format!("{names}\n    , added"))),
            listing(&format!("added\n    , {names}"))
        );
        // What reads like an import below the first declaration stands in a string
        let text = "text =\n    \"\"\"\nimport B\nimport A\n\"\"\"\n".repeat(2_000);
        let file = |names: &str| {
            format!("module Shop exposing ({names})\n\nimport Html\n{BELOW}\n\n{text}")
        };
        assert_eq!(changed(&file("b"), &file("b, a")), file("a, b"));
        // A comment takes up more than all the rest
        let about = "About. ".repeat(10_000);
        let file = |names: &str, imports: &str| {
            format!("module Shop exposing ({names})\n\n{{-| {about}\nimport Zed\n-}}\n\n{imports}{BELOW}")
        };
        assert_eq!(
            changed(
                &file("b", "import Html\n"),
                &file("b, a", "import Zed\nimport Html\n")
            ),
            file("a, b", "import Html\nimport Zed\n")
        );
    }
}
