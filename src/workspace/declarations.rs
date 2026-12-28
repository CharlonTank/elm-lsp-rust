//! The top-level declarations of a module by their names: where each one
//! stands, with its comment and its type, and the edits that write new ones.
//!
//! All of this works on a text alone. The text can be that of a file, or of
//! one that is still to be written.

use lsp_types::{Position, Range, TextEdit};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range as Span;
use tree_sitter::{Node, Tree};

use super::replacements::in_one_line;
use super::variant_operations::code_bytes;
use crate::elm_scan::{scan_elm_decls, scan_fields, DeclEntry, DeclKind, ScannedDecls};
use crate::parser::{child_of_kind, line_end, line_start, ElmParser};
use crate::text::code::{block_end, without_margin};

/// A top-level declaration, by the bytes of the text it stands in
#[derive(Debug, Clone, PartialEq)]
pub struct TopLevel {
    pub name: String,
    /// A type or a type alias. Its name is no name of a value.
    pub is_type: bool,
    /// Where it begins, its doc comment included
    pub start: usize,
    /// Where its code begins, the type annotation of a value included
    pub code: usize,
    /// Where it ends, with a comment that closes it
    pub end: usize,
    /// The type annotation of a value, or the whole of a port
    pub annotation: Option<Span<usize>>,
    /// Whether it says what the name stands for, and not only its type
    pub has_body: bool,
}

/// A top-level declaration as a client is told of it, by its lines
#[derive(Debug, Clone, PartialEq)]
pub struct DeclarationLines {
    pub name: String,
    /// The first line, that of its doc comment included
    pub start: u32,
    /// The first line of its code
    pub code: u32,
    /// The last line
    pub end: u32,
    /// The type annotation of a value on one line, without the name
    pub signature: Option<String>,
}

/// What to write into a module
#[derive(Debug, Default)]
pub struct Wanted {
    /// Top-level declarations, each as it stands in a file. One whose name the
    /// module declares takes the place of that one, and the others are new.
    pub source: String,
    /// Imports to have, with or without the word `import`
    pub imports: Vec<String>,
    /// Names to list in the module's exposing list
    pub expose: Vec<String>,
    /// Names of declarations to take out
    pub remove: Vec<String>,
    /// The declaration that new ones follow. Without it a new type goes below
    /// the first types of the module, and other new code to the end.
    pub after: Option<String>,
}

/// The edits that write what was wanted, and what they do
#[derive(Debug, Default)]
pub struct Written {
    /// The text that the edits are made in, where it is not the one that was given
    pub begins: Option<String>,
    pub edits: Vec<TextEdit>,
    pub replaced: Vec<String>,
    /// Those of them that had a type annotation, and have none in the new code
    pub untyped: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

/// The top-level declarations of a text in their order, or `None` where it
/// does not read as Elm. A body that does not parse is no trouble: a
/// declaration ends where the next one begins in the first column.
pub fn top_level(tree: &Tree, source: &str) -> Option<Vec<TopLevel>> {
    Some(below_head(head_of(tree), &scan_elm_decls(source)?, source))
}

/// The same without a syntax tree, which takes a second for ten megabytes of
/// text. Only what stands above the first declaration is parsed.
fn top_level_of(parser: &ElmParser, source: &str) -> Option<Vec<TopLevel>> {
    let scanned = scan_elm_decls(source)?;
    let first = scanned.entries.first();
    let above = first.map_or(source, |first| &source[..first.span.start_byte]);
    Some(below_head(head_of(&parser.parse(above)?), &scanned, source))
}

/// The length of a declaration from which on it is read by its fields
const LONG_DECLARATION: usize = 50_000;

/// The lines of a text in parts, for those who need the syntax tree of a few:
/// a tree of all takes a second for ten megabytes
pub(super) struct Parts {
    /// What stands above the declarations
    above: Span<usize>,
    /// The lines of each declaration, or those of its fields, as `scan_fields`
    /// has them, where it is a long record such as the translations of an app,
    /// or the type of one
    declarations: Vec<Vec<Span<usize>>>,
}

/// The lines above the declarations of a text and all of those of each type
/// that is wanted by its name, or all of a text that does not read as Elm by
/// its lines
pub(super) fn lines_of_types(source: &str, is_wanted: impl Fn(&str) -> bool) -> Vec<Span<usize>> {
    let Some(scanned) = scan_elm_decls(source) else {
        return std::iter::once(0..source.len()).collect();
    };
    let first = scanned.entries.first();
    let above = first.map_or(source.len(), |first| {
        line_start(source, first.span.start_byte)
    });
    let is_type = |entry: &&DeclEntry| {
        matches!(entry.kind, DeclKind::Type | DeclKind::TypeAlias) && is_wanted(&entry.name)
    };
    let types = scanned.entries.iter().filter(is_type).map(|entry| {
        let below = line_end(source, entry.span.end_byte) + 1;
        line_start(source, entry.span.start_byte)..below.min(source.len())
    });
    std::iter::once(0..above).chain(types).collect()
}

impl Parts {
    /// A text that does not read as Elm by its lines is one part
    pub(super) fn of(parser: &ElmParser, source: &str) -> Self {
        let Some(found) = top_level_of(parser, source) else {
            let whole = 0..source.len();
            return Parts {
                above: 0..0,
                declarations: vec![vec![whole]],
            };
        };
        let first = found.first();
        let above = 0..first.map_or(source.len(), |first| line_start(source, first.start));
        let declarations = found.iter().map(|declaration| {
            let below = line_end(source, declaration.end) + 1;
            let lines = line_start(source, declaration.start)..below.min(source.len());
            let is_long = lines.len() > LONG_DECLARATION;
            let fields = is_long.then(|| scan_fields(&source[lines.clone()]));
            let Some(fields) = fields.flatten() else {
                return vec![lines];
            };
            let at = |field: Span<usize>| lines.start + field.start..lines.start + field.end;
            fields.into_iter().map(at).collect()
        });
        Parts {
            above,
            declarations: declarations.collect(),
        }
    }

    /// The code of each declaration, or of each of its fields
    pub(super) fn codes<'s>(&'s self, source: &'s str) -> impl Iterator<Item = &'s str> {
        let parts = self.declarations.iter().flatten();
        parts.map(|part| &source[part.clone()])
    }

