//! Fast single-pass Elm header, import, and top-level symbol scanner.
//!
//! Workspace indexing only needs each file's module declaration, imports,
//! exposing list, and top-level symbols. Scanning those directly avoids
//! building and retaining a full tree-sitter syntax tree for every file at
//! startup. Anything unusual returns `None` so the caller can fall back to
//! tree-sitter on that single file.

use lsp_types::{Position, Range};
use std::collections::HashMap;
use std::ops::Range as Span;

use crate::symbol::{ElmSymbol, SymbolKind, VariantInfo};
use crate::workspace::{ExposingInfo, ImportInfo};

/// Indexed metadata extracted from one Elm source file without building an AST.
pub struct ScannedFile {
    pub module_name: Option<String>,
    pub imports: Vec<ImportInfo>,
    pub exposing: ExposingInfo,
    pub symbols: Vec<ElmSymbol>,
}

/// Exposing clause including exposed operators, for `field_inference`.
pub enum HeaderExposing {
    All,
    Some {
        values: Vec<String>,
        types: Vec<(String, bool)>,
        operators: Vec<String>,
    },
}

/// One `import` clause with full exposing information including operators.
pub struct HeaderImport {
    pub module: String,
    pub alias: Option<String>,
    pub exposing: HeaderExposing,
}

/// Byte span and starting line of one column-0 top-level Elm declaration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeclSpan {
    pub start_byte: usize,
    pub end_byte: usize,
    pub start_line: u32,
    pub start_col: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeclKind {
    TypeAlias,
    Type,
    TypeAnnotation,
    PortAnnotation,
    Value,
}

#[derive(Clone, Debug)]
pub struct DeclEntry {
    pub kind: DeclKind,
    pub name: String,
    pub span: DeclSpan,
}

#[derive(Clone, Debug)]
pub struct InfixDecl {
    pub op: String,
    pub value: String,
    pub precedence: u32,
    pub right: bool,
}

/// The top-level declarations of one Elm file (`entries`: in text order, each span non-empty
/// and ending before the next starts), variants, record aliases and operators, without tree-sitter.
#[derive(Clone, Debug, Default)]
pub struct ScannedDecls {
    pub entries: Vec<DeclEntry>,
    pub variants: Vec<(String, String)>,
    pub operators: Vec<InfixDecl>,
    pub record_aliases: Vec<String>,
}

/// Module header and import block extracted from the top of an Elm file
/// without parsing the rest of the file.
pub struct ScannedHeader {
    pub module_name: String,
    pub exposing: HeaderExposing,
    pub imports: Vec<HeaderImport>,
}

/// Cursor over UTF-8 Elm source that tracks `(line, byte_col)` positions
/// matching tree-sitter's `Point { row, column }` (0-indexed lines, byte
/// column offsets within the line).
struct Scanner<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: u32,
    line_start: usize,
}

#[derive(Clone, Copy)]
struct Mark {
    pos: usize,
    line: u32,
    line_start: usize,
}

