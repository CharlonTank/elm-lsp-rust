//! The head of an Elm file, read and changed as text: the module declaration
//! with its exposing list, the imports, and the comments around them. A change
//! leaves the rest of the text as it is laid out, and `head_in_order` puts what
//! is new at its place.

use regex::Regex;
use std::ops::{Range, RangeInclusive};
use std::sync::LazyLock;

use super::code::{block_end, is_blank, replaced};
use crate::parser::{line_end, line_start};

fn regex(expression: &str) -> Regex {
    Regex::new(expression).expect("an expression that is always the same")
}

/// A module declaration up to the parenthesis that opens its exposing list, for
/// a module and for a port module. A part of the name holds letters of any
/// script, digits and underscores.
static MODULE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?m)^(?:port\s+)?module\s+([\p{L}\d_.]+)\s+exposing\s*\("));

/// An import up to the end of its module's name, or of its alias
static IMPORT: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^import\s+([\p{L}\d_.]+)(?:\s+as\s+[\p{L}\d_]+)?"));

/// How a module's doc comment lists names for the docs of a package
static DOCS: LazyLock<Regex> = LazyLock::new(|| regex(r"@docs(?:[^\p{L}\d_]|$)"));

/// Whether a line begins with a word of its own
fn begins_with(line: &str, word: &str) -> bool {
    let behind = line.strip_prefix(word);
    behind.is_some_and(|behind| behind.is_empty() || behind.starts_with(char::is_whitespace))
}

/// How deep in block comments a line ends that begins `depth` deep. A block
/// comment can hold another, and outside of one "--" makes a comment of the
/// rest of the line.
pub(crate) fn depth_behind(line: &str, mut depth: usize) -> usize {
    let mut rest = line.as_bytes();
    loop {
        rest = match rest {
            [b'{', b'-', rest @ ..] => {
                depth += 1;
                rest
            }
            [b'-', b'}', rest @ ..] if depth > 0 => {
                depth -= 1;
                rest
            }
            [b'-', b'-', ..] if depth == 0 => return depth,
            [_, rest @ ..] => rest,
            [] => return depth,
        }
    }
}

/// The text with every comment turned into spaces, byte for byte. What a
/// comment holds is then no part of what is read: a parenthesis, a comma, a
/// line that reads like an import. A string is not told from code, which does
/// no harm where none stands.
pub(crate) fn without_comments(text: &str) -> String {
    let mut code = String::with_capacity(text.len());
    let next_from = |at: usize| {
        let block = text[at..].find("{-").map(|found| at + found);
        let line = text[at..].find("--").map(|found| at + found);
        block.into_iter().chain(line).min()
    };
    while let Some(open) = next_from(code.len()) {
        let end = match text[open..].starts_with("{-") {
            true => block_end(text, open).unwrap_or(text.len()),
            false => line_end(text, open),
        };
        code.push_str(&text[code.len()..open]);
        let blanks = text[open..end].bytes().map(|byte| match byte {
            b'\n' => '\n',
            _ => ' ',
        });
        code.extend(blanks);
    }
    let rest = &text[code.len()..];
    code + rest
}

/// The doc comments that open in some lines, a stretch that holds nothing but
/// comments and begins `depth` deep in block comments. A doc comment opens with
/// "{-|" in the first column, outside of any other comment. Each is told by the
/// lines from the one on which it opens to the one on which it closes.
pub(crate) fn doc_comments_in(
    lines: &[&str],
    stretch: Range<usize>,
    mut depth: usize,
) -> Vec<RangeInclusive<usize>> {
    let mut docs = Vec::new();
    let mut numbers = stretch;
    while let Some(open) = numbers.next() {
        let is_doc = depth == 0 && lines[open].starts_with("{-|");
        depth = depth_behind(lines[open], depth);
        if !is_doc {
            continue;
        }
        let mut close = open;
        while depth > 0 {
            let Some(next) = numbers.next() else {
                break;
            };
            close = next;
            depth = depth_behind(lines[close], depth);
        }
        docs.push(open..=close);
    }
    docs
}

/// An exposing list, by the places of its parts in the text
#[derive(Debug, Clone)]
pub(crate) struct List {
    pub open: usize,
    pub close: usize,
    pub items: Vec<Item>,
}

#[derive(Debug, Clone)]
pub(crate) struct Item {
    /// What it takes up between the commas
    place: Range<usize>,
    /// Where its name stands in there
    pub name_place: Range<usize>,
    /// The name as it is listed, such as Msg(..)
    pub name: String,
}

/// The name in an item of a list, which can say that the variants of a type come along
pub(crate) fn bare_name(item: &str) -> &str {
    item.strip_suffix("(..)").map_or(item, str::trim_end)
}

impl List {
    /// The list whose parenthesis opens at a place of a code without comments.
    /// It can lie on one line or on several, and an item such as Msg(..) has
    /// parentheses of its own. `None` where it does not close.
    fn at(code: &str, open: usize) -> Option<Self> {
        let mut items = Vec::new();
        let (mut depth, mut start) = (0, open + 1);
        for (at, letter) in code.bytes().enumerate().skip(open) {
            match letter {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            if depth == 0 || depth == 1 && letter == b',' {
                let written = &code[start..at];
                let name = written.trim();
                let name_start = at - written.trim_start().len();
                items.push(Item {
                    place: start..at,
                    name_place: name_start..name_start + name.len(),
                    name: name.to_string(),
                });
                start = at + 1;
            }
            if depth == 0 {
                return Some(List {
                    open,
                    close: at,
                    items,
                });
            }
        }
        None
    }

    pub(crate) fn index_of(&self, name: &str) -> Option<usize> {
        let mut items = self.items.iter();
        items.position(|item| bare_name(&item.name) == bare_name(name))
    }
}

/// An import of a file
#[derive(Debug, Clone)]
pub(crate) struct Clause {
    pub module: String,
    /// From the word "import" to the end of the last line that it takes up
    pub place: Range<usize>,
    /// Where the name of the module ends, or its alias
    end_of_name: usize,
    /// Where the word "exposing" stands, if there is one
    exposing: Option<usize>,
    pub list: Option<List>,
}

impl Clause {
    fn read(code: &str, place: Range<usize>) -> Option<Self> {
        let found = IMPORT.captures(&code[place.clone()])?;
        let end_of_name = place.start + found[0].len();
        let behind = code[end_of_name..place.end].trim_start();
        let exposing = behind.strip_prefix("exposing");
        let opens = |rest: &str| rest.is_empty() || rest.starts_with([' ', '\t', '\r', '\n', '(']);
        let exposing = exposing.filter(|rest| opens(rest)).map(|rest| {
            let rest = rest.trim_start();
            (place.end - behind.len(), place.end - rest.len())
        });
        let has_list = |(_, open): &(usize, usize)| code[*open..].starts_with('(');
        let list = exposing.filter(has_list);
        Some(Self {
            module: found[1].to_string(),
            end_of_name,
            exposing: exposing.map(|(word, _)| word),
            list: list.and_then(|(_, open)| List::at(code, open)),
            place,
        })
    }
}

/// What a file holds above its first declaration. That one starts in the first
/// column and is no import. A line further down that reads like an import
/// stands in a string.
pub(crate) struct Head<'t> {
    pub text: &'t str,
    /// The same without its comments, byte for byte
    pub code: String,
    /// The name that the file declares, as a module or as a port module, and
    /// what that one exposes
    pub module: Option<(String, List)>,
    pub imports: Vec<Clause>,
    /// The number of the line on which the first declaration begins, or of all
    /// lines where there is none
    pub to: usize,
}

impl<'t> Head<'t> {
    pub(crate) fn of(text: &'t str) -> Self {
        let end = end_of_head(text);
        let line_breaks = text[..end.unwrap_or(text.len())].matches('\n').count();
        let to = line_breaks + usize::from(end.is_none());
        // The line break in front of the first declaration is no part of it
        let text = &text[..end.map_or(text.len(), |end| end.saturating_sub(1))];
        let code = without_comments(text);
        let module = MODULE.captures(&code).and_then(|found| {
            let list = List::at(&code, found.get(0)?.end() - 1)?;
            Some((found[1].to_string(), list))
        });
        let from = module.as_ref().map_or(0, |(_, list)| list.close);
        let starts = code.match_indices("import").map(|(at, _)| at);
        let starts: Vec<usize> = starts
            .filter(|at| {
                *at >= from
                    && line_start(&code, *at) == *at
                    && begins_with(&code[*at..line_end(&code, *at)], "import")
            })
            .collect();
        let ends = starts.iter().skip(1).copied().chain([code.len()]);
        let clauses = starts.iter().zip(ends).filter_map(|(start, next)| {
            let last = start + code[*start..next].trim_end().len();
            Clause::read(&code, *start..line_end(&code, last))
        });
        Self {
            imports: clauses.collect(),
            text,
            module,
            to,
            code,
        }
    }

    /// The name that the file declares
    pub(crate) fn name(&self) -> Option<&str> {
        self.module.as_ref().map(|(name, _)| name.as_str())
    }

    /// Whether it has an import of a module
    pub(crate) fn imports_from(&self, module: &str) -> bool {
        self.imports.iter().any(|import| import.module == module)
    }

    /// The exposing list of the module declaration
    pub(crate) fn exposed(&self) -> Option<&List> {
        self.module.as_ref().map(|(_, list)| list)
    }

    /// The number of the line below the module declaration, which ends where
    /// its exposing list closes
    pub(crate) fn below_module(&self) -> usize {
        self.exposed()
            .map_or(0, |list| self.line_at(list.close) + 1)
    }

    pub(crate) fn line_at(&self, at: usize) -> usize {
        self.text[..at].matches('\n').count()
    }

    /// The imports of a module that have an exposing list, each with that. A
    /// file can import a module more than once, and an import can give the
    /// module another name on the way.
    fn lists_of<'h>(&'h self, module: &'h str) -> impl Iterator<Item = (&'h Clause, &'h List)> {
        let imports = self.imports.iter().filter(move |one| one.module == module);
        imports.filter_map(|one| Some((one, one.list.as_ref()?)))
    }
}