    /// What to parse for the declarations that are wanted by their code: the
    /// lines above all of them, and those of each. Of a long record it is the
    /// fields that are wanted, those beside them, as one that goes takes a
    /// comma along, and the last one, below which a new one goes.
    pub(super) fn wanted(
        &self,
        source: &str,
        is_wanted: impl Fn(&str) -> bool,
    ) -> Vec<Span<usize>> {
        let mut stretches = vec![self.above.clone()];
        for parts in &self.declarations {
            let picked: Vec<bool> = parts
                .iter()
                .map(|part| is_wanted(&source[part.clone()]))
                .collect();
            if !picked.contains(&true) {
                continue;
            }
            let is_read = |at: usize| {
                let near = &picked[at.saturating_sub(1)..parts.len().min(at + 2)];
                // The first part has the name of the record, and the last its closing brace
                at == 0 || at + 2 >= parts.len() || near.contains(&true)
            };
            let read = parts.iter().enumerate();
            let read = read.filter(|(at, _)| is_read(*at));
            stretches.extend(read.map(|(_, part)| part.clone()));
        }
        stretches
    }
}

/// The declarations below the module line, which ends at `header`, and the imports
fn below_head(
    (header, imports): (usize, Vec<Span<usize>>),
    scanned: &ScannedDecls,
    source: &str,
) -> Vec<TopLevel> {
    let mut before = header.max(imports.last().map_or(0, |import| import.end));
    let mut found: Vec<TopLevel> = Vec::new();
    let mut entries = scanned.entries.iter().peekable();
    while let Some(entry) = entries.next() {
        let (code, mut end) = (entry.span.start_byte, entry.span.end_byte);
        let is_annotation = entry.kind == DeclKind::TypeAnnotation;
        let annotation =
            (is_annotation || entry.kind == DeclKind::PortAnnotation).then_some(code..end);
        let mut has_body = !is_annotation;
        if is_annotation {
            let value =
                entries.next_if(|next| next.kind == DeclKind::Value && next.name == entry.name);
            if let Some(value) = value {
                end = value.span.end_byte;
                has_body = true;
            }
        }
        let docs = doc_comments(source.get(before..code).unwrap_or(""));
        // The compiler takes a single doc comment below the module line for the
        // module's, unless an import stands in between
        let is_the_modules =
            header > 0 && found.is_empty() && imports.is_empty() && docs.of_the_file == 1;
        let start = match docs.last {
            Some(at) if !is_the_modules => before + at,
            _ => code,
        };
        let end = with_closing_comments(source, end);
        found.push(TopLevel {
            name: entry.name.clone(),
            is_type: matches!(entry.kind, DeclKind::Type | DeclKind::TypeAlias),
            start,
            code,
            end,
            annotation,
            has_body,
        });
        before = end;
    }
    found
}

/// The declarations of a text by their lines
pub fn declaration_lines(parser: &ElmParser, source: &str) -> Option<Vec<DeclarationLines>> {
    let mut lines = Lines::of(source);
    let described = top_level_of(parser, source)?
        .into_iter()
        .map(|declaration| DeclarationLines {
            signature: declaration
                .annotation
                .as_ref()
                .and_then(|at| source[at.clone()].split_once(':'))
                .map(|(_, signature)| in_one_line(signature)),
            start: lines.position(declaration.start).line,
            code: lines.position(declaration.code).line,
            end: lines.position(declaration.end).line,
            name: declaration.name,
        })
        .collect();
    Some(described)
}

/// What writes a new module with that name. It exposes what was asked for, or
/// else all that it declares.
pub fn write_module(parser: &ElmParser, name: &str, mut wanted: Wanted) -> Result<Written, String> {
    let given = Given::read(parser, &wanted.source)?;
    let code_of = |declaration: &TopLevel| &given.source[declaration.code..];
    let mut exposed = std::mem::take(&mut wanted.expose);
    if exposed.is_empty() {
        exposed.extend(given.declarations.iter().map(|(declaration, _)| {
            let is_custom_type =
                declaration.is_type && !code_of(declaration).starts_with("type alias");
            let constructors = if is_custom_type { "(..)" } else { "" };
            format!("{}{constructors}", declaration.name)
        }));
    }
    if exposed.is_empty() {
        return Err(format!(
            "There is no module {name} yet, and nothing to put into it"
        ));
    }
    let has_port = given
        .declarations
        .iter()
        .any(|(declaration, _)| code_of(declaration).starts_with("port "));
    let kind = if has_port { "port module" } else { "module" };
    let begins = format!("{kind} {name} exposing ({})\n", exposed.join(", "));
    let written = write_declarations(parser, &begins, &wanted)?;
    Ok(Written {
        begins: Some(begins),
        ..written
    })
}

/// The edits that write declarations into a text. An `Err` says why nothing
/// can be written.
pub fn write_declarations(
    parser: &ElmParser,
    text: &str,
    wanted: &Wanted,
) -> Result<Written, String> {
    let given = Given::read(parser, &wanted.source)?;
    let unread = "The file cannot be read as Elm";
    let tree = parser.parse(text).ok_or(unread)?;
    let held = top_level(&tree, text).ok_or(unread)?;

    let mut written = Written::default();
    // What takes the place of each declaration of the file, and what follows it
    let mut instead: BTreeMap<usize, (Span<usize>, String)> = BTreeMap::new();
    let mut behind: BTreeMap<usize, Vec<&str>> = BTreeMap::new();
    let mut first_types: Vec<&str> = Vec::new();
    let mut at_the_end: Vec<&str> = Vec::new();
    let (mut type_above, mut value_above) = above_the_first(&held, wanted)?;
    for (declaration, code) in &given.declarations {
        let name = &declaration.name;
        let above = match declaration.is_type {
            true => &mut type_above,
            false => &mut value_above,
        };
        if let Some(at) = index_of(&held, name) {
            instead.insert(at, given.edit_at(&held, at, text, declaration, code));
            written.replaced.push(name.clone());
            let is_typed = declaration.is_type || declaration.annotation.is_some();
            if held[at].annotation.is_some() && !is_typed {
                written.untyped.push(name.clone());
            }
            *above = Some(at);
            continue;
        }
        if !declaration.has_body {
            return Err(format!(
                "{name} has a type and no body, and the file declares no {name} that could take the type"
            ));
        }
        written.added.push(name.clone());
        match *above {
            Some(at) => behind.entry(at).or_default().push(code),
            None if declaration.is_type && !held.is_empty() => first_types.push(code),
            None => at_the_end.push(code),
        }
    }

    let mut gone: BTreeSet<usize> = BTreeSet::new();
    for name in &wanted.remove {
        let at = index_of(&held, name).ok_or(format!("The file declares no {name}"))?;
        if instead.contains_key(&at) {
            return Err(format!(
                "{name} is both in the new code and in what to remove"
            ));
        }
        gone.insert(at);
        written.removed.push(name.clone());
    }
    let without = spans_without(text, &held, &gone).into_iter();
    let mut edits: Vec<(Span<usize>, String)> = without.map(|span| (span, String::new())).collect();

    for (at, code) in behind {
        let end = held[at].end;
        let (_, new_text) = instead.entry(at).or_insert((end..end, String::new()));
        new_text.push_str(APART);
        new_text.push_str(&code.join(APART));
    }
    edits.extend(instead.into_values());

    let imports = given.imports.iter().chain(&wanted.imports);
    let imports = imports.map(|line| Import::asked_by(parser, line));
    let imports = imports.collect::<Result<Vec<Import>, String>>()?;
    edits.extend(import_edits(&tree, text, imports));
    if !first_types.is_empty() {
        let types = first_types.join(APART);
        edits.push(match end_of_head(&tree, text) {
            0 => (0..0, format!("{types}{APART}")),
            end => (end..end, format!("{APART}{types}")),
        });
    }
    // Of two edits at one place the text of the first comes first, and in a
    // file without a declaration the end is where the imports go as well
    if !at_the_end.is_empty() {
        let last = text.trim_end().len();
        let between = if last == 0 { "" } else { APART };
        edits.push((
            last..text.len(),
            format!("{between}{}\n", at_the_end.join(APART)),
        ));
    }
    edits.extend(exposing_edits(&tree, text, &wanted.expose, &wanted.remove)?);

    written.edits = in_lines(text, edits)?;
    Ok(written)
}

/// The declaration with this name
fn index_of(held: &[TopLevel], name: &str) -> Option<usize> {
    held.iter().position(|other| other.name == name)
}

/// The declarations of the file that the first new type follows and that the
/// first other new code does. What comes after those follows the one of its
/// kind above it in the new code, if the file has that one.
fn above_the_first(
    held: &[TopLevel],
    wanted: &Wanted,
) -> Result<(Option<usize>, Option<usize>), String> {
    if let Some(name) = &wanted.after {
        let after = index_of(held, name).filter(|_| !wanted.remove.contains(name));
        return match after {
            Some(_) => Ok((after, after)),
            None => Err(format!(
                "The file declares no {name}, which the new code should follow"
            )),
        };
    }
    let staying = (0..held.len()).filter(|at| !wanted.remove.contains(&held[*at].name));
    let types = staying.skip_while(|at| !held[*at].is_type);
    Ok((types.take_while(|at| held[*at].is_type).last(), None))
}

/// What to take out of a text for the declarations at the indices `gone` to be
/// gone from it, with the blank lines around them
fn spans_without(text: &str, held: &[TopLevel], gone: &BTreeSet<usize>) -> Vec<Span<usize>> {
    let between = |at: usize| &text[held[at].end..held[at + 1].start];
    // Those at the end of the file, which ends with what is above them then
    let at_the_end = (0..held.len())
        .rev()
        .take_while(|at| {
            gone.contains(at) && (at + 1 == held.len() || between(*at).trim().is_empty())
        })
        .last();
    let mut spans: Vec<Span<usize>> = gone
        .range(..at_the_end.unwrap_or(held.len()))
        .map(|at| {
            let below = between(*at);
            let blank = below.len() - below.trim_start().len();
            held[*at].start..held[*at].end + blank
        })
        .collect();
    if let (Some(first), Some(last)) = (at_the_end, held.last()) {
        spans.push(text[..held[first].start].trim_end().len()..last.end);
    }
    spans
}

/// Two blank lines, which elm-format has between declarations
const APART: &str = "\n\n\n";

/// The new code as the caller gives it
struct Given {
    source: String,
    imports: Vec<String>,
    /// Each declaration, with its text and the comments above it
    declarations: Vec<(TopLevel, String)>,
}

impl Given {
    fn read(parser: &ElmParser, source: &str) -> Result<Self, String> {
        let source = without_margin(source);
        if source.trim().is_empty() {
            return Ok(Given {
                source,
                imports: Vec::new(),
                declarations: Vec::new(),
            });
        }
        let tree = parser
            .parse(&source)
            .ok_or("The new code cannot be read as Elm")?;
        if child_of_kind(tree.root_node(), "module_declaration").is_some() {
            return Err("The new code holds a module line. Give the declarations alone, and the imports they need beside them".to_string());
        }
        let found = top_level(&tree, &source)
            .ok_or("The new code cannot be read as Elm: is a string or a comment left open?")?;
        let (_, imports) = head_of(&tree);
        if found.is_empty() && imports.is_empty() {
            return Err("The new code holds no declaration. Each one starts in the first column, as in `view model =`".to_string());
        }
        let mut before = imports.last().map_or(0, |import| import.end);
        let mut declarations: Vec<(TopLevel, String)> = Vec::new();
        for declaration in found {
            if declarations
                .iter()
                .any(|(other, _)| other.name == declaration.name)
            {
                return Err(format!(
                    "The new code declares {} more than once",
                    declaration.name
                ));
            }
            let code = source[before..declaration.end].trim().to_string();
            before = declaration.end;
            declarations.push((declaration, code));
        }
        Ok(Given {
            imports: imports
                .into_iter()
                .map(|import| source[import].to_string())
                .collect(),
            source,
            declarations,
        })
    }