enum ExposingItem<'a> {
    Op(&'a str),
    Type(&'a str, bool),
    Value(&'a str),
}

impl<'a> Scanner<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            line: 0,
            line_start: 0,
        }
    }

    #[inline]
    fn mark(&self) -> Mark {
        Mark {
            pos: self.pos,
            line: self.line,
            line_start: self.line_start,
        }
    }

    #[inline]
    fn restore(&mut self, mark: Mark) {
        self.pos = mark.pos;
        self.line = mark.line;
        self.line_start = mark.line_start;
    }

    #[inline]
    fn position(&self) -> Position {
        Position::new(self.line, (self.pos - self.line_start) as u32)
    }

    #[inline]
    fn col(&self) -> usize {
        self.pos - self.line_start
    }

    #[inline]
    fn eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    #[inline]
    fn starts_with(&self, s: &str) -> bool {
        self.bytes[self.pos..].starts_with(s.as_bytes())
    }

    #[inline]
    fn advance_byte(&mut self) {
        if self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            if b == b'\n' {
                self.line += 1;
                self.line_start = self.pos;
            }
        }
    }

    fn advance_n(&mut self, n: usize) {
        for _ in 0..n {
            self.advance_byte();
        }
    }

    /// Skip whitespace and Elm comments (`-- ...` and nested `{- ... -}`).
    /// Returns `false` on an unterminated block comment.
    fn skip_ws_and_comments(&mut self) -> bool {
        loop {
            while let Some(b) = self.peek() {
                if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                    self.advance_byte();
                } else {
                    break;
                }
            }
            match self.step_comment(false) {
                Some(true) => {}
                Some(false) => return true,
                None => return false,
            }
        }
    }

    /// Consume a `--` line comment (up to, not including, `\n`) or a nested
    /// `{- ... -}` block comment if the cursor starts on one.
    /// When `top_level_block` is true, a column-0 block comment followed by
    /// non-comment code on the same line returns `None` so callers fall back
    /// to tree-sitter.
    #[inline]
    fn step_comment(&mut self, top_level_block: bool) -> Option<bool> {
        match self.peek() {
            Some(b'-') if self.starts_with("--") => {
                while let Some(b) = self.peek() {
                    if b == b'\n' {
                        break;
                    }
                    self.advance_byte();
                }
                Some(true)
            }
            Some(b'{') if self.starts_with("{-") => {
                let ok = if top_level_block {
                    self.skip_block_comment_top_level()
                } else {
                    self.skip_block_comment()
                };
                ok.then_some(true)
            }
            _ => Some(false),
        }
    }

    /// Consume a string, char, or `[glsl| ... |]` literal if the cursor starts
    /// on one. Returns `None` on an unclosed or malformed literal.
    #[inline]
    fn step_literal(&mut self) -> Option<LiteralStep> {
        match self.peek() {
            Some(b'"') => self.skip_string().then_some(LiteralStep::String),
            Some(b'\'') => self.skip_char().then_some(LiteralStep::Other),
            Some(b'[') if self.starts_with("[glsl|") => {
                self.skip_glsl().then_some(LiteralStep::Other)
            }
            _ => Some(LiteralStep::None),
        }
    }

    /// Skip a nested `{- ... -}` block comment. Assumes `self.starts_with("{-")`.
    fn skip_block_comment(&mut self) -> bool {
        self.advance_n(2);
        let mut depth = 1usize;
        while !self.eof() {
            if self.starts_with("{-") {
                depth += 1;
                self.advance_n(2);
            } else if self.starts_with("-}") {
                depth -= 1;
                self.advance_n(2);
                if depth == 0 {
                    return true;
                }
            } else {
                self.advance_byte();
            }
        }
        false
    }

    /// Skip a block comment inside top-level skipping. If the comment started at
    /// column 0 and non-whitespace, non-comment tokens follow on the same line
    /// (e.g. `{- x -} f = 1`), return `false` so callers fall back to tree-sitter.
    fn skip_block_comment_top_level(&mut self) -> bool {
        let at_col0 = self.col() == 0;
        if !self.skip_block_comment() {
            return false;
        }
        if at_col0 {
            let mark = self.mark();
            while let Some(b) = self.peek() {
                match b {
                    b' ' | b'\t' | b'\r' => self.advance_byte(),
                    b'\n' => break,
                    b'-' if self.starts_with("--") => break,
                    b'{' if self.starts_with("{-") => {
                        if !self.skip_block_comment() {
                            return false;
                        }
                    }
                    _ => return false,
                }
            }
            self.restore(mark);
        }
        true
    }

    /// Skip a `[glsl| ... |]` shader literal. Assumes `self.starts_with("[glsl|")`.
    fn skip_glsl(&mut self) -> bool {
        self.advance_n(6);
        while !self.eof() {
            if self.starts_with("|]") {
                self.advance_n(2);
                return true;
            }
            self.advance_byte();
        }
        false
    }

    /// True when the cursor sits on a single `:` (not `::`).
    #[inline]
    fn at_single_colon(&self) -> bool {
        self.peek() == Some(b':') && self.bytes.get(self.pos + 1) != Some(&b':')
    }

    /// Skip a `"..."` or `"""..."""` string literal. Assumes `self.peek() == Some(b'"')`.
    fn skip_string(&mut self) -> bool {
        if self.starts_with("\"\"\"") {
            self.advance_n(3);
            while !self.eof() {
                if self.peek() == Some(b'\\') {
                    self.advance_byte();
                    self.advance_byte();
                } else if self.starts_with("\"\"\"") {
                    self.advance_n(3);
                    return true;
                } else {
                    self.advance_byte();
                }
            }
            false
        } else {
            self.advance_byte();
            while !self.eof() {
                match self.peek() {
                    Some(b'\\') => {
                        self.advance_byte();
                        if matches!(self.peek(), None | Some(b'\n')) {
                            return false;
                        }
                        self.advance_byte();
                    }
                    Some(b'"') => {
                        self.advance_byte();
                        return true;
                    }
                    Some(b'\n') => return false,
                    _ => self.advance_byte(),
                }
            }
            false
        }
    }

    /// Skip a `'...'` char literal. Assumes `self.peek() == Some(b'\'')`.
    fn skip_char(&mut self) -> bool {
        self.advance_byte();
        while !self.eof() {
            match self.peek() {
                Some(b'\\') => {
                    self.advance_byte();
                    if matches!(self.peek(), None | Some(b'\n')) {
                        return false;
                    }
                    self.advance_byte();
                }
                Some(b'\'') => {
                    self.advance_byte();
                    return true;
                }
                Some(b'\n') => return false,
                _ => self.advance_byte(),
            }
        }
        false
    }

    /// Read an identifier (ASCII or Unicode letters, digits, `_`), returning `(text, range)`.
    fn read_ident(&mut self) -> Option<(&'a str, Range)> {
        let start_pos = self.pos;
        let start = self.position();
        let mut chars = self.src[self.pos..].char_indices();
        let (_, first) = chars.next()?;
        if !is_ident_start(first) {
            return None;
        }
        let mut end = first.len_utf8();
        for (idx, ch) in chars {
            if is_ident_continue(ch) {
                end = idx + ch.len_utf8();
            } else {
                break;
            }
        }
        self.pos += end;
        let end_pt = self.position();
        Some((&self.src[start_pos..self.pos], Range::new(start, end_pt)))
    }

    /// Read a dotted uppercase module name like `Foo.Bar.Baz`.
    fn read_upper_qid(&mut self) -> Option<&'a str> {
        let start = self.pos;
        let (first, _) = self.read_ident()?;
        if !starts_upper(first) {
            self.pos = start;
            return None;
        }
        loop {
            let saved = self.mark();
            if self.peek() == Some(b'.') {
                self.advance_byte();
                if let Some((seg, _)) = self.read_ident() {
                    if starts_upper(seg) {
                        continue;
                    }
                }
            }
            self.restore(saved);
            break;
        }
        Some(&self.src[start..self.pos])
    }

    /// Consume a keyword if it matches as a whole word.
    fn eat_keyword(&mut self, kw: &str) -> bool {
        if !self.starts_with(kw) {
            return false;
        }
        let after = self.pos + kw.len();
        if let Some(ch) = self.src[after..].chars().next() {
            if is_ident_continue(ch) {
                return false;
            }
        }
        self.pos = after;
        true
    }

    /// Parse `exposing (...)`, passing each item to `on_item`.
    /// Returns `Some(true)` for `exposing (..)`, `Some(false)` for explicit/absent.
    fn parse_exposing_items(&mut self, mut on_item: impl FnMut(ExposingItem<'_>)) -> Option<bool> {
        let saved = self.mark();
        if !self.skip_ws_and_comments() || !self.eat_keyword("exposing") {
            self.restore(saved);
            return Some(false);
        }
        if !self.skip_ws_and_comments() || self.peek() != Some(b'(') {
            return None;
        }
        self.advance_byte();
        loop {
            if !self.skip_ws_and_comments() {
                return None;
            }
            match self.peek()? {
                b')' => {
                    self.advance_byte();
                    return Some(false);
                }
                b',' => self.advance_byte(),
                b'.' if self.starts_with("..") => {
                    self.advance_n(2);
                    if !self.skip_ws_and_comments() || self.peek() != Some(b')') {
                        return None;
                    }
                    self.advance_byte();
                    return Some(true);
                }
                b'(' => {
                    self.advance_byte();
                    let op_start = self.pos;
                    while let Some(b) = self.peek() {
                        if b == b')' {
                            break;
                        }
                        self.advance_byte();
                    }
                    let op = self.src[op_start..self.pos].trim();
                    if self.peek() != Some(b')') {
                        return None;
                    }
                    self.advance_byte();
                    if !op.is_empty() {
                        on_item(ExposingItem::Op(op));
                    }
                }
                _ => {
                    let (name, _) = self.read_ident()?;
                    if starts_upper(name) {
                        let mut with_variants = false;
                        let before_parens = self.mark();
                        if self.skip_ws_and_comments() && self.peek() == Some(b'(') {
                            self.advance_byte();
                            if self.skip_ws_and_comments() && self.starts_with("..") {
                                self.advance_n(2);
                                if self.skip_ws_and_comments() && self.peek() == Some(b')') {
                                    self.advance_byte();
                                    with_variants = true;
                                } else {
                                    return None;
                                }
                            } else {
                                return None;
                            }
                        } else {
                            self.restore(before_parens);
                        }
                        on_item(ExposingItem::Type(name, with_variants));
                    } else {
                        on_item(ExposingItem::Value(name));
                    }
                }
            }
        }
    }

    /// Parse `exposing (...)` capturing values, types (with `(..)` flag), and operators.
    fn parse_header_exposing(&mut self) -> Option<HeaderExposing> {
        let (mut values, mut types, mut operators) = (Vec::new(), Vec::new(), Vec::new());
        if self.parse_exposing_items(|item| match item {
            ExposingItem::Op(op) => operators.push(op.to_string()),
            ExposingItem::Type(name, all) => types.push((name.to_string(), all)),
            ExposingItem::Value(name) => values.push(name.to_string()),
        })? {
            Some(HeaderExposing::All)
        } else {
            Some(HeaderExposing::Some {
                values,
                types,
                operators,
            })
        }
    }

    /// Parse `exposing (...)` into `ExposingInfo`, preserving source order.
    fn parse_exposing(&mut self) -> Option<ExposingInfo> {
        let mut items = Vec::new();
        if self.parse_exposing_items(|item| match item {
            ExposingItem::Op(_) => {}
            ExposingItem::Type(name, true) => items.push(format!("{name}(..)")),
            ExposingItem::Type(name, false) | ExposingItem::Value(name) => {
                items.push(name.to_string());
            }
        })? {
            Some(ExposingInfo::All)
        } else {
            Some(ExposingInfo::Explicit(items))
        }
    }

    /// Parse `[port|effect] module <UpperQid> [where { ... }]` at column 0.
    /// Returns `Some(Some(name))` if a module header was parsed, `Some(None)` if
    /// no module header sits here (cursor restored), or `None` on malformed syntax.
    fn parse_module_head(&mut self) -> Option<Option<String>> {
        if self.col() != 0 {
            return Some(None);
        }
        let saved = self.mark();
        let is_port = self.eat_keyword("port");
        let is_effect = !is_port && self.eat_keyword("effect");
        if (is_port || is_effect) && !self.skip_ws_and_comments() {
            return None;
        }
        if !self.eat_keyword("module") {
            self.restore(saved);
            return Some(None);
        }
        if !self.skip_ws_and_comments() {
            return None;
        }
        let module_name = self.read_upper_qid()?.to_string();
        if is_effect {
            if !self.skip_ws_and_comments() || !self.eat_keyword("where") {
                return None;
            }
            if !self.skip_ws_and_comments() || self.peek() != Some(b'{') {
                return None;
            }
            let mut braces = 0usize;
            while !self.eof() {
                if self.step_comment(false)? {
                    continue;
                }
                match self.peek()? {
                    b'{' => {
                        braces += 1;
                        self.advance_byte();
                    }
                    b'}' => {
                        if braces == 0 {
                            return None;
                        }
                        braces -= 1;
                        self.advance_byte();
                        if braces == 0 {
                            break;
                        }
                    }
                    _ => self.advance_byte(),
                }
            }
            if braces != 0 {
                return None;
            }
        }
        Some(Some(module_name))
    }

    /// Parse `<UpperQid> [as <UpperIdent>]` after the `import` keyword.
    fn parse_import_head(&mut self) -> Option<(String, Option<String>)> {
        if !self.skip_ws_and_comments() {
            return None;
        }
        let mod_name = self.read_upper_qid()?.to_string();
        let mut alias = None;
        let before_as = self.mark();
        if self.skip_ws_and_comments() && self.eat_keyword("as") {
            if !self.skip_ws_and_comments() {
                return None;
            }
            let (a, _) = self.read_ident()?;
            if !starts_upper(a) {
                return None;
            }
            alias = Some(a.to_string());
        } else {
            self.restore(before_as);
        }
        Some((mod_name, alias))
    }

    /// Advance one step inside a top-level declaration body, handling trivia,
    /// column-0 boundaries, and literals (strings, chars, GLSL blocks).
    fn step_decl_body(&mut self) -> Option<DeclBodyStep> {
        if matches!(self.peek()?, b' ' | b'\t' | b'\r' | b'\n') {
            self.advance_byte();
            return Some(DeclBodyStep::Trivia);
        }
        if self.step_comment(true)? {
            return Some(DeclBodyStep::Trivia);
        }
        if self.col() == 0 {
            return Some(DeclBodyStep::TopLevel);
        }
        match self.step_literal()? {
            LiteralStep::String | LiteralStep::Other => Some(DeclBodyStep::Literal),
            LiteralStep::None => Some(DeclBodyStep::Code),
        }
    }

    /// Advance to the next top-level (column-0) non-whitespace, non-comment
    /// token or EOF, returning `(last_end_position, last_end_byte)` of the
    /// last non-whitespace, non-comment token inside this item.
    fn skip_to_next_top_level(
        &mut self,
        mut last_end: Position,
        mut last_end_byte: usize,
    ) -> Option<(Position, usize)> {
        while !self.eof() {
            match self.step_decl_body()? {
                DeclBodyStep::Trivia => {}
                DeclBodyStep::TopLevel => return Some((last_end, last_end_byte)),
                DeclBodyStep::Literal => {
                    last_end = self.position();
                    last_end_byte = self.pos;
                }
                DeclBodyStep::Code => {
                    self.advance_byte();
                    last_end = self.position();
                    last_end_byte = self.pos;
                }
            }
        }
        Some((last_end, last_end_byte))
    }

    /// Scan `infix (left|right|non) <prec> (<op>) = <value>` after `infix` keyword.
    fn parse_infix_decl(&mut self) -> Option<InfixDecl> {
        if !self.skip_ws_and_comments() {
            return None;
        }
        let (assoc, _) = self.read_ident()?;
        if !matches!(assoc, "left" | "right" | "non") {
            return None;
        }
        let right = assoc == "right";
        if !self.skip_ws_and_comments() {
            return None;
        }
        let prec_start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_digit() {
                self.advance_byte();
            } else {
                break;
            }
        }
        if self.pos == prec_start {
            return None;
        }
        let precedence: u32 = self.src[prec_start..self.pos].parse().ok()?;
        if !self.skip_ws_and_comments() || self.peek() != Some(b'(') {
            return None;
        }
        self.advance_byte();
        let op_start = self.pos;
        while let Some(b) = self.peek() {
            if b == b')' {
                break;
            }
            self.advance_byte();
        }
        if self.peek() != Some(b')') {
            return None;
        }
        let op = self.src[op_start..self.pos].trim().to_string();
        self.advance_byte();
        if !self.skip_ws_and_comments() || self.peek() != Some(b'=') {
            return None;
        }
        self.advance_byte();
        if !self.skip_ws_and_comments() {
            return None;
        }
        let (val_ident, _) = self.read_ident()?;
        if !starts_lower(val_ident) {
            return None;
        }
        let value = val_ident.to_string();
        if op.is_empty() || value.is_empty() {
            return None;
        }
        Some(InfixDecl {
            op,
            value,
            precedence,
            right,
        })
    }

    /// Scan a `type alias` body after its name to the next top-level item,
    /// returning `(last_end, last_end_byte, is_closed_record_alias)`.
    fn scan_type_alias(
        &mut self,
        mut last_end: Position,
        mut last_end_byte: usize,
    ) -> Option<(Position, usize, bool)> {
        // Advance to `=` at top level of this declaration
        let mut saw_eq = false;
        let mut is_record = false;
        let mut after_record_close = false;
        let mut brace_depth = 0usize;
        let mut paren_depth = 0usize;
        let mut saw_first_rhs = false;
        let mut saw_pipe_in_record = false;
        // Of a right side that begins with a bracket, as that of a tuple does
        let mut in_brackets = false;
        let mut is_tuple = false;
        let mut saw_brace = false;

        while !self.eof() {
            match self.step_decl_body()? {
                DeclBodyStep::Trivia => continue,
                DeclBodyStep::TopLevel => break,
                DeclBodyStep::Literal => {
                    last_end = self.position();
                    last_end_byte = self.pos;
                    if after_record_close {
                        is_record = false;
                    }
                    continue;
                }
                DeclBodyStep::Code => {}
            }
            match self.peek()? {
                b'=' if !saw_eq => {
                    saw_eq = true;
                    self.advance_byte();
                    last_end = self.position();
                    last_end_byte = self.pos;
                }
                b'{' if saw_eq => {
                    if !saw_first_rhs {
                        saw_first_rhs = true;
                        is_record = true;
                    } else if after_record_close {
                        is_record = false;
                    }
                    saw_brace = true;
                    brace_depth += 1;
                    self.advance_byte();
                    last_end = self.position();
                    last_end_byte = self.pos;
                }
                b'}' if saw_eq => {
                    brace_depth = brace_depth.saturating_sub(1);
                    if is_record && brace_depth == 0 && paren_depth == 0 {
                        after_record_close = true;
                    }
                    self.advance_byte();
                    last_end = self.position();
                    last_end_byte = self.pos;
                }
                b'|' if saw_eq && is_record && brace_depth == 1 && paren_depth == 0 => {
                    saw_pipe_in_record = true;
                    self.advance_byte();
                    last_end = self.position();
                    last_end_byte = self.pos;
                }
                b'(' if saw_eq => {
                    if !saw_first_rhs {
                        saw_first_rhs = true;
                        in_brackets = true;
                    } else if after_record_close {
                        is_record = false;
                    }
                    paren_depth += 1;
                    self.advance_byte();
                    last_end = self.position();
                    last_end_byte = self.pos;
                }
                b')' if saw_eq => {
                    paren_depth = paren_depth.saturating_sub(1);
                    self.advance_byte();
                    last_end = self.position();
                    last_end_byte = self.pos;
                }
                _ => {
                    if self.peek() == Some(b',') && paren_depth == 1 && brace_depth == 0 {
                        is_tuple |= in_brackets;
                    }
                    if saw_eq {
                        if !saw_first_rhs {
                            saw_first_rhs = true;
                        } else if after_record_close {
                            // E.g. `type alias F = { x : Int } -> Int`
                            is_record = false;
                        }
                    }
                    self.advance_byte();
                    last_end = self.position();
                    last_end_byte = self.pos;
                }
            }
        }
        // Whether `type alias A = ({ x : Int })` is a record alias is for tree-sitter to tell
        if in_brackets && !is_tuple && saw_brace {
            return None;
        }
        Some((
            last_end,
            last_end_byte,
            is_record && !saw_pipe_in_record && after_record_close,
        ))
    }

    /// Scan `type Foo a = Bar Int | Baz { x : Int }` and collect its variants.
    /// Assumes `type` keyword and type name were already consumed.
    fn scan_type_variants(
        &mut self,
        variants: &mut Vec<VariantInfo>,
        mut last_end: Position,
        mut last_end_byte: usize,
    ) -> Option<(Position, usize)> {
        let mut depth = 0usize; // parentheses / brackets / braces depth
        let mut expect_variant = false;
        while !self.eof() {
            match self.step_decl_body()? {
                DeclBodyStep::Trivia => continue,
                DeclBodyStep::TopLevel => return Some((last_end, last_end_byte)),
                DeclBodyStep::Literal => {
                    last_end = self.position();
                    last_end_byte = self.pos;
                    continue;
                }
                DeclBodyStep::Code => {}
            }
            match self.peek()? {
                b'(' | b'[' | b'{' => {
                    depth += 1;
                    self.advance_byte();
                    last_end = self.position();
                    last_end_byte = self.pos;
                }
                b')' | b']' | b'}' => {
                    depth = depth.saturating_sub(1);
                    self.advance_byte();
                    last_end = self.position();
                    last_end_byte = self.pos;
                }
                b'=' | b'|' if depth == 0 => {
                    self.advance_byte();
                    last_end = self.position();
                    last_end_byte = self.pos;
                    expect_variant = true;
                }
                _ => {
                    if expect_variant && depth == 0 {
                        if let Some((vname, vrange)) = self.read_ident() {
                            if starts_upper(vname) {
                                variants.push(VariantInfo {
                                    name: vname.to_string(),
                                    range: vrange,
                                });
                            }
                            expect_variant = false;
                            last_end = self.position();
                            last_end_byte = self.pos;
                            continue;
                        }
                        expect_variant = false;
                    }
                    self.advance_byte();
                    last_end = self.position();
                    last_end_byte = self.pos;
                }
            }
        }
        Some((last_end, last_end_byte))
    }
}