/// Where the line of the first declaration begins, if there is one
fn end_of_head(text: &str) -> Option<usize> {
    let is_module = |line: &str| {
        let behind = line.strip_prefix("port").map(str::trim_start);
        begins_with(behind.unwrap_or(line), "module")
    };
    let (mut at, mut depth) = (0, 0);
    let mut has_module = false;
    while at < text.len() {
        let mut end = line_end(text, at);
        let line = &text[at..end];
        let is_code = depth == 0
            && !line.is_empty()
            && !line.starts_with(char::is_whitespace)
            && !line.starts_with("--")
            && !line.starts_with("{-");
        if is_code && !has_module && is_module(line) {
            has_module = true;
            let Some(close) = close_of_list(text, at) else {
                return Some(at);
            };
            end = line_end(text, close);
            depth = depth_behind(&text[close..end], 0);
        } else if is_code && !begins_with(line, "import") {
            return Some(at);
        } else {
            depth = depth_behind(line, depth);
        }
        at = end + 1;
    }
    None
}

/// Where the first list behind a place closes, outside of comments
fn close_of_list(text: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let (mut at, mut depth) = (from, 0);
    while at < bytes.len() {
        match &bytes[at..] {
            [b'{', b'-', ..] => {
                at = block_end(text, at)?;
                continue;
            }
            [b'-', b'-', ..] => at = line_end(text, at),
            [b'(', ..] => depth += 1,
            [b')', ..] if depth == 1 => return Some(at),
            [b')', ..] => depth -= 1,
            _ => {}
        }
        at += 1;
    }
    None
}