    /// The edit that puts a declaration in the place of the one that the file
    /// has at this index, with the comments above it that are new there
    fn edit_at(
        &self,
        held: &[TopLevel],
        at: usize,
        text: &str,
        new: &TopLevel,
        code: &str,
    ) -> (Span<usize>, String) {
        let old = &held[at];
        let (span, new_text) = self.in_place_of(old, new);
        let before = at.checked_sub(1).map_or(0, |before| held[before].end);
        let in_the_file = text.get(before..old.start).unwrap_or("");
        let above = self.comments_above(new, code, in_the_file);
        if above.is_empty() {
            return (span, new_text);
        }
        // A doc comment that stays is right above the code
        let kept = &text[old.start..span.start];
        (old.start..span.end, format!("{above}{kept}{new_text}"))
    }

    /// That edit without those comments. A doc comment stays that the new
    /// declaration has nothing in the place of.
    fn in_place_of(&self, old: &TopLevel, new: &TopLevel) -> (Span<usize>, String) {
        let has_a_doc_comment = new.start < new.code;
        let start = if has_a_doc_comment {
            old.start
        } else {
            old.code
        };
        let code = self.source[new.start..new.end].to_string();
        match &old.annotation {
            _ if new.has_body => (start..old.end, code),
            // A type alone, for a value that keeps its body
            Some(held) => (start..held.end, code),
            None => (start..old.code, format!("{code}\n")),
        }
    }

