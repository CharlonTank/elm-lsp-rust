//! Which lines of a file a top-level declaration takes up, for the move that carries
//! them to another file: with its type signature, the doc comment above it and the
//! comments that close its body.
//!
//! The index gives the place of each declaration, from its type signature to its last
//! token, which it reads from the syntax tree. A blank line inside a body ends nothing
//! there, and neither does a comment in the first column, while the declaration that
//! follows, its doc comment and a comment between sections are no part of it.

use lsp_types::{Position, Range};
use std::ops::RangeInclusive;
use std::path::Path;

use crate::symbol::ElmSymbol;
use crate::failure::{refused, Outcome};
use crate::text::code::is_blank;
use crate::text::head::{depth_behind, doc_comments_in, without_comments, Head, Places};

/// What the index knows of the declarations of a file
pub(super) struct Declared<'t> {
    file: &'t Path,
    lines: Vec<&'t str>,
    /// Those of the top level, in their order
    symbols: Vec<ElmSymbol>,
    /// The stretches that the parser could not read
    unread: Vec<Range>,
    /// The number of the line below the head of the file, and of the one on which the
    /// doc comment of its first declaration opens
    below_head: usize,
    first_doc: Option<usize>,
}

/// How an answer names some lines. An agent counts them from 1 when it reads a file.
fn told(low: u32, high: u32) -> String {
    match low == high {
        true => format!("line {}", low + 1),
        false => format!("lines {} to {}", low + 1, high + 1),
    }
}

impl<'t> Declared<'t> {
    pub(super) fn of(
        file: &'t Path,
        text: &'t str,
        mut symbols: Vec<ElmSymbol>,
        unread: Vec<Range>,
    ) -> Self {
        // A binding of a let is a function for the index too
        symbols.retain(|symbol| symbol.range.start.character == 0);
        let head = Head::of(text);
        let first_doc = Places::in_head(&head).first_doc;
        Self {
            file,
            lines: text.split('\n').collect(),
            symbols,
            unread,
            below_head: head.to,
            first_doc: first_doc.map(|doc| *doc.start()),
        }
    }

    /// How many lines the file has
    pub(super) fn length(&self) -> usize {
        self.lines.len()
    }

    /// The declaration on a line, which can be any from the type signature of a function
    /// to the end of its body. `expected` is the name that the caller goes by, for what
    /// a refusal says.
    pub(super) fn at(&self, line: u32, expected: &str) -> Outcome<&ElmSymbol> {
        // In lines that the parser could not read, the symbols lack a declaration, or
        // give its lines to another one. A bracket that is left open can leave a whole
        // file without a symbol.
        let has_line = |range: &Range| range.start.line <= line && line <= range.end.line;
        let unread = self.unread.iter();
        let mut around = unread.filter(|range| self.symbols.is_empty() || has_line(range));
        if let Some(first) = around.next() {
            let last = around.next_back().unwrap_or(first);
            return refused(self.cannot_read(expected, first.start.line, last.end.line));
        }
        if let Some(found) = self.symbols.iter().find(|symbol| has_line(&symbol.range)) {
            return Ok(found);
        }
        // A function whose type signature stands below its definition begins below where
        // it ends, so none of its lines is found
        let is_upside_down = |symbol: &&ElmSymbol| {
            symbol.name == expected && symbol.range.end.line < symbol.range.start.line
        };
        refused(match self.symbols.iter().find(is_upside_down) {
            Some(symbol) => self.is_signed_below(expected, symbol.range.start.line),
            None => format!(
                "No declaration found at line {}. Expected: {expected}",
                line + 1
            ),
        })
    }

    pub(super) fn named(&self, name: &str) -> Outcome<&ElmSymbol> {
        if let Some(found) = self.symbols.iter().find(|symbol| symbol.name == name) {
            return Ok(found);
        }
        refused(match (self.unread.first(), self.unread.last()) {
            (Some(first), Some(last)) => self.cannot_read(name, first.start.line, last.end.line),
            _ => format!(
                "No declaration \"{name}\" at the top level of {}. No file was changed",
                self.file.display()
            ),
        })
    }