#[inline]
fn is_ident_start(ch: char) -> bool {
    ch.is_alphabetic() || ch == '_'
}

#[inline]
fn is_ident_continue(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

#[inline]
fn starts_upper(s: &str) -> bool {
    s.chars().next().is_some_and(char::is_uppercase)
}

#[inline]
fn starts_lower(s: &str) -> bool {
    s.chars()
        .next()
        .is_some_and(|c| c.is_lowercase() || c == '_')
}

/// Fast-scan only the `module` declaration and leading `import` clauses of an
/// Elm file, stopping immediately at the first non-import top-level item.
pub fn scan_elm_header(source: &str) -> Option<ScannedHeader> {
    let mut s = Scanner::new(source);
    if !s.skip_ws_and_comments() {
        return None;
    }
    let module_name = s.parse_module_head()??;
    let exposing = s.parse_header_exposing()?;
    let mut imports = Vec::new();
    while !s.eof() {
        if !s.skip_ws_and_comments() {
            return None;
        }
        if s.eof() || s.col() != 0 || !s.eat_keyword("import") {
            break;
        }
        let (module, alias) = s.parse_import_head()?;
        let imp_exposing = s.parse_header_exposing()?;
        imports.push(HeaderImport {
            module,
            alias,
            exposing: imp_exposing,
        });
    }
    Some(ScannedHeader {
        module_name,
        exposing,
        imports,
    })
}

enum LiteralStep {
    String,
    Other,
    None,
}

enum DeclBodyStep {
    Trivia,
    Literal,
    TopLevel,
    Code,
}

enum TopLevelItem {
    Import(ImportInfo),
    Infix(InfixDecl),
    Port {
        name: String,
        def_range: Range,
        start_pos: Position,
        end_pos: Position,
        span: DeclSpan,
    },
    TypeAlias {
        name: String,
        def_range: Range,
        start_pos: Position,
        end_pos: Position,
        is_record_alias: bool,
        span: DeclSpan,
    },
    Type {
        name: String,
        def_range: Range,
        start_pos: Position,
        end_pos: Position,
        variants: Vec<VariantInfo>,
        span: DeclSpan,
    },
    TypeAnnotation {
        name: String,
        def_range: Range,
        span: DeclSpan,
    },
    Value {
        name: String,
        def_range: Range,
        start_pos: Position,
        end_pos: Position,
        span: DeclSpan,
    },
}

/// Shared top-level declaration loop used by both `scan_elm_decls` and `scan_elm_file`.
fn scan_top_level_decls(
    s: &mut Scanner<'_>,
    parse_imports: bool,
    mut on_item: impl FnMut(TopLevelItem),
) -> Option<()> {
    while !s.eof() {
        if !s.skip_ws_and_comments() {
            return None;
        }
        if s.eof() {
            break;
        }
        if s.col() != 0 {
            return None;
        }
        let start_byte = s.pos;
        let start_line = s.line;
        let start_pos = s.position();
        let decl_mark = s.mark();

        if s.eat_keyword("import") {
            let (mod_name, alias) = s.parse_import_head()?;
            if parse_imports {
                let imp_exposing = s.parse_exposing()?;
                on_item(TopLevelItem::Import(ImportInfo {
                    module_name: mod_name,
                    alias,
                    exposing: imp_exposing,
                }));
            } else {
                s.parse_exposing_items(|_| {})?;
            }
            continue;
        }

        // `infix` is only an operator declaration when followed by `(left|right|non) <prec> (<op>) = <val>`;
        // otherwise it is a normal function/annotation literally named `infix`.
        if s.eat_keyword("infix") {
            if let Some(infix) = s.parse_infix_decl() {
                s.skip_to_next_top_level(s.position(), s.pos)?;
                on_item(TopLevelItem::Infix(infix));
                continue;
            }
            s.restore(decl_mark);
        }

        if s.eat_keyword("port") {
            if !s.skip_ws_and_comments() {
                return None;
            }
            let (name, def_range) = s.read_ident()?;
            if !starts_lower(name) {
                return None;
            }
            let name = name.to_string();
            let (end_pos, end_byte) = s.skip_to_next_top_level(s.position(), s.pos)?;
            on_item(TopLevelItem::Port {
                name,
                def_range,
                start_pos,
                end_pos,
                span: DeclSpan {
                    start_byte,
                    end_byte,
                    start_line,
                    start_col: 0,
                },
            });
            continue;
        }

        if s.eat_keyword("type") {
            if !s.skip_ws_and_comments() {
                return None;
            }
            if s.eat_keyword("alias") {
                if !s.skip_ws_and_comments() {
                    return None;
                }
                let (name, def_range) = s.read_ident()?;
                if !starts_upper(name) {
                    return None;
                }
                let name = name.to_string();
                let (end_pos, end_byte, is_record_alias) =
                    s.scan_type_alias(s.position(), s.pos)?;
                on_item(TopLevelItem::TypeAlias {
                    name,
                    def_range,
                    start_pos,
                    end_pos,
                    is_record_alias,
                    span: DeclSpan {
                        start_byte,
                        end_byte,
                        start_line,
                        start_col: 0,
                    },
                });
            } else {
                let (name, def_range) = s.read_ident()?;
                if !starts_upper(name) {
                    return None;
                }
                let name = name.to_string();
                let mut variants = Vec::new();
                let (end_pos, end_byte) =
                    s.scan_type_variants(&mut variants, s.position(), s.pos)?;
                on_item(TopLevelItem::Type {
                    name,
                    def_range,
                    start_pos,
                    end_pos,
                    variants,
                    span: DeclSpan {
                        start_byte,
                        end_byte,
                        start_line,
                        start_col: 0,
                    },
                });
            }
            continue;
        }

        if let Some((name, def_range)) = s.read_ident() {
            if !starts_lower(name) {
                return None;
            }
            let name = name.to_string();
            let after_name_pos = s.position();
            let after_name_byte = s.pos;
            if !s.skip_ws_and_comments() {
                return None;
            }
            if s.at_single_colon() {
                s.advance_byte();
                let (_, end_byte) = s.skip_to_next_top_level(s.position(), s.pos)?;
                on_item(TopLevelItem::TypeAnnotation {
                    name,
                    def_range,
                    span: DeclSpan {
                        start_byte,
                        end_byte,
                        start_line,
                        start_col: 0,
                    },
                });
                continue;
            }
            let (end_pos, end_byte) = s.skip_to_next_top_level(after_name_pos, after_name_byte)?;
            on_item(TopLevelItem::Value {
                name,
                def_range,
                start_pos,
                end_pos,
                span: DeclSpan {
                    start_byte,
                    end_byte,
                    start_line,
                    start_col: 0,
                },
            });
            continue;
        }

        s.restore(decl_mark);
        if matches!(s.peek(), Some(b'(' | b'{' | b'[')) {
            s.advance_byte();
            s.skip_to_next_top_level(s.position(), s.pos)?;
            continue;
        }
        return None;
    }
    Some(())
}

/// Fast-scan all top-level declarations, variants, record aliases, and infix
/// operators of an Elm file as byte spans without invoking tree-sitter.
/// Returns `None` on malformed or unrecognized top-level layout so the caller
/// can fall back to tree-sitter.
pub fn scan_elm_decls(source: &str) -> Option<ScannedDecls> {
    let mut s = Scanner::new(source);
    let mut out = ScannedDecls::default();

    if !s.skip_ws_and_comments() {
        return None;
    }
    if s.parse_module_head()?.is_some() {
        s.parse_exposing_items(|_| {})?;
    }

    scan_top_level_decls(&mut s, false, |item| match item {
        TopLevelItem::Import(_) => {}
        TopLevelItem::Infix(infix) => out.operators.push(infix),
        TopLevelItem::Port { name, span, .. } => out.entries.push(DeclEntry {
            kind: DeclKind::PortAnnotation,
            name,
            span,
        }),
        TopLevelItem::TypeAlias {
            name,
            is_record_alias,
            span,
            ..
        } => {
            if is_record_alias {
                out.record_aliases.push(name.clone());
            }
            out.entries.push(DeclEntry {
                kind: DeclKind::TypeAlias,
                name,
                span,
            });
        }
        TopLevelItem::Type {
            name,
            variants,
            span,
            ..
        } => {
            for v in variants {
                out.variants.push((v.name, name.clone()));
            }
            out.entries.push(DeclEntry {
                kind: DeclKind::Type,
                name,
                span,
            });
        }
        TopLevelItem::TypeAnnotation { name, span, .. } => out.entries.push(DeclEntry {
            kind: DeclKind::TypeAnnotation,
            name,
            span,
        }),
        TopLevelItem::Value { name, span, .. } => out.entries.push(DeclEntry {
            kind: DeclKind::Value,
            name,
            span,
        }),
    })?;

    Some(out)
}

/// The lines of a declaration by the fields of the first record in it that
/// stands in no other brackets and has a line for each: those up to its second
/// field, those of each further field, and the rest from its last line on.
/// `None` where there is no such record.
pub fn scan_fields(declaration: &str) -> Option<Vec<Span<usize>>> {
    let mut s = Scanner::new(declaration);
    let mut open: Vec<u8> = Vec::new();
    let mut cuts = vec![0];
    let mut has_lines = true;
    while let Some(byte) = s.peek() {
        if s.step_comment(false)? || !matches!(s.step_literal()?, LiteralStep::None) {
            continue;
        }
        let begins_line = s.bytes[s.line_start..s.pos]
            .iter()
            .all(|byte| *byte == b' ');
        match byte {
            b'(' | b'[' | b'{' => open.push(byte),
            b',' if open == *b"{" => {
                has_lines &= begins_line;
                cuts.push(s.line_start);
            }
            b')' | b']' | b'}' => {
                if open == *b"{" {
                    if has_lines && cuts.len() > 1 {
                        cuts.extend(begins_line.then_some(s.line_start));
                        let ends = cuts[1..].iter().copied().chain([declaration.len()]);
                        return Some(
                            cuts.iter()
                                .copied()
                                .zip(ends)
                                .map(|(from, to)| from..to)
                                .collect(),
                        );
                    }
                    cuts.truncate(1);
                    has_lines = true;
                }
                open.pop()?;
            }
            _ => {}
        }
        s.advance_byte();
    }
    None
}

/// Fast-scan an Elm file for its module header, imports, exposing list, and
/// top-level symbols. Returns `None` if anything looks malformed or outside
/// the scanner's subset so the caller can fall back to `ElmParser::parse`.
pub fn scan_elm_file(source: &str) -> Option<ScannedFile> {
    let mut s = Scanner::new(source);
    let mut exposing = ExposingInfo::Explicit(Vec::new());
    let mut imports = Vec::new();
    let mut symbols: Vec<ElmSymbol> = Vec::new();
    let mut type_annotations: HashMap<String, Range> = HashMap::new();

    if !s.skip_ws_and_comments() {
        return None;
    }
    let module_name = s.parse_module_head()?;
    if module_name.is_some() {
        exposing = s.parse_exposing()?;
    }

    scan_top_level_decls(&mut s, true, |item| match item {
        TopLevelItem::Import(imp) => imports.push(imp),
        TopLevelItem::Infix(_) => {}
        TopLevelItem::Port {
            name,
            def_range,
            start_pos,
            end_pos,
            ..
        } => symbols.push(ElmSymbol {
            name,
            kind: SymbolKind::Port,
            range: Range::new(start_pos, end_pos),
            definition_range: def_range,
            type_annotation_range: None,
            variants: Vec::new(),
            is_record_alias: false,
            is_top_level: true,
        }),
        TopLevelItem::TypeAlias {
            name,
            def_range,
            start_pos,
            end_pos,
            is_record_alias,
            ..
        } => symbols.push(ElmSymbol {
            name,
            kind: SymbolKind::Alias,
            range: Range::new(start_pos, end_pos),
            definition_range: def_range,
            type_annotation_range: None,
            variants: Vec::new(),
            is_record_alias,
            is_top_level: true,
        }),
        TopLevelItem::Type {
            name,
            def_range,
            start_pos,
            end_pos,
            variants,
            ..
        } => symbols.push(ElmSymbol {
            name,
            kind: SymbolKind::Type,
            range: Range::new(start_pos, end_pos),
            definition_range: def_range,
            type_annotation_range: None,
            variants,
            is_record_alias: false,
            is_top_level: true,
        }),
        TopLevelItem::TypeAnnotation {
            name, def_range, ..
        } => {
            type_annotations.insert(name, def_range);
        }
        TopLevelItem::Value {
            name,
            def_range,
            start_pos,
            end_pos,
            ..
        } => symbols.push(ElmSymbol {
            name,
            kind: SymbolKind::Function,
            range: Range::new(start_pos, end_pos),
            definition_range: def_range,
            type_annotation_range: None,
            variants: Vec::new(),
            is_record_alias: false,
            is_top_level: true,
        }),
    })?;

    // Attach type annotations regardless of whether they appeared before or after the value
    for sym in &mut symbols {
        if sym.kind == SymbolKind::Function {
            if let Some(&ann) = type_annotations.get(&sym.name) {
                sym.type_annotation_range = Some(ann);
                sym.range.start = ann.start;
            }
        }
    }

    Some(ScannedFile {
        module_name,
        imports,
        exposing,
        symbols,
    })
}

/// Strip the implementation bodies of top-level value declarations in an Elm
/// package file whenever a matching top-level type annotation is present.
///
/// `field_inference` only inspects package `type` / `type alias` / `infix` /
/// `port` declarations and `type_annotation` signatures (never the body of an
/// annotated value declaration). Stripping those bodies shrinks package files
/// by ~10–20x before tree-sitter parsing while preserving unannotated values
/// verbatim.
pub fn strip_annotated_package_bodies(source: &str) -> String {
    let mut s = Scanner::new(source);
    let mut out = String::with_capacity(source.len() / 4 + 64);
    let mut annotated: std::collections::HashSet<&str> = std::collections::HashSet::new();

    // First pass: collect top-level spans and keep everything except bodies of annotated values.
    let mut keep_start = 0usize;
    let mut in_keep = true;

    while !s.eof() {
        let before_ws = s.pos;
        if !s.skip_ws_and_comments() {
            // Unterminated block comment: return original source untouched
            return source.to_string();
        }
        if s.eof() {
            break;
        }
        if s.col() != 0 {
            return source.to_string();
        }
        let decl_start = s.pos;
        let decl_mark = s.mark();

        // Check if this is a top-level lower-case identifier (annotation or value decl)
        let mut is_annotated_value_decl = false;
        if let Some((name, _)) = s.read_ident() {
            if starts_lower(name)
                && !matches!(
                    name,
                    "module" | "port" | "effect" | "import" | "type" | "infix"
                )
            {
                if s.skip_ws_and_comments() && s.at_single_colon() {
                    annotated.insert(name);
                } else if annotated.contains(name) {
                    is_annotated_value_decl = true;
                }
            }
        }
        s.restore(decl_mark);
        // Advance past the first token so skip_to_next_top_level moves past column 0
        match s.step_literal() {
            Some(LiteralStep::String | LiteralStep::Other) => {}
            Some(LiteralStep::None) => s.advance_byte(),
            None => return source.to_string(),
        }
        if s.skip_to_next_top_level(s.position(), s.pos).is_none() {
            return source.to_string();
        }

        if is_annotated_value_decl {
            if in_keep {
                out.push_str(&source[keep_start..before_ws]);
                in_keep = false;
            }
            // Emit a single-line stub? Not even needed: `value_scheme` checks
            // `value.annotation` and returns immediately without needing
            // `value.declaration`. Keep a newline to avoid gluing tokens.
            out.push('\n');
        } else if !in_keep {
            keep_start = decl_start;
            in_keep = true;
        }
    }
    if in_keep {
        out.push_str(&source[keep_start..]);
    }
    out
}

/// Counts of remaining mentions of `name` in one Elm file, matching
/// tree-sitter's `collect_leftovers`: code identifiers, comments containing
/// `name` as a whole word, string literals containing `name` as a whole word,
/// and the 1-based line number of the first code identifier match.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ScannedLeftovers {
    pub code_count: usize,
    pub first_code_line: Option<usize>,
    pub comment_count: usize,
    pub string_count: usize,
}