/// Where an import can go in a head, and which of its comments are about what.
/// All of it by the numbers of the lines.
///
/// Of the doc comments, the compiler takes the first one above the imports for
/// the module's, and the last one above a declaration for that declaration's.
/// With no import in between, the compiler takes a single doc comment for the
/// module's as well. One that holds "@docs" documents the module, and a move
/// takes it for the module's too. The compiler reads "@docs" anywhere in the
/// comment, where no letter, digit or underscore follows it. Any other comment
/// is taken for the declaration's where the declaration starts right below it,
/// and for the module's where anything stands in between. That rule goes by the
/// layout, the only sign there of what the author meant, and is a choice where
/// the compiler reads the comment as the module's.
#[derive(Debug, Clone, Default)]
pub(crate) struct Places {
    first_import: Option<usize>,
    /// The line that an import can follow where there is none: the last one of
    /// the module declaration, or of a comment that it opens
    below: Option<usize>,
    module_doc: Option<RangeInclusive<usize>>,
    /// The doc comment of the first declaration
    pub first_doc: Option<RangeInclusive<usize>>,
}

impl Places {
    pub(crate) fn in_head(head: &Head) -> Self {
        let lines: Vec<&str> = head.text.split('\n').collect();
        let lines = &lines[..head.to.min(lines.len())];
        let (mut below, mut depth) = (None, 0);
        if let Some(list) = head.exposed() {
            let mut last = head.line_at(list.close);
            depth = depth_behind(&head.text[list.close..line_end(head.text, list.close)], 0);
            while depth > 0 && last + 1 < lines.len() {
                last += 1;
                depth = depth_behind(lines[last], depth);
            }
            below = Some(last);
        }
        let first = below.map_or(0, |last| last + 1);
        if let (Some(import), Some(last)) = (head.imports.first(), head.imports.last()) {
            // No import holds a string, so the comments among the imports are counted as they stand
            let last = head.line_at(last.place.end);
            let among = lines.get(first..=last).unwrap_or(&[]).iter();
            let depth = among.fold(depth, |depth, line| depth_behind(line, depth));
            return Self {
                first_import: Some(head.line_at(import.place.start)),
                below,
                module_doc: None,
                first_doc: doc_comments_in(lines, last + 1..lines.len(), depth).pop(),
            };
        }
        let mut docs = doc_comments_in(lines, first..lines.len(), 0);
        let of_declaration = head.module.is_none()
            || docs.first().is_some_and(|doc| {
                let lists_names = DOCS.is_match(&lines[doc.clone()].join("\n"));
                doc.end() + 1 == lines.len() && !lists_names
            });
        let has_own = of_declaration || docs.len() > 1;
        Self {
            first_import: None,
            below,
            first_doc: docs.last().filter(|_| has_own).cloned(),
            module_doc: (!of_declaration && !docs.is_empty()).then(|| docs.swap_remove(0)),
        }
    }