    /// Whether the file has nothing at its top level but the declarations of these names
    pub(super) fn has_only(&self, names: &[String]) -> bool {
        let mut symbols = self.symbols.iter();
        self.unread.is_empty() && symbols.all(|symbol| names.contains(&symbol.name))
    }

    /// The lines of one of the declarations. A refusal where the index cannot tell where
    /// it begins and ends.
    pub(super) fn lines_of(&self, declaration: &ElmSymbol) -> Outcome<RangeInclusive<usize>> {
        let name = &declaration.name;
        let Range { start, end } = declaration.range;
        if end.line < start.line {
            return refused(self.is_signed_below(name, start.line));
        }
        // The index puts a function together from its type signature and its definition by
        // their name, wherever in the file the two stand. Where the signature stands apart
        // from the definition, or the file defines the name twice, the function reaches over
        // the declarations in between. No file that compiles has two that share a line.
        let others = || {
            let symbols = self.symbols.iter();
            symbols.filter(|symbol| !std::ptr::eq(*symbol, declaration))
        };
        let shares = |other: &&ElmSymbol| {
            other.range.start.line <= end.line && start.line <= other.range.end.line
        };
        if let Some(other) = others().find(shares) {
            return refused(self.shares_lines(name, other));
        }
        // Where the declaration above it ends. The comments of this one stand between the two.
        let ends = others().map(|other| other.range.end);
        let before = ends.filter(|end| end.line < start.line).max();
        let first = start.line as usize;
        self.check_placed(name, first, end, before)?;
        Ok(self.with_doc_comment(first, before)..=self.with_closing_comments(end))
    }