    /// The comments that the new code has above a declaration and the file
    /// does not, by what stands there in the file. `code` is the declaration
    /// with all of them.
    fn comments_above(&self, new: &TopLevel, code: &str, in_the_file: &str) -> String {
        let alone = self.source[new.start..new.end].trim_end();
        let above = code.strip_suffix(alone).unwrap_or("");
        // Those right above it say something else than the heading of a part of the file
        let of_its_own = above.split_inclusive('\n').rev();
        let of_its_own = of_its_own.take_while(|line| !line.trim().is_empty());
        let heading_end = above.len() - of_its_own.map(str::len).sum::<usize>();
        let (heading, of_its_own) = above.split_at(heading_end);
        let is_new = |comment: &&str| !in_the_file.contains(comment.trim());
        [heading, of_its_own].into_iter().filter(is_new).collect()
    }
}

/// Where the module line ends, 0 without one, and where each import stands
fn head_of(tree: &Tree) -> (usize, Vec<Span<usize>>) {
    let root = tree.root_node();
    let mut cursor = root.walk();
    let mut header = 0;
    let mut imports = Vec::new();
    for child in root.children(&mut cursor) {
        match child.kind() {
            "module_declaration" => header = code_bytes(child).end,
            "import_clause" => imports.push(code_bytes(child)),
            _ => {}
        }
    }
    (header, imports)
}

struct DocComments {
    /// Where the doc comment begins that nothing but blanks follow
    last: Option<usize>,
    of_the_file: usize,
}

/// The doc comments in a stretch that holds nothing but blanks and comments
fn doc_comments(gap: &str) -> DocComments {
    let mut found = DocComments {
        last: None,
        of_the_file: 0,
    };
    let mut at = 0;
    while at < gap.len() {
        let rest = &gap[at..];
        if rest.starts_with("{-") {
            found.last = rest.starts_with("{-|").then_some(at);
            found.of_the_file += usize::from(found.last.is_some());
            at = comment_end(gap, at);
        } else if rest.starts_with("--") {
            found.last = None;
            at = line_end(gap, at);
        } else {
            at += rest.chars().next().map_or(1, char::len_utf8);
        }
    }
    found
}

/// Where the block comment ends that opens at a place, or the text where nothing closes it
fn comment_end(text: &str, open: usize) -> usize {
    block_end(text, open).unwrap_or(text.len())
}

/// Where a declaration ends whose code ends at `end`: behind a comment on its
/// last line, and below the comments that are indented as its body is
fn with_closing_comments(source: &str, end: usize) -> usize {
    let mut closed = end;
    if source[end..].trim_start_matches(' ').starts_with("--") {
        closed = line_end(source, end);
    }
    let mut at = closed;
    loop {
        let rest = &source[at..];
        let code = rest.trim_start();
        let begin = at + rest.len() - code.len();
        let is_indented = source[..begin].ends_with([' ', '\t']);
        if !is_indented || begin == at {
            return closed;
        }
        at = if code.starts_with("--") {
            line_end(source, begin)
        } else if code.starts_with("{-") {
            comment_end(source, begin)
        } else {
            return closed;
        };
        closed = at;
    }
}

/// An import as it is written
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Import {
    pub module: String,
    pub alias: Option<String>,
    pub exposing: Exposing,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(super) enum Exposing {
    #[default]
    Nothing,
    All,
    These(Vec<String>),
}

impl Exposing {
    /// What it lists: names, types and operators such as `(|=)`
    pub fn items(&self) -> &[String] {
        match self {
            Exposing::These(items) => items,
            Exposing::Nothing | Exposing::All => &[],
        }
    }

    /// How it stands in an import, with the blank in front of it
    fn written(&self) -> String {
        match self {
            Exposing::Nothing => String::new(),
            Exposing::All => " exposing (..)".to_string(),
            Exposing::These(names) => format!(" exposing ({})", names.join(", ")),
        }
    }
}

impl Import {
    /// The import that somebody asks for, with or without the word `import`
    fn asked_by(parser: &ElmParser, line: &str) -> Result<Self, String> {
        let line = line.trim();
        let line = match line.starts_with("import ") {
            true => line.to_string(),
            false => format!("import {line}"),
        };
        let read = parser.parse(&line);
        let read = read.filter(|read| !read.root_node().has_error());
        let import = read.and_then(|read| {
            let clause = child_of_kind(read.root_node(), "import_clause")?;
            Import::of(clause, &line)
        });
        import.ok_or_else(|| {
            format!("`{line}` does not read as an import, such as `Html.Attributes as Attr exposing (class)`")
        })
    }

    fn of(node: Node, source: &str) -> Option<Self> {
        let text = |node: Node| source[node.byte_range()].to_string();
        let exposing = match child_of_kind(node, "exposing_list") {
            None => Exposing::Nothing,
            Some(list) => {
                let items = listed(list);
                if items.iter().any(|item| item.kind() == "double_dot") {
                    Exposing::All
                } else {
                    Exposing::These(items.into_iter().map(text).collect())
                }
            }
        };
        Some(Import {
            module: child_of_kind(node, "upper_case_qid").map(text)?,
            alias: child_of_kind(node, "as_clause")
                .and_then(|clause| child_of_kind(clause, "upper_case_identifier"))
                .map(text),
            exposing,
        })
    }

    /// Have it expose what another import of the module does
    fn take_in(&mut self, other: Exposing) {
        self.exposing = match (std::mem::take(&mut self.exposing), other) {
            (Exposing::All, _) | (_, Exposing::All) => Exposing::All,
            (Exposing::Nothing, other) | (other, Exposing::Nothing) => other,
            (Exposing::These(mut names), Exposing::These(more)) => {
                for name in more {
                    if names.iter().any(|known| covers(known, &name)) {
                        continue;
                    }
                    // `Color(..)` takes the place of `Color`
                    match names.iter_mut().find(|known| covers(&name, known)) {
                        Some(narrower) => *narrower = name,
                        None => names.push(name),
                    }
                }
                Exposing::These(names)
            }
        };
    }

    /// How it goes behind the word `import`
    pub fn written(&self) -> String {
        let alias = self.alias.as_ref().map(|alias| format!(" as {alias}"));
        let alias = alias.unwrap_or_default();
        format!("{}{alias}{}", self.module, self.exposing.written())
    }
}

/// The imports of a file, each with its node
pub(super) fn imports_in<'t>(tree: &'t Tree, text: &str) -> Vec<(Node<'t>, Import)> {
    let root = tree.root_node();
    let mut cursor = root.walk();
    let clauses = root
        .children(&mut cursor)
        .filter(|child| child.kind() == "import_clause");
    clauses
        .filter_map(|clause| Some((clause, Import::of(clause, text)?)))
        .collect()
}

/// Whether an entry of an exposing list gives all that another one does
pub(super) fn covers(known: &str, name: &str) -> bool {
    known == name || known.strip_suffix("(..)").map(str::trim) == Some(name)
}

/// The items of an exposing list
fn listed(list: Node) -> Vec<Node> {
    let mut cursor = list.walk();
    let items = list
        .children(&mut cursor)
        .filter(|child| child.kind().starts_with("exposed_") || child.kind() == "double_dot")
        .collect();
    items
}

/// The edits that give a file the imports `wanted`. One that the file has
/// already is extended where it exposes less.
pub(super) fn import_edits(
    tree: &Tree,
    text: &str,
    wanted: impl IntoIterator<Item = Import>,
) -> Vec<(Span<usize>, String)> {
    let mut asked: Vec<Import> = Vec::new();
    for import in wanted {
        let known = asked
            .iter_mut()
            .find(|other| other.module == import.module && other.alias == import.alias);
        match known {
            Some(known) => known.take_in(import.exposing),
            None => asked.push(import),
        }
    }

    // One edit for each clause, as two of what is asked for can meet in one
    let clauses = imports_in(tree, text);
    let mut extended: BTreeMap<usize, Import> = BTreeMap::new();
    let mut lines: Vec<String> = Vec::new();
    for import in asked {
        // An import without an alias asks for no more than the module's names, but the
        // code that comes with it may name the module in full
        let fits = |held: &Import| {
            held.module == import.module
                && (held.alias == import.alias
                    || (import.alias.is_none() && import.exposing != Exposing::Nothing))
        };
        match clauses.iter().position(|(_, held)| fits(held)) {
            Some(at) => extended
                .entry(at)
                .or_insert_with(|| clauses[at].1.clone())
                .take_in(import.exposing),
            None => lines.push(format!("import {}", import.written())),
        }
    }
    let extended = extended.into_iter();
    let extended = extended.flat_map(|(at, import)| extension(&clauses[at], &import));
    let mut edits: Vec<(Span<usize>, String)> = extended.collect();
    if !lines.is_empty() {
        let block = lines.join("\n");
        edits.push(match end_of_head(tree, text) {
            0 => (0..0, format!("{block}{APART}")),
            end if clauses.is_empty() => (end..end, format!("\n\n{block}")),
            end => (end..end, format!("\n{block}")),
        });
    }
    edits
}

/// The edits that have an import of a file expose what `import` does, which is
/// all that it exposes and more. None where that is nothing more.
fn extension((clause, held): &(Node, Import), import: &Import) -> Vec<(Span<usize>, String)> {
    if import == held {
        return Vec::new();
    }
    let list = child_of_kind(*clause, "exposing_list");
    match (list, &held.exposing, &import.exposing) {
        (None, ..) => {
            let end = code_bytes(*clause).end;
            vec![(end..end, import.exposing.written())]
        }
        (Some(list), Exposing::These(known), Exposing::These(names)) => {
            let items = listed(list);
            let (wider, new) = names.split_at(known.len());
            let changed = items.iter().zip(known).zip(wider);
            let changed = changed.filter(|((_, known), wider)| known != wider);
            let mut edits: Vec<(Span<usize>, String)> = changed
                .map(|((item, _), wider)| (item.byte_range(), wider.clone()))
                .collect();
            let end = items.last().unwrap_or(&list).end_byte();
            edits.extend(new.iter().map(|name| (end..end, format!(", {name}"))));
            edits
        }
        (Some(list), ..) => vec![(code_bytes(list), "exposing (..)".to_string())],
    }
}

/// Where the last import of a file ends, or else its module line with the
/// module's doc comment. A file with neither has 0.
fn end_of_head(tree: &Tree, text: &str) -> usize {
    let (header, imports) = head_of(tree);
    if let Some(last) = imports.last() {
        return last.end;
    }
    if header == 0 {
        return 0;
    }
    let gap_end = scan_elm_decls(text)
        .and_then(|scanned| scanned.entries.first().map(|first| first.span.start_byte))
        .unwrap_or(text.len());
    let gap = &text[header..gap_end];
    let doc = gap
        .find("{-|")
        .filter(|at| gap[..*at].trim().is_empty())
        .map(|at| comment_end(gap, at));
    header + doc.unwrap_or(0)
}

/// The edits that list names in the exposing list of the module, and take others out
pub(super) fn exposing_edits(
    tree: &Tree,
    text: &str,
    shown: &[String],
    hidden: &[String],
) -> Result<Vec<(Span<usize>, String)>, String> {
    if shown.is_empty() && hidden.is_empty() {
        return Ok(Vec::new());
    }
    let list = child_of_kind(tree.root_node(), "module_declaration")
        .and_then(|header| child_of_kind(header, "exposing_list"));
    let Some(list) = list else {
        return match shown.first() {
            None => Ok(Vec::new()),
            Some(name) => Err(format!(
                "The file has no module line, so {name} cannot be exposed"
            )),
        };
    };
    let items = listed(list);
    if items.iter().any(|item| item.kind() == "double_dot") {
        return Ok(Vec::new());
    }
    let named = |item: &Node| {
        let written = &text[item.byte_range()];
        written.split('(').next().unwrap_or("").trim().to_string()
    };
    let goes = |item: &Node| hidden.contains(&named(item));

    let mut edits: Vec<(Span<usize>, String)> = Vec::new();
    let staying: Vec<&Node> = items.iter().filter(|item| !goes(item)).collect();
    let new: Vec<&str> = shown
        .iter()
        .map(|name| name.trim())
        .filter(|name| {
            !staying
                .iter()
                .any(|item| covers(&text[item.byte_range()], name))
        })
        .collect();
    let Some(last) = staying.last() else {
        // A list has to hold something, so the only names in one stay where nothing takes their place
        if let (Some(first), Some(last), false) = (items.first(), items.last(), new.is_empty()) {
            edits.push((first.start_byte()..last.end_byte(), new.join(", ")));
        }
        return Ok(edits);
    };
    for (index, item) in items.iter().enumerate().filter(|(_, item)| goes(item)) {
        // One takes the comma behind it along, and behind the last that stays the comma before it
        edits.push(match items.get(index + 1) {
            Some(next) if item.start_byte() < last.start_byte() => {
                (item.start_byte()..next.start_byte(), String::new())
            }
            _ => (items[index - 1].end_byte()..item.end_byte(), String::new()),
        });
    }
    for name in new {
        // `Color(..)` takes the place of `Color`
        let narrower = staying
            .iter()
            .find(|item| covers(name, &text[item.byte_range()]));
        edits.push(match narrower {
            Some(item) => (item.byte_range(), name.to_string()),
            None => (last.end_byte()..last.end_byte(), format!(", {name}")),
        });
    }
    Ok(edits)
}

/// Edits by bytes as edits by lines, in the order of the text. Those that touch
/// become one.
pub(super) fn in_lines(
    text: &str,
    mut edits: Vec<(Span<usize>, String)>,
) -> Result<Vec<TextEdit>, String> {
    edits.sort_by_key(|(span, _)| (span.start, span.end));
    let mut joined: Vec<(Span<usize>, String)> = Vec::new();
    for (span, new_text) in edits {
        match joined.last_mut() {
            Some((last, _)) if span.start < last.end => {
                return Err("Two of the changes overlap in the file".to_string())
            }
            Some((last, held)) if span.start == last.end => {
                last.end = span.end;
                held.push_str(&new_text);
            }
            _ => joined.push((span, new_text)),
        }
    }
    let mut lines = Lines::of(text);
    Ok(joined
        .into_iter()
        .map(|(span, new_text)| TextEdit {
            range: Range::new(lines.position(span.start), lines.position(span.end)),
            new_text,
        })
        .collect())
}

/// The lines of a text, for places that are asked for in their order
struct Lines<'a> {
    text: &'a str,
    line: u32,
    start: usize,
}