    pub(crate) fn of(text: &str) -> Self {
        Self::in_head(&Head::of(text))
    }

    /// The text with one more import. It goes in front of the first import. In a
    /// file that has none it goes below the module declaration and below the
    /// doc comment of the module: an import above that comment would make it the
    /// comment of the first declaration. A blank line stands in between.
    fn with_import(&self, text: &str, import: &str) -> String {
        let start_of = |number: usize| {
            let mut line_breaks = text.match_indices('\n').map(|(at, _)| at + 1);
            match number.checked_sub(1) {
                Some(before) => line_breaks.nth(before).unwrap_or(text.len()),
                None => 0,
            }
        };
        if let Some(first) = self.first_import {
            let at = start_of(first);
            return replaced(text, at..at, &format!("{import}\n"));
        }
        let Some(below) = self.below else {
            return format!("{import}\n{text}");
        };
        let last = self.module_doc.as_ref().map_or(below, |doc| *doc.end());
        let at = line_end(text, start_of(last));
        replaced(text, at..at, &format!("\n\n{import}"))
    }
}

/// The text with one more import. Somebody who has changed the text since hands
/// in what was found before: without its first declaration, a file can read
/// otherwise.
pub(crate) fn with_import(text: &str, import: &str, places: Option<&Places>) -> String {
    match places {
        Some(places) => places.with_import(text, import),
        None => Places::of(text).with_import(text, import),
    }
}

/// The text with `name` at the end of a list, or `None` where the list needs no
/// change: it exposes everything, or the name already. Where the closing
/// parenthesis has a line to itself, as elm-format lays out a long list, the
/// name gets a line of its own above it. Elsewhere it follows the last name, in
/// front of whatever stands between that one and the parenthesis. A type with
/// its variants takes the place of the type alone.
fn with_item(text: &str, list: &List, name: &str) -> Option<String> {
    let covers = |item: &Item| {
        item.name == ".." || item.name == name || item.name.strip_suffix("(..)") == Some(name)
    };
    if list.items.iter().any(covers) {
        return None;
    }
    let is_alone = |item: &&Item| name.strip_suffix("(..)") == Some(&item.name);
    if let Some(alone) = list.items.iter().find(is_alone) {
        return Some(replaced(text, alone.name_place.clone(), name));
    }
    let line = line_start(text, list.close);
    let margin = &text[line..list.close];
    if line > list.open && is_blank(margin) {
        return Some(replaced(text, line..line, &format!("{margin}, {name}\n")));
    }
    let behind = list.items.last()?.name_place.end;
    Some(replaced(text, behind..behind, &format!(", {name}")))
}