    /// What stands on a line behind a place on it
    fn behind(&self, place: Position) -> &'t str {
        let line = self.lines.get(place.line as usize);
        let behind = line.and_then(|line| line.get(place.character as usize..));
        behind.unwrap_or_default()
    }

    /// The line on which the doc comment of the declaration at line `first` opens, or
    /// `first` where it has none. It is the last doc comment above the declaration, with
    /// nothing but blank lines and other comments in between. `before` is where the
    /// declaration before it ends. Without one this is the first of its file, whose doc
    /// comment has to be told from the module's.
    fn with_doc_comment(&self, first: usize, before: Option<Position>) -> usize {
        let doc = match before {
            Some(before) => {
                let depth = depth_behind(self.behind(before), 0);
                let below = before.line as usize + 1;
                let docs = doc_comments_in(&self.lines, below..first, depth);
                docs.last().map(|doc| *doc.start())
            }
            None => self.first_doc.filter(|_| self.below_head == first),
        };
        doc.unwrap_or(first)
    }

    /// The last line of a declaration with the comments that close it, where its last
    /// token ends at `last`. Nothing but a comment can stand behind that in a file that
    /// compiles. A branch that is commented out below, or a note, is indented like the body
    /// and belongs to it. A block comment is taken whole, whatever column its later lines
    /// start in, and it can open behind the last token on that token's line. A comment that
    /// opens in the first column belongs to what follows.
    fn with_closing_comments(&self, last: Position) -> usize {
        let mut end = last.line as usize;
        let mut depth = depth_behind(self.behind(last), 0);
        for (at, line) in self.lines.iter().enumerate().skip(end + 1) {
            if depth == 0 && is_blank(line) {
                continue;
            }
            if depth == 0 && !line.starts_with(char::is_whitespace) {
                break;
            }
            depth = depth_behind(line, depth);
            end = at;
        }
        end
    }

    /// Stop the move of a declaration that the index cannot place. The parser does not know
    /// every layout that the compiler accepts, and it reads on through a file that does not
    /// compile. Around what it could not read, a declaration can run on into the next ones,
    /// lose its type signature and its doc comment to the one above, or be missing from the
    /// symbols, and a move by them would take the wrong lines. An unread stretch counts from
    /// the declaration before this one down to its end. That declaration can be the stretch
    /// itself, which then ends where the parser gave up. For the first declaration of a file
    /// everything above it counts, since its doc comment is told from the module's by those
    /// lines. Between the two nothing but comments can stand, so anything else is a
    /// declaration that the symbols lack, and so is one above the first of them.
    fn check_placed(
        &self,
        name: &str,
        first: usize,
        last: Position,
        before: Option<Position>,
    ) -> Outcome<()> {
        let from = before.unwrap_or_default();
        let unread = self.unread.iter();
        let unread = unread.filter(|range| range.end >= from && range.start <= last);
        let reached: Vec<u32> = unread
            .flat_map(|range| [range.start.line, range.end.line])
            .collect();
        let unlisted: Vec<u32> = match before {
            Some(before) => {
                let below = before.line as usize + 1;
                let rest = self.lines[below.min(first)..first].iter().copied();
                let above: Vec<&str> = std::iter::once(self.behind(before)).chain(rest).collect();
                let code = without_comments(&above.join("\n"));
                let code = (before.line..).zip(code.split('\n'));
                let written = code.filter(|(_, line)| !is_blank(line));
                written.map(|(at, _)| at).collect()
            }
            None if self.below_head == first => Vec::new(),
            None => vec![self.below_head.min(first) as u32],
        };
        let all = || reached.iter().chain(&unlisted).copied();
        match (all().min(), all().max()) {
            (Some(low), Some(high)) if reached.is_empty() => {
                refused(self.finds_nothing(name, low, high))
            }
            (Some(low), Some(high)) => refused(self.cannot_read(name, low, high)),
            _ => Ok(()),
        }
    }

    /// What a move answers where the parser could not read some lines of the file, which
    /// holds the declaration
    fn cannot_read(&self, name: &str, low: u32, high: u32) -> String {
        format!(
            "Cannot move \"{name}\": the parser could not read {} of {}, so it cannot tell where that begins and ends. \
             No file was changed. Run diagnostics on the file. Where it compiles, those lines are laid out in a way that the parser does not know, and format rewrites them",
            told(low, high),
            self.file.display()
        )
    }

    /// What a move answers where lines above a declaration hold what the parser read and
    /// the symbols lack: a type signature that has no definition, in a file that is being
    /// edited, or what only a module of the core library declares, an operator or its
    /// effects. No layout is to blame there, and elm-format changes nothing about it.
    fn finds_nothing(&self, name: &str, low: u32, high: u32) -> String {
        format!(
            "Cannot move \"{name}\": the parser finds no declaration in {} of {}, above it, so it cannot tell where that begins. \
             No file was changed. Run diagnostics on the file. Where it compiles, those lines declare what only the core library can, an operator for one",
            told(low, high),
            self.file.display()
        )
    }

    /// What a move answers where the lines of a declaration hold another one
    fn shares_lines(&self, name: &str, other: &ElmSymbol) -> String {
        format!(
            "Cannot move \"{name}\": it shares lines of {} with \"{}\", which the parser reads as {}. \
             A type signature there stands apart from its definition, or a name is defined twice, so it cannot tell where \"{name}\" begins and ends. \
             No file was changed. Run diagnostics on the file",
            self.file.display(),
            other.name,
            told(other.range.start.line, other.range.end.line)
        )
    }

    /// What a move answers where the type signature of a function stands below its
    /// definition, at line `signature`. The index begins the function there and ends it
    /// with the definition, above where it begins, so no line of the file lies in between.
    fn is_signed_below(&self, name: &str, signature: u32) -> String {
        format!(
            "Cannot move \"{name}\": its type signature stands below its definition, at line {} of {}, \
             so the index cannot tell where it begins and ends. No file was changed. Run diagnostics on the file",
            signature + 1,
            self.file.display()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::ElmParser;

    /// What `run` says of the declarations of a text
    fn with_declared<T>(text: &str, run: impl FnOnce(&Declared) -> T) -> T {
        let parser = ElmParser::new();
        let tree = parser.parse(text).unwrap();
        let symbols = parser.extract_symbols(&tree, text);
        let unread = parser.unread_ranges(&tree);
        run(&Declared::of(Path::new("/A.elm"), text, symbols, unread))
    }

    /// The text of a declaration that is moved, or why it is not
    fn taken(text: &str, name: &str) -> Result<String, String> {
        with_declared(text, |declared| {
            let lines = declared
                .named(name)
                .and_then(|found| declared.lines_of(found));
            let lines = lines.map_err(|failure| failure.to_string())?;
            let text: Vec<&str> = text.split('\n').collect();
            Ok(text[lines].join("\n"))
        })
    }

    #[test]
    fn a_declaration_has_its_doc_comment_and_the_comments_that_close_it() {
        let text = "module A exposing (..)\n\n{-| The module\n-}\n\n\n{-| One\n-}\none : Int\none =\n    1\n\n    -- two\n{- in\nbetween -}\n\n\n-- Title\n\n\n{-| Two -}\n-- a note\ntwo =\n    let\n        x =\n            1\n    in\n\n    x {- to\nthe end -}\n\n\nthree =\n    3\n";
        assert_eq!(
            taken(text, "one"),
            Ok("{-| One\n-}\none : Int\none =\n    1\n\n    -- two".to_string())
        );
        assert_eq!(
            taken(text, "two"),
            Ok("{-| Two -}\n-- a note\ntwo =\n    let\n        x =\n            1\n    in\n\n    x {- to\nthe end -}".to_string())
        );
        assert_eq!(taken(text, "three"), Ok("three =\n    3".to_string()));
        assert_eq!(
            taken(text, "x"),
            Err("No declaration \"x\" at the top level of /A.elm. No file was changed".to_string())
        );
        with_declared(text, |declared| {
            assert_eq!(declared.at(8, "one").unwrap().name, "one");
            assert_eq!(declared.at(24, "x").unwrap().name, "two");
            let nothing = declared.at(17, "title").map(|_| ()).unwrap_err();
            assert_eq!(
                nothing.to_string(),
                "No declaration found at line 18. Expected: title"
            );
            let names = |names: &[&str]| -> Vec<String> {
                names.iter().map(|name| name.to_string()).collect()
            };
            assert!(declared.has_only(&names(&["one", "two", "three"])));
            assert!(!declared.has_only(&names(&["one", "two"])));
        });
    }

    #[test]
    fn a_declaration_that_cannot_be_placed_is_refused() {
        let apart = "module A exposing (..)\n\n\none : Int\n\n\ntwo =\n    2\n\n\none =\n    1\n";
        let reason = taken(apart, "one").unwrap_err();
        assert!(
            reason.starts_with("Cannot move \"one\": it shares lines of /A.elm with \"two\", which the parser reads as lines 7 to 8."),
            "{reason}"
        );
        let below = "module A exposing (..)\n\n\none =\n    1\n\n\none : Int\n";
        let reason = taken(below, "one").unwrap_err();
        assert!(
            reason.contains("its type signature stands below its definition, at line 8 of /A.elm"),
            "{reason}"
        );
        with_declared(below, |declared| {
            let reason = declared.at(3, "one").map(|_| ()).unwrap_err().to_string();
            assert!(reason.contains("stands below its definition"), "{reason}");
        });
        let lonely =
            "module A exposing (..)\n\n\none =\n    1\n\n\ntwo : Int\n\n\nthree =\n    3\n";
        let reason = taken(lonely, "three").unwrap_err();
        assert!(
            reason.contains("finds no declaration in line 8 of /A.elm, above it"),
            "{reason}"
        );
        let open = "module A exposing (..)\n\n\none =\n    [ 1\n\n\ntwo =\n    2\n";
        let reason = taken(open, "two").unwrap_err();
        assert!(
            reason.contains("the parser could not read"),
            "{reason}"
        );
    }
}