pub(crate) fn contains_whole_word(text: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut start = 0;
    while let Some(offset) = text[start..].find(word) {
        let idx = start + offset;
        let end = idx + word.len();
        let before_ok = text[..idx].chars().next_back().is_none_or(|c| !is_ident(c));
        let after_ok = text[end..].chars().next().is_none_or(|c| !is_ident(c));
        if before_ok && after_ok {
            return true;
        }
        start = idx + word.chars().next().map_or(1, char::len_utf8);
    }
    false
}

pub(crate) fn is_elm_reserved_keyword(word: &str) -> bool {
    matches!(
        word,
        "module"
            | "exposing"
            | "import"
            | "as"
            | "if"
            | "then"
            | "else"
            | "let"
            | "in"
            | "case"
            | "of"
            | "type"
            | "alias"
            | "port"
            | "infix"
            | "effect"
            | "where"
            | "command"
            | "subscription"
    )
}

/// Where a piece of a text begins in it
pub(crate) fn place_in(text: &str, piece: &str) -> usize {
    piece.as_ptr() as usize - text.as_ptr() as usize
}

/// The pieces of a text between its comments, strings and characters, where a
/// name is a name. A shader stays in them, as it names fields. A text in which
/// one of those does not end is one piece.
pub(crate) fn code_of(source: &str) -> Vec<&str> {
    match pieces_of_code(source) {
        (pieces, true) => pieces,
        _ => vec![source],
    }
}