/// The text without the item at `index` of a list that holds more than this
/// one. The comma in front of the item goes with it. Where the two have a line
/// to themselves, as elm-format lays out a long list, that line goes too, with
/// a comment that stands behind the name on it. The lines below stay: a list
/// can hold comments, such as names that are commented out or the title of a
/// group. An item that shares its line with another leaves the line and its end
/// as they were, so that a list in groups keeps its groups. The first item of a
/// list has no comma in front, so the comma behind it goes, and the next item
/// moves up to the parenthesis. Where comments stand between the two, they stay
/// on their lines, and so does the next item. Where the comma in front stands on
/// a line above the name, what follows it there stays, as the other comment
/// lines do: a comment behind the name above, in a list with its commas at the
/// ends of the lines, or a comment that the comma puts in front of the name. The
/// comma behind the name goes instead where it stands on the line of the name,
/// and the comma in front stays with the name above. Elsewhere the comma in
/// front goes after all: at the last name of such a list, and where the comma
/// behind begins the line below, as in a list whose commas end some lines and
/// begin others.
fn without_item(text: &str, list: &List, index: usize) -> String {
    let item = &list.items[index];
    let name = item.name_place.clone();
    let next = list.items.get(index + 1);
    let end_of_line = text[name.end..].find('\n').map(|found| name.end + found);
    // Whether a comment that opens behind the name closes on its line
    let is_closed = |end: usize| depth_behind(&text[name.end..end], 0) == 0;
    // Where the line of the name ends, if the name is the last on it. A block comment that opens
    // behind the name and closes further down keeps the line in place.
    let ended = end_of_line.filter(|end| *end < item.place.end && is_closed(*end));
    if index == 0 {
        let Some(next) = next else {
            return text.to_string();
        };
        let between = &text[ended.unwrap_or(name.end)..item.place.end];
        let above = &text[..name.start];
        let below = &text[next.place.start..];
        if is_blank(between) {
            return [above, below.trim_start()].concat();
        }
        return [above.trim_end_matches([' ', '\t']), between, " ", below].concat();
    }
    let comma = item.place.start - 1;
    let line = line_start(text, comma);
    let line_of_name = line_start(text, name.start);
    if let Some(end) = ended.filter(|_| line_of_name == line && is_blank(&text[line..comma])) {
        return [&text[..line], &text[end + 1..]].concat();
    }
    if line_of_name <= comma {
        return [&text[..comma], &text[name.end..]].concat();
    }

    let next_on_line =
        next.filter(|_| end_of_line.is_none_or(|end_of_line| item.place.end < end_of_line));
    let above = match next_on_line {
        Some(_) => text[..line_of_name].to_string(),
        None => [&text[..comma], &text[comma + 1..line_of_name]].concat(),
    };
    // Nothing else on the line of the name: no other name in front of it or behind it, and no parenthesis
    let in_front = &text[line_of_name..name.start];
    let first_behind = next.map_or(list.close, |next| next.name_place.start);
    let alone = end_of_line.filter(|end| is_blank(in_front) && *end < first_behind);
    if let Some(end) = alone.filter(|end| is_closed(*end)) {
        return above + &text[end + 1..];
    }
    let behind = match next_on_line {
        Some(next) => text[next.place.start..].trim_start_matches([' ', '\t']),
        None => &text[name.end..],
    };
    above + in_front + behind
}

/// The text of a module that exposes one more name, or `None` where it does already
pub(crate) fn with_exposed(text: &str, name: &str) -> Option<String> {
    let head = Head::of(text);
    with_item(text, head.exposed()?, name)
}

/// The text of a module that exposes a name no more
pub(crate) fn without_exposed(text: &str, name: &str) -> String {
    let head = Head::of(text);
    let list = head.exposed();
    let found = list.and_then(|list| Some((list, list.index_of(name)?)));
    match found {
        Some((list, at)) => without_item(text, list, at),
        None => text.to_string(),
    }
}