impl<'a> Lines<'a> {
    fn of(text: &'a str) -> Self {
        Lines {
            text,
            line: 0,
            start: 0,
        }
    }

    /// The line and the column in bytes of a byte of the text
    fn position(&mut self, byte: usize) -> Position {
        if byte < self.start {
            (self.line, self.start) = (0, 0);
        }
        let between = &self.text[self.start..byte];
        self.line += between.matches('\n').count() as u32;
        if let Some(at) = between.rfind('\n') {
            self.start += at + 1;
        }
        Position::new(self.line, (byte - self.start) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::changes::with_edits;

    /// The kind, the place and the shape of all that stands at the top of a tree
    fn top_of(tree: Option<Tree>) -> Vec<(tree_sitter::Range, String)> {
        let tree = tree.unwrap();
        let root = tree.root_node();
        let mut cursor = root.walk();
        let nodes = root.children(&mut cursor);
        nodes.map(|node| (node.range(), node.to_sexp())).collect()
    }

    /// What is read of a text for the declarations that have a name in them
    fn naming(source: &str, name: &str) -> Vec<Span<usize>> {
        let parts = Parts::of(&ElmParser::new(), source);
        parts.wanted(source, |code| code.contains(name))
    }

    #[test]
    fn a_few_declarations_read_as_in_the_whole_text() {
        let source = r#"module Uses exposing (..)

{-| é -}

import Shape exposing (Shape(..))


{-| «é» of a Round
-}
first : Int
first =
    1


other = 2


type alias Held =
    { shape : Shape, name : String }


-- Round and about


third : Shape -> String
third shape =
    case shape of
        Round ->
            "é"

        _ ->
            let
                again =
                    Round
            in
            """
over = Round
lines
""" ++ third again


list =
    [ Square ]


last = \_ -> ( Round, 1 )"#;
        let parser = ElmParser::new();
        for name in ["Round", "Held", "Nowhere"] {
            let stretches = naming(source, name);
            let part = top_of(parser.parse_stretches(source, &stretches));
            let mut whole = top_of(parser.parse(source));
            let all = whole.len();
            whole.retain(|(range, _)| stretches.iter().any(|one| one.contains(&range.start_byte)));
            assert_eq!(part, whole);
            assert!(part.len() < all, "{name}");
        }
        let named = naming(source, "Round");
        let named: Vec<&str> = named[1..].iter().map(|one| &source[one.clone()]).collect();
        assert!(named[0].starts_with("{-| «é» of a Round\n-}\nfirst : Int\n"));
        assert!(named[1].starts_with("third : Shape -> String\n"));
        assert_eq!(named[2..], ["last = \\_ -> ( Round, 1 )"]);

        // What does not read as Elm by its lines is read whole
        let odd = "module Odd exposing (..)\n\n\na = \"open\n\n\nb =\n    Round\n";
        assert_eq!(naming(odd, "Round"), [0..0, 0..odd.len()]);
    }

    #[test]
    fn of_a_long_record_the_wanted_fields_are_read() {
        let field = |n| format!("    , word{n} = \"é, }} {n}\"\n");
        let [some, more] =
            [0..2_000, 2_000..4_000].map(|these| these.map(field).collect::<String>());
        let source = format!(
            "module Words exposing (..)\n\n\nwords : Words\nwords =\n    {{ first = 1\n{some}    , shape =\n        \\shape ->\n            case shape of\n                Round ->\n                    \"\"\"\n    , Round\n\"\"\"\n{more}    }}\n\n\nshort =\n    {{ a = Square\n    , b = Round\n    }}\n"
        );
        let named = naming(&source, "Round");
        let named: Vec<&str> = named[1..].iter().map(|one| &source[one.clone()]).collect();
        assert_eq!(named[0], "words : Words\nwords =\n    { first = 1\n");
        // With the fields beside it
        assert_eq!(named[1], field(1_999));
        assert!(named[2].starts_with("    , shape =\n        \\shape ->\n"));
        assert!(named[2].ends_with("\n    , Round\n\"\"\"\n"));
        assert_eq!(named[3], field(2_000));
        // The last field and the end
        assert_eq!(named[4..6], [&*field(3_999), "    }\n"]);
        // One that is short is read whole
        assert_eq!(
            named[6..],
            ["short =\n    { a = Square\n    , b = Round\n    }\n"]
        );

        let parser = ElmParser::new();
        let tree = parser
            .parse_stretches(&source, &naming(&source, "Round"))
            .unwrap();
        assert!(!tree.root_node().has_error());
        let begins = source.find("case shape of").unwrap();
        let read = tree
            .root_node()
            .descendant_for_byte_range(begins, begins + 4);
        let whole = parser.parse(&source).unwrap();
        let expected = whole
            .root_node()
            .descendant_for_byte_range(begins, begins + 4);
        assert_eq!(read.unwrap().range(), expected.unwrap().range());
    }

    const COLORS: &str = r#"module Colors exposing (Color(..), name, all)

{-| The colors of the app
-}

import Html exposing (Html, div)
import Html.Attributes as Attr


{-| A color
-}
type Color
    = Red
    | Green


-- NAMES


{-| What a color is called
-}
name : Color -> String
name color =
    case color of
        Red ->
            "red"

        Green ->
            "green"
            -- the end


all =
    [ Red, Green ]
"#;

    fn write(text: &str, wanted: Wanted) -> Result<String, String> {
        let written = write_declarations(&ElmParser::new(), text, &wanted)?;
        Ok(with_edits(text, &written.edits))
    }

    fn source(source: &str) -> Wanted {
        Wanted {
            source: source.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn a_declaration_goes_from_its_doc_comment_to_the_comment_that_closes_it() {
        let lines = declaration_lines(&ElmParser::new(), COLORS).unwrap();
        let of = |name: &str| lines.iter().find(|one| one.name == name).unwrap().clone();
        let text: Vec<&str> = COLORS.lines().collect();
        let name = of("name");
        assert_eq!(text[name.start as usize], "{-| What a color is called");
        assert_eq!(text[name.code as usize], "name : Color -> String");
        assert_eq!(text[name.end as usize], "            -- the end");
        assert_eq!(name.signature.as_deref(), Some("Color -> String"));
        assert_eq!(text[of("Color").start as usize], "{-| A color");
        assert_eq!(of("all").start, of("all").code);
        assert_eq!(of("all").signature, None);
    }

    #[test]
    fn a_new_module_exposes_what_it_declares_unless_told_otherwise() {
        let module = |wanted: Wanted| {
            let written = write_module(&ElmParser::new(), "Page.Tint", wanted)?;
            let begins = written.begins.unwrap();
            Ok::<_, String>(with_edits(&begins, &written.edits))
        };
        let code = "type Tint\n    = Light\n\n\ntype alias Shade =\n    Int\n\n\nnames : Dict Int String\nnames =\n    Dict.empty\n";
        let wanted = Wanted {
            imports: vec!["Dict exposing (Dict)".to_string()],
            ..source(code)
        };
        assert_eq!(
            module(wanted).unwrap(),
            format!("module Page.Tint exposing (Tint(..), Shade, names)\n\nimport Dict exposing (Dict)\n\n\n{code}")
        );

        let wanted = Wanted {
            expose: vec!["Tint".to_string()],
            ..source("type Tint\n    = Light\n\n\nport tinted : Int -> Cmd msg\n")
        };
        assert!(module(wanted)
            .unwrap()
            .starts_with("port module Page.Tint exposing (Tint)\n\n\ntype Tint\n"));
        assert!(module(source("")).is_err());
    }

    #[test]
    fn a_new_declaration_takes_the_place_of_the_one_with_its_name() {
        let after = write(COLORS, source("name : Color -> Int\nname color =\n    0\n")).unwrap();
        assert!(after.contains(
            "{-| What a color is called\n-}\nname : Color -> Int\nname color =\n    0\n\n\nall ="
        ));
        assert!(!after.contains("the end") && !after.contains("-> String"));
        assert!(after.contains("-- NAMES\n\n\n{-| What"));
    }

    #[test]
    fn a_declaration_is_as_it_was_given_but_for_a_doc_comment_that_it_lacks() {
        let body = write(COLORS, source("name _ =\n    \"?\"")).unwrap();
        assert!(body.contains("-}\nname _ =\n    \"?\"\n\n\nall ="));
        assert!(!body.contains("name : "));
        let documented = write(COLORS, source("{-| New -}\nname _ =\n    \"?\"")).unwrap();
        assert!(documented.contains("-- NAMES\n\n\n{-| New -}\nname _ =\n    \"?\"\n\n\nall ="));
        let annotated = write(COLORS, source("all : List Color")).unwrap();
        assert!(annotated.contains("\n\n\nall : List Color\nall =\n    [ Red, Green ]\n"));
        let retyped = write(COLORS, source("name : Color -> Int")).unwrap();
        assert!(retyped.contains("-}\nname : Color -> Int\nname color =\n    case"));

        // Who leaves a type out by mistake has to hear of it
        let written = |code| write_declarations(&ElmParser::new(), COLORS, &source(code));
        let untyped = |code| written(code).unwrap().untyped;
        assert_eq!(untyped("name _ =\n    \"?\""), ["name"]);
        for code in [
            "name : Color -> Int\nname _ =\n    0",
            "name : Color -> Int",
            "all =\n    []",
        ] {
            assert!(untyped(code).is_empty(), "{code}");
        }
    }

    #[test]
    fn the_comments_around_a_replaced_declaration_stay_and_come_along() {
        let sizes = "module Sizes exposing (..)

import Html


-- SIZES


{-| How large it is
-}
size : Int -- in pixels
size =
    1


wide =
    2
";
        let with = |code: &str| write(sizes, source(code)).unwrap();
        let twice = "-- Twice as large as before\nsize : Int -- in pixels\nsize =\n    2";
        let expected = sizes.replace("    1\n", "    2\n");
        assert_eq!(
            with(twice),
            expected.replace("{-| How", "-- Twice as large as before\n{-| How")
        );
        // What the file has there already is not written again
        let again = "-- SIZES\n\n\nsize : Int -- in pixels\nsize =\n    2";
        assert_eq!(with(again), expected);
        let both = format!("-- SIZES\n\n\n{twice}\n\n\n-- OTHERS\n\n\nwide =\n    2");
        assert_eq!(
            with(&both),
            expected
                .replace("{-| How", "-- Twice as large as before\n{-| How")
                .replace("wide =", "-- OTHERS\n\n\nwide =")
        );
        assert_eq!(
            with(&with(&both)[sizes.find("-- SIZES").unwrap()..]),
            with(&both)
        );
    }

    #[test]
    fn new_declarations_follow_the_one_before_them_or_go_to_the_end() {
        let one = "size =\n    1";
        let at_the_end = write(COLORS, source(one)).unwrap();
        assert!(at_the_end.ends_with("[ Red, Green ]\n\n\nsize =\n    1\n"));
        let behind = write(
            COLORS,
            Wanted {
                after: Some("Color".to_string()),
                ..source(one)
            },
        )
        .unwrap();
        assert!(behind.contains("    | Green\n\n\nsize =\n    1\n\n\n-- NAMES"));
        let follows = write(
            COLORS,
            source("name _ =\n    \"?\"\n\n\n-- SIZES\n\n\nsize =\n    1\n\n\nwidth =\n    2"),
        )
        .unwrap();
        assert!(follows
            .contains("    \"?\"\n\n\n-- SIZES\n\n\nsize =\n    1\n\n\nwidth =\n    2\n\n\nall ="));
        let empty = write("module Empty exposing (..)\n", source(one)).unwrap();
        assert_eq!(empty, "module Empty exposing (..)\n\n\nsize =\n    1\n");
    }

    #[test]
    fn a_new_type_goes_to_the_first_types_of_the_module() {
        let new = "type Shade\n    = Dark\n\n\nshade =\n    Dark\n\n\ntype alias Pair =\n    ( Color, Shade )";
        let types = "type Shade\n    = Dark\n\n\ntype alias Pair =\n    ( Color, Shade )";
        let below = write(COLORS, source(new)).unwrap();
        assert!(
            below.contains(&format!("    | Green\n\n\n{types}\n\n\n-- NAMES")),
            "{below}"
        );
        assert!(below.ends_with("[ Red, Green ]\n\n\nshade =\n    Dark\n"));
        let behind = Wanted {
            after: Some("name".to_string()),
            ..source(new)
        };
        let behind = write(COLORS, behind).unwrap();
        assert!(behind.contains(&format!("-- the end\n\n\n{new}\n\n\nall =")));

        // Without a type that stays it is above all else, below the imports
        let instead = Wanted {
            remove: vec!["Color".to_string()],
            imports: vec!["Dict".to_string()],
            ..source(new)
        };
        let instead = write(COLORS, instead).unwrap();
        let above = "as Attr\nimport Dict\n\n\n";
        assert!(
            instead.contains(&format!("{above}{types}\n\n\n-- NAMES")),
            "{instead}"
        );
        for (head, rest) in [
            (
                "module Bare exposing (x)\n\n{-| Bare -}\n\n\n",
                "x =\n    1\n",
            ),
            ("module Bare exposing (x)\n\n\n", "-- X\n\n\nx =\n    1\n"),
            ("", "x =\n    1\n"),
        ] {
            let after = write(&format!("{head}{rest}"), source(types)).unwrap();
            assert_eq!(after, format!("{head}{types}\n\n\n{rest}"));
        }

        // A value that comes below a type in the new code goes to the end all the same
        let changed = "type Color\n    = Red\n\n\nred =\n    Red";
        let changed = write(COLORS, source(changed)).unwrap();
        assert!(changed.contains("    = Red\n\n\n-- NAMES"));
        assert!(changed.ends_with("\n\n\nred =\n    Red\n"));
    }

    #[test]
    fn a_removed_declaration_leaves_the_module_and_its_list() {
        let without = |names: &[&str]| {
            write(
                COLORS,
                Wanted {
                    remove: names.iter().map(|name| name.to_string()).collect(),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        let one = without(&["name"]);
        assert!(one.starts_with("module Colors exposing (Color(..), all)\n"));
        assert!(one.contains("    | Green\n\n\n-- NAMES\n\n\nall =\n"));
        let last = without(&["all"]);
        assert!(last.starts_with("module Colors exposing (Color(..), name)\n"));
        assert!(last.ends_with("            -- the end\n"));
        let both = without(&["name", "all"]);
        assert!(
            both.starts_with("module Colors exposing (Color(..))\n"),
            "{both}"
        );
        let first = without(&["Color"]);
        assert!(first.starts_with("module Colors exposing (name, all)\n"));
    }

    #[test]
    fn imports_are_added_once_and_extended() {
        let with = |imports: &[&str]| {
            write(
                COLORS,
                Wanted {
                    imports: imports.iter().map(|line| line.to_string()).collect(),
                    ..Default::default()
                },
            )
        };
        let after = with(&[
            "import Html exposing (Html, text)",
            "Html exposing (span)",
            "Html.Attributes exposing (class)",
            "Dict",
            "Set exposing (Set)",
        ])
        .unwrap();
        assert!(after.contains("import Html exposing (Html, div, text, span)\nimport Html.Attributes as Attr exposing (class)\nimport Dict\nimport Set exposing (Set)\n\n\n"), "{after}");
        assert!(with(&["Html exposing (..)"])
            .unwrap()
            .contains("import Html exposing (..)\n"));
        assert_eq!(with(&["Html", "Html.Attributes as Attr"]).unwrap(), COLORS);
        assert!(with(&["Html.Attributes"])
            .unwrap()
            .contains("import Html.Attributes as Attr\nimport Html.Attributes\n"));
        assert!(with(&["html stuff"]).is_err());

        // `Color(..)` takes the place of `Color`, in the list and among what is asked for
        let opened = write(
            "module A exposing (x)\n\nimport Colors exposing (Color, Shade, name)\n\n\nx =\n    1\n",
            Wanted {
                imports: ["Colors exposing (Shade(..), size, Tint)", "Colors exposing (Color, Color(..), Tint(..))"]
                    .map(str::to_string)
                    .to_vec(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            opened
                .contains("import Colors exposing (Color(..), Shade(..), name, size, Tint(..))\n"),
            "{opened}"
        );

        let bare = write(
            "module Bare exposing (x)\n\n{-| Bare -}\n\n\nx =\n    1\n",
            Wanted {
                imports: vec!["Dict".to_string()],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            bare,
            "module Bare exposing (x)\n\n{-| Bare -}\n\nimport Dict\n\n\nx =\n    1\n"
        );
    }

    #[test]
    fn imports_in_the_new_code_go_to_the_imports() {
        let after = write(
            COLORS,
            source("import Dict exposing (Dict)\n\n\nindex : Dict Int Color\nindex =\n    Dict.empty\n"),
        )
        .unwrap();
        assert!(after.contains("import Html.Attributes as Attr\nimport Dict exposing (Dict)\n"));
        assert!(after.ends_with("\n\n\nindex : Dict Int Color\nindex =\n    Dict.empty\n"));
    }

    #[test]
    fn the_imports_of_a_file_without_a_line_end_stand_above_its_first_declaration() {
        let text = "module Main exposing (..)";
        let wanted = Wanted {
            source: "a =\n    Dict.empty".to_string(),
            imports: vec!["Dict".to_string()],
            ..Wanted::default()
        };
        let written = write_declarations(&ElmParser::new(), text, &wanted).unwrap();
        assert_eq!(
            with_edits(text, &written.edits),
            format!("{text}\n\nimport Dict\n\n\na =\n    Dict.empty\n")
        );
    }

    #[test]
    fn names_are_exposed_once() {
        let with = |names: &[&str]| {
            let after = write(
                COLORS,
                Wanted {
                    expose: names.iter().map(|name| name.to_string()).collect(),
                    ..Default::default()
                },
            )
            .unwrap();
            after.lines().next().unwrap().to_string()
        };
        assert_eq!(
            with(&["name", "size", "Color"]),
            "module Colors exposing (Color(..), name, all, size)"
        );
        let opened = write(
            "module A exposing (Color)\n\n\ntype Color\n    = Red\n",
            Wanted {
                expose: vec!["Color(..)".to_string()],
                ..Default::default()
            },
        )
        .unwrap();
        assert!(opened.starts_with("module A exposing (Color(..))\n"));
    }

    #[test]
    fn what_cannot_be_written_says_why() {
        let refused = |wanted: Wanted| write(COLORS, wanted).unwrap_err();
        assert!(refused(source("module A exposing (..)\n\nx = 1")).contains("module line"));
        assert!(refused(source("x = 1\n\n\nx = 2")).contains("more than once"));
        assert!(refused(source("size : Int")).contains("no body"));
        assert!(refused(source("-- nothing")).contains("no declaration"));
        assert!(refused(Wanted {
            remove: vec!["size".to_string()],
            ..Default::default()
        })
        .contains("declares no size"));
    }

    #[test]
    fn code_with_a_margin_and_code_that_does_not_parse_are_placed_all_the_same() {
        let indented = write(COLORS, source("    size =\n        1\n")).unwrap();
        assert!(indented.ends_with("\n\n\nsize =\n    1\n"));
        let broken = write(COLORS, source("name color =\n    case color of (")).unwrap();
        assert!(broken.contains("name color =\n    case color of (\n\n\nall ="));
        // A file whose own code does not parse can be mended by its declarations
        let mended = write(&broken, source("name _ =\n    \"?\"")).unwrap();
        assert!(mended.contains("-}\nname _ =\n    \"?\"\n\n\nall ="));
    }
}