/// The same pieces and whether all of the others end. One that does not takes
/// up the rest of the text.
pub(crate) fn pieces_of_code(source: &str) -> (Vec<&str>, bool) {
    let mut pieces = Vec::new();
    let mut begins = 0;
    let mut s = Scanner::new(source);
    while let Some(found) = source[s.pos..].find(['"', '\'', '{', '-', '[']) {
        let at = s.pos + found;
        // Its line is of no interest here
        s.pos = at;
        let is_shader = s.starts_with("[glsl|");
        let passed = match s.step_comment(false) {
            Some(false) => s
                .step_literal()
                .map(|step| !matches!(step, LiteralStep::None)),
            commented => commented,
        };
        match passed {
            Some(true) if is_shader => {}
            Some(true) => {
                pieces.push(&source[begins..at]);
                begins = s.pos;
            }
            Some(false) => s.pos = at + 1,
            None => {
                pieces.push(&source[begins..at]);
                return (pieces, false);
            }
        }
    }
    pieces.push(&source[begins..]);
    (pieces, true)
}

/// Lex `source` in a single pass to count code identifiers, comments, and
/// string literals mentioning `name`. Returns `None` if syntax looks unclosed
/// or uses a reserved keyword target so the caller can fall back to tree-sitter.
pub fn scan_leftovers(source: &str, name: &str) -> Option<ScannedLeftovers> {
    if name.is_empty() || is_elm_reserved_keyword(name) {
        return None;
    }
    let mut out = ScannedLeftovers::default();
    let mut s = Scanner::new(source);

    while !s.eof() {
        let start = s.pos;
        if s.step_comment(false)? {
            if contains_whole_word(&source[start..s.pos], name) {
                out.comment_count += 1;
            }
            continue;
        }
        match s.step_literal()? {
            LiteralStep::String => {
                if contains_whole_word(&source[start..s.pos], name) {
                    out.string_count += 1;
                }
                continue;
            }
            LiteralStep::Other => continue,
            LiteralStep::None => {}
        }
        match s.peek()? {
            b'0'..=b'9' => {
                s.advance_byte();
                if matches!(s.peek(), Some(b'x' | b'X')) {
                    s.advance_byte();
                    while s.peek().is_some_and(|b| b.is_ascii_hexdigit()) {
                        s.advance_byte();
                    }
                } else {
                    while s.peek().is_some_and(|b| b.is_ascii_digit()) {
                        s.advance_byte();
                    }
                    if s.peek() == Some(b'.')
                        && s.bytes.get(s.pos + 1).is_some_and(u8::is_ascii_digit)
                    {
                        s.advance_byte();
                        while s.peek().is_some_and(|b| b.is_ascii_digit()) {
                            s.advance_byte();
                        }
                    }
                    if matches!(s.peek(), Some(b'e' | b'E')) {
                        let mark = s.mark();
                        s.advance_byte();
                        if matches!(s.peek(), Some(b'+' | b'-')) {
                            s.advance_byte();
                        }
                        if s.peek().is_some_and(|b| b.is_ascii_digit()) {
                            while s.peek().is_some_and(|b| b.is_ascii_digit()) {
                                s.advance_byte();
                            }
                        } else {
                            s.restore(mark);
                        }
                    }
                }
            }
            b if b.is_ascii_alphabetic() => {
                let line = s.line as usize + 1;
                if let Some((ident, _)) = s.read_ident() {
                    if ident == name {
                        out.code_count += 1;
                        if out.first_code_line.is_none() {
                            out.first_code_line = Some(line);
                        }
                    }
                } else {
                    s.advance_byte();
                }
            }
            b if b >= 0x80 => {
                let ch = source[start..].chars().next()?;
                if ch.is_alphabetic() {
                    let line = s.line as usize + 1;
                    if let Some((ident, _)) = s.read_ident() {
                        if ident == name {
                            out.code_count += 1;
                            if out.first_code_line.is_none() {
                                out.first_code_line = Some(line);
                            }
                        }
                    } else {
                        s.advance_n(ch.len_utf8());
                    }
                } else {
                    s.advance_n(ch.len_utf8());
                }
            }
            _ => s.advance_byte(),
        }
    }

    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::ElmParser;
    use crate::workspace::Workspace;

    #[test]
    fn scan_leftovers_handles_non_alphabetic_utf8_and_bom() {
        let bom_src = "\u{FEFF}module A exposing (..)\n\ntitle = 1\n";
        let res = scan_leftovers(bom_src, "title").unwrap();
        assert_eq!(res.code_count, 1);
        assert_eq!(res.first_code_line, Some(3));

        let nbsp_src = "module A exposing (..)\n\nmain =\n    1\u{00A0}+ 2 -- helper\n    -- → •\n";
        let res = scan_leftovers(nbsp_src, "helper").unwrap();
        assert_eq!(res.code_count, 0);
        assert_eq!(res.comment_count, 1);
    }

    #[test]
    fn scanner_handles_glsl_block_comments_parens_and_infix_comments() {
        // Column-0 GLSL lines inside [glsl|...|] must not become Elm symbols or split declarations
        let glsl_src = "module Shaders exposing (..)\n\nshader =\n    [glsl|\nprecision mediump float;\nattribute vec3 position;\nvoid main () { gl_Position = vec4(1.0); }\n    |]\n\nreadTitle item =\n    item.title\n";
        let file = scan_elm_file(glsl_src).unwrap();
        let names: Vec<&str> = file.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["shader", "readTitle"]);
        let decls = scan_elm_decls(glsl_src).unwrap();
        let decl_names: Vec<&str> = decls.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(decl_names, vec!["shader", "readTitle"]);

        // Column-0 block comment followed by code on the same line falls back to tree-sitter
        let inline_comment = "module A exposing (..)\n\ntype alias A = { title : () }\n\n{- x -} f = (A ()).title\n\ng = 1\n";
        assert!(scan_elm_file(inline_comment).is_none());
        assert!(scan_elm_decls(inline_comment).is_none());

        // Parenthesized record alias falls back to tree-sitter
        let paren_alias =
            "module A exposing (..)\n\ntype alias A = ({ title : String, y : Int })\n";
        assert!(scan_elm_file(paren_alias).is_none());
        assert!(scan_elm_decls(paren_alias).is_none());

        // One of a tuple or of a function in brackets is no record alias
        let tuple_alias = "module A exposing (..)\n\ntype alias A =\n    ( { x : Int }, List ( Int, Int ) )\n\ntype alias F = (Int -> Int)\n\nmain = 1\n";
        let decls = scan_elm_decls(tuple_alias).unwrap();
        let names: Vec<&str> = decls.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["A", "F", "main"]);
        assert!(decls.record_aliases.is_empty());
        let file = scan_elm_file(tuple_alias).unwrap();
        assert!(file.symbols.iter().all(|symbol| !symbol.is_record_alias));

        // Infix with inline trailing comment parses clean identifier
        let infix_comment =
            "module A exposing (..)\n\ninfix left 0 (|>) = apR--comment\n\nmain = 1\n";
        let decls = scan_elm_decls(infix_comment).unwrap();
        assert_eq!(decls.operators.len(), 1);
        assert_eq!(decls.operators[0].op, "|>");
        assert_eq!(decls.operators[0].value, "apR");

        // Annotation placed after its value declaration is still attached
        let after_ann = "module A exposing (..)\n\nfoo x = x\nfoo : Int -> Int\n";
        let file = scan_elm_file(after_ann).unwrap();
        assert_eq!(file.symbols.len(), 1);
        assert!(file.symbols[0].type_annotation_range.is_some());
    }

    #[test]
    fn the_fields_of_a_record_with_a_line_for_each() {
        let fields = |code: &str| {
            let fields = scan_fields(code)?;
            let texts = fields.into_iter().map(|field| code[field].to_string());
            Some(texts.collect::<Vec<_>>())
        };
        let record = "entrée { a, élève } =\n    { x = [ 1, 2 ]\n    -- , no\n    , y =\n        { z = \"}\"\n        , u = ','\n        }\n\n    , v = ( 1\n        , 2 )\n    }\n        |> run\n";
        assert_eq!(
            fields(record).unwrap(),
            [
                "entrée { a, élève } =\n    { x = [ 1, 2 ]\n    -- , no\n",
                "    , y =\n        { z = \"}\"\n        , u = ','\n        }\n\n",
                "    , v = ( 1\n        , 2 )\n",
                "    }\n        |> run\n",
            ]
        );
        let closed_at_once = "a =\n    { x = 1\n    , y = 2 } |> run\n";
        let parts = ["a =\n    { x = 1\n", "    , y = 2 } |> run\n"];
        assert_eq!(fields(closed_at_once).unwrap(), parts);
        for other in [
            "a =\n    { x = 1, y = 2 }\n",
            "a =\n    { x = 1\n    , y = 2, z = 3\n    }\n",
            "a =\n    [ { x = 1\n      , y = 2\n      }\n    ]\n",
            "a =\n    [ 1\n    , 2\n    ]\n",
            "a =\n    {}\n",
            "a =\n    { x = 1\n    , y = 2\n",
        ] {
            assert_eq!(fields(other), None, "{other}");
        }
    }

    #[test]
    fn strip_annotated_package_bodies_keeps_types_and_annotations() {
        let src = "\
module Demo exposing (..)

import Basics

type alias Doc msg =
    { title : String
    , body : List msg
    }

type Maybe a
    = Just a
    | Nothing

helper : Int -> Int
helper x =
    let
        y =
            x + 1
    in
    y

unannotated x =
    x + 1
";
        let stripped = strip_annotated_package_bodies(src);
        assert!(stripped.contains("type alias Doc msg"));
        assert!(stripped.contains("type Maybe a"));
        assert!(stripped.contains("helper : Int -> Int"));
        assert!(!stripped.contains("x + 1\n    in"));
        assert!(stripped.contains("unannotated x =\n    x + 1"));
    }

    #[test]
    fn scanned_declarations_follow_each_other_without_touching() {
        // `declaration_holding` in `workspace::field_operations` finds the
        // declaration that holds a byte by a binary search over these spans
        let ends = [
            (
                "a string that closes at a line end",
                "a =\n    \"x\"\nb =\n    1\n",
            ),
            (
                "a backslash before a newline in a triple-quoted string",
                "a =\n    \"\"\"x\\\n\"\"\"\nb =\n    1\n",
            ),
            ("CRLF", "a =\r\n    1\r\n\r\nb =\r\n    2\r\n"),
            (
                "comments at column 0 between declarations",
                "a =\n    1\n-- note\n{- block -}\nb =\n    2\n",
            ),
            (
                "a GLSL block",
                "a =\n    [glsl|\nvoid main () {}\n|]\nb =\n    1\n",
            ),
        ];
        let inline = ends.iter().map(|(place, text)| {
            let text = format!("module M exposing (..)\n\n\n{text}");
            let count = scan_elm_decls(&text).map(|d| d.entries.len());
            assert_eq!(count, Some(2), "{place}");
            (place.to_string(), text)
        });
        let mut scanned = 0usize;
        for (place, text) in inline.chain(crate::workspace::test_support::fixture_sources()) {
            let Some(decls) = scan_elm_decls(&text) else {
                continue;
            };
            for e in &decls.entries {
                assert!(e.span.start_byte < e.span.end_byte, "{place}");
            }
            for pair in decls.entries.windows(2) {
                assert!(pair[0].span.end_byte < pair[1].span.start_byte, "{place}");
            }
            scanned += decls.entries.len();
        }
        assert!(scanned > 0);
    }

    #[test]
    fn the_code_of_a_text_is_what_its_strings_and_comments_leave() {
        let code = |source: &str| code_of(source).concat();
        assert_eq!(
            code("a = \"b\\\"c\" -- d\ne = '\\'' {- f {- g -} -} ++ h"),
            "a =  \ne =   ++ h"
        );
        assert_eq!(
            code("a = \"\"\"b \"c\" -- \"\"\" - { d | e = '\"' }"),
            "a =  - { d | e =  }"
        );
        assert_eq!(code("a = [glsl| b \" |] c"), "a = [glsl| b \" |] c");
        assert_eq!(code("a = \"b\nc = d"), "a = \"b\nc = d");

        // The syntax tree has the same strings and comments
        fn left_by<'s>(
            node: tree_sitter::Node,
            source: &'s str,
            at: &mut usize,
            left: &mut Vec<&'s str>,
        ) {
            let kind = node.kind();
            if kind.contains("comment")
                || kind.starts_with("string_c")
                || kind.starts_with("char_c")
            {
                left.push(&source[*at..node.start_byte()]);
                *at = node.end_byte();
                return;
            }
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                left_by(child, source, at, left);
            }
        }
        let parser = ElmParser::new();
        let mut checked = 0;
        for (place, source) in crate::workspace::test_support::fixture_sources() {
            let tree = parser.parse(&source).unwrap();
            if tree.root_node().has_error() {
                continue;
            }
            let (mut at, mut left) = (0, Vec::new());
            left_by(tree.root_node(), &source, &mut at, &mut left);
            left.push(&source[at..]);
            // A line comment takes its line break along in the tree
            let shown = |code: String| code.split_whitespace().collect::<Vec<_>>().join(" ");
            assert_eq!(shown(code(&source)), shown(left.concat()), "{place}");
            checked += 1;
        }
        assert!(checked > 5, "{checked} files checked");
    }

    #[test]
    fn scan_matches_tree_sitter_on_meetdown() {
        let parser = ElmParser::new();
        let meetdown = std::path::Path::new("tests/meetdown/src");
        if !meetdown.is_dir() {
            return;
        }
        let mut checked = 0usize;
        for entry in walkdir::WalkDir::new(meetdown).into_iter().flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "elm") {
                let source = std::fs::read_to_string(path).unwrap();
                let tree = parser.parse(&source).unwrap();
                let scanned = scan_elm_file(&source)
                    .unwrap_or_else(|| panic!("scanner returned None on {}", path.display()));
                let ts_mod = Workspace::extract_module_name_from(&tree, &source);
                let ts_imp = Workspace::extract_imports_from(&tree, &source);
                let ts_exp = Workspace::extract_exposing_from(&tree, &source);
                assert_eq!(
                    scanned.module_name,
                    ts_mod,
                    "module_name {}",
                    path.display()
                );
                assert_eq!(
                    format!("{:?}", scanned.imports),
                    format!("{:?}", ts_imp),
                    "imports {}",
                    path.display()
                );
                assert_eq!(
                    format!("{:?}", scanned.exposing),
                    format!("{:?}", ts_exp),
                    "exposing {}",
                    path.display()
                );
                // Compare top-level symbols (tree-sitter's walk_node also includes inner let bindings)
                let ts_top: Vec<_> = parser
                    .extract_symbols(&tree, &source)
                    .into_iter()
                    .filter(|sym| {
                        sym.definition_range.start.character == 0
                            || sym.kind != SymbolKind::Function
                    })
                    .collect();
                let sc_names: Vec<_> = scanned
                    .symbols
                    .iter()
                    .map(|s| {
                        (
                            &s.name,
                            s.kind,
                            s.definition_range,
                            s.variants.len(),
                            s.is_record_alias,
                        )
                    })
                    .collect();
                let ts_names: Vec<_> = ts_top
                    .iter()
                    .map(|s| {
                        (
                            &s.name,
                            s.kind,
                            s.definition_range,
                            s.variants.len(),
                            s.is_record_alias,
                        )
                    })
                    .collect();
                assert_eq!(sc_names, ts_names, "symbols {}", path.display());
                checked += 1;
            }
        }
        assert!(checked > 50, "expected to check meetdown files");
    }

    #[test]
    fn scan_leftovers_matches_tree_sitter_on_meetdown() {
        use crate::parser::ElmParser;
        use std::path::Path;

        fn ts_leftovers(
            node: tree_sitter::Node,
            source: &str,
            name: &str,
            out: &mut ScannedLeftovers,
        ) {
            match node.kind() {
                "line_comment" | "block_comment" => {
                    if contains_whole_word(&source[node.byte_range()], name) {
                        out.comment_count += 1;
                    }
                    return;
                }
                "string_constant_expr" => {
                    if contains_whole_word(&source[node.byte_range()], name) {
                        out.string_count += 1;
                    }
                    return;
                }
                "lower_case_identifier" | "upper_case_identifier" => {
                    if &source[node.byte_range()] == name {
                        out.code_count += 1;
                        if out.first_code_line.is_none() {
                            out.first_code_line = Some(node.start_position().row + 1);
                        }
                    }
                    return;
                }
                _ => {}
            }
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                ts_leftovers(child, source, name, out);
            }
        }

        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/meetdown/src");
        if !root.exists() {
            return;
        }
        let parser = ElmParser::new();
        let names = ["name", "label", "title", "text", "Group", "User"];
        let mut stack = vec![root];
        let mut checked = 0usize;
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("elm") {
                    continue;
                }
                let Ok(source) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let Some(tree) = parser.parse(&source) else {
                    continue;
                };
                for name in names {
                    if !source.contains(name) {
                        continue;
                    }
                    let scanned = scan_leftovers(&source, name).unwrap_or_else(|| {
                        panic!("scan_leftovers returned None on {}", path.display())
                    });
                    let mut expected = ScannedLeftovers::default();
                    ts_leftovers(tree.root_node(), &source, name, &mut expected);
                    assert_eq!(scanned, expected, "{} for {}", path.display(), name);
                }
                checked += 1;
            }
        }
        assert!(checked > 50, "expected to check meetdown files");
    }

    #[test]
    fn scan_elm_decls_handles_col0_exposing_and_import_clauses() {
        let src = "module Types\nexposing (User, title)\n\nimport Other\nas O\nexposing (helper)\n\ntype alias User = { title : String }\n\ntitle : User -> String\ntitle u = u.title\n";
        let decls = scan_elm_decls(src).expect("scanner should handle column-0 exposing/as");
        let names: Vec<(&str, DeclKind)> = decls
            .entries
            .iter()
            .map(|e| (e.name.as_str(), e.kind))
            .collect();
        assert_eq!(
            names,
            vec![
                ("User", DeclKind::TypeAlias),
                ("title", DeclKind::TypeAnnotation),
                ("title", DeclKind::Value),
            ]
        );
    }
}