/// The text with a name exposed from an import of a module: in the first
/// exposing list of such an import, unless one of them has the name or
/// everything already. Where the file imports the module without a list, that
/// import gets one. A file without an import of the module gets an import of
/// its own.
pub(crate) fn with_listed(text: &str, module: &str, name: &str, places: Option<&Places>) -> String {
    let head = Head::of(text);
    let mut longer = Vec::new();
    for (_, list) in head.lists_of(module) {
        match with_item(text, list, name) {
            Some(with) => longer.push(with),
            None => return text.to_string(),
        }
    }
    if let Some(first) = longer.into_iter().next() {
        return first;
    }
    let is_plain = |one: &&Clause| one.module == module && one.exposing.is_none();
    if let Some(plain) = head.imports.iter().find(is_plain) {
        let end = plain.end_of_name;
        return replaced(text, end..end, &format!(" exposing ({name})"));
    }
    with_import(text, &format!("import {module} exposing ({name})"), places)
}

/// How the imports of a module list a name, such as Msg(..) for Msg, if one does
pub(crate) fn listed_as(text: &str, name: &str, module: &str) -> Option<String> {
    let head = Head::of(text);
    let mut items = head.lists_of(module).flat_map(|(_, list)| &list.items);
    let found = items.find(|item| bare_name(&item.name) == name);
    found.map(|item| item.name.clone())
}

/// The text without `name` in the exposing lists of its imports of a module. A
/// file can import a module more than once. An import that exposed nothing else
/// stays without its list, because the file can name the module by itself as
/// well, as in Utils.greet. The same text where no import lists the name.
pub(crate) fn without_listed(text: &str, name: &str, module: &str) -> String {
    let mut text = text.to_string();
    while let Some(less) = without_first_listed(&text, name, module) {
        text = less;
    }
    text
}

/// The text without `name` in the first of those lists that has it
fn without_first_listed(text: &str, name: &str, module: &str) -> Option<String> {
    let head = Head::of(text);
    let mut lists = head.lists_of(module);
    let (import, list, at) =
        lists.find_map(|(one, list)| Some((one, list, list.index_of(name)?)))?;
    Some(match (list.items.len(), import.exposing) {
        (1, Some(exposing)) => [text[..exposing].trim_end(), &text[list.close + 1..]].concat(),
        _ => without_item(text, list, at),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_head_ends_where_the_first_declaration_begins() {
        let below = "\n\nimport Late\n\n\nzed =\n    \"\"\"\nimport No\n\"\"\"\n";
        for head in [
            "module Shop exposing (..)\n\nimport Html\n",
            "port module Shop exposing (a\n, b)\n\n{-| Docs of zed =\nzed =\n-}\n",
            "module Shop {- of (all -} exposing -- the ( first\n    ( one )\n",
            "{- Above -}\nmodule Shop exposing (..) {- goes\non -}\n",
            "import Html\nimport Page\n    exposing\n    (view)\n",
        ] {
            let text = format!("{head}{below}");
            let found = Head::of(&text);
            assert_eq!(
                format!("{}\n", found.text),
                text[..text.find("zed =\n    \"").unwrap()]
            );
            assert_eq!(found.to, found.text.matches('\n').count() + 1);
            assert_eq!(found.imports.last().unwrap().module, "Late");
        }
        assert_eq!(Head::of("zed =\n    1\n").text, "");
        assert_eq!(Head::of("zed =\n    1\n").to, 0);
        let whole = "module Shop exposing (..)\n\nimport Html\n";
        assert_eq!((Head::of(whole).text, Head::of(whole).to), (whole, 4));
        assert!(Head::of("module Shop exposing (one\n\nzed =\n    1")
            .module
            .is_none());
    }

    #[test]
    fn an_import_has_its_name_and_its_list() {
        let head = Head::of(
            "module A exposing (..)\n\nimport Html as H exposing\n    ( div -- (one\n    , Msg (..)\n    )\nimport Page.Übersicht\nimport List exposing (..) -- all\n\n-- NEXT\n",
        );
        let told = head.imports.iter().map(|one| {
            let names = one.list.iter().flat_map(|list| &list.items);
            let names: Vec<&str> = names.map(|item| bare_name(&item.name)).collect();
            (one.module.as_str(), names.join(" "))
        });
        assert_eq!(
            told.collect::<Vec<_>>(),
            [
                ("Html", "div Msg".to_string()),
                ("Page.Übersicht", String::new()),
                ("List", "..".to_string())
            ]
        );
        assert!(head.text[..head.imports[2].place.end].ends_with("-- all"));
    }

    #[test]
    fn a_name_goes_in_and_out_of_lists_of_any_layout() {
        for (list, longer, shorter) in [
            ("(a, b, c)", "(a, b, c, d)", "(a, c)"),
            (
                "\n    ( a\n    , b\n    , c\n    )",
                "\n    ( a\n    , b\n    , c\n    , d\n    )",
                "\n    ( a\n    , c\n    )",
            ),
            (
                "\n    ( a, -- one\n      b, -- two\n      c -- three\n    )",
                "\n    ( a, -- one\n      b, -- two\n      c -- three\n    , d\n    )",
                "\n    ( a, -- one\n      c -- three\n    )",
            ),
            ("(a, b(..), c)", "(a, b(..), c, d)", "(a, c)"),
        ] {
            let text = |list: &str| format!("module Shop exposing {list}\n\n\na =\n    1\n");
            let before = text(list);
            assert_eq!(with_exposed(&before, "d"), Some(text(longer)));
            assert_eq!(without_exposed(&before, "b"), text(shorter));
            assert_eq!(with_exposed(&before, "a"), None);
            assert_eq!(without_exposed(&before, "x"), before);
        }
        let types = "module Shop exposing (Msg, a)\n";
        assert_eq!(
            with_exposed(types, "Msg(..)").as_deref(),
            Some("module Shop exposing (Msg(..), a)\n")
        );
        assert_eq!(with_exposed("module Shop exposing (..)\n", "a"), None);
    }

    #[test]
    fn a_file_takes_a_name_from_a_module_by_the_import_that_it_has() {
        let text =
            |imports: &str| format!("module Shop exposing (..)\n\n{imports}\n\na =\n    1\n");
        let with = |imports: &str| with_listed(&text(imports), "Page.View", "Msg(..)", None);
        for (before, after) in [
            (
                "import Page.View\n",
                "import Page.View exposing (Msg(..))\n",
            ),
            (
                "import Page.View as View\n",
                "import Page.View as View exposing (Msg(..))\n",
            ),
            (
                "import Page.View exposing (view)\nimport Page.View as P\n",
                "import Page.View exposing (view, Msg(..))\nimport Page.View as P\n",
            ),
            (
                "import Page.View exposing (view)\nimport Page.View exposing (..)\n",
                "import Page.View exposing (view)\nimport Page.View exposing (..)\n",
            ),
            (
                "import Page\n",
                "import Page.View exposing (Msg(..))\nimport Page\n",
            ),
        ] {
            assert_eq!(with(before), text(after), "{before}");
        }
        let twice =
            text("import Page.View exposing (view, a)\nimport Page.View as P exposing (view)\n");
        assert_eq!(
            without_listed(&twice, "view", "Page.View"),
            text("import Page.View exposing (a)\nimport Page.View as P\n")
        );
        assert_eq!(
            listed_as(&twice, "view", "Page.View").as_deref(),
            Some("view")
        );
        assert_eq!(listed_as(&twice, "b", "Page.View"), None);
    }

    #[test]
    fn a_first_import_goes_below_the_docs_of_the_module() {
        let one = "\none =\n    1\n";
        for (above, below) in [
            ("module A exposing (..)", String::new()),
            (
                "module A exposing (..)\n\n{-| All of it\n-}",
                format!("\n{one}"),
            ),
            ("module A exposing (..) {- a\nb -}", String::new()),
            (
                "module A exposing (..)\n\n{-| Of A\n\n@docs one\n-}",
                one.to_string(),
            ),
        ] {
            let text = format!("{above}\n{below}");
            assert_eq!(
                with_import(&text, "import B", None),
                format!("{above}\n\nimport B\n{below}")
            );
        }
        // Right above the declaration, the comment is about that one
        let glued = "module A exposing (..)\n\n{-| One\n-}\none =\n    1\n";
        assert_eq!(
            with_import(glued, "import B", None),
            glued.replacen("(..)\n", "(..)\n\nimport B\n", 1)
        );
        assert_eq!(
            with_import("one = 1\n", "import B", None),
            "import B\none = 1\n"
        );
    }
}
