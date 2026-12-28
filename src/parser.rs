use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::ops::Range as Span;
use std::sync::Arc;
use lsp_types::*;
use tree_sitter::{Node, Parser, Point, Tree};

use crate::symbol::{ElmSymbol, SymbolKind, VariantInfo};
use crate::elm_scan::scan_elm_decls;

/// Byte-budgeted O(1) LRU cache of parsed `tree_sitter::Tree`s shared across
/// workspace operations and warm field-inference calls.
/// A tree-sitter Elm AST occupies ~35-40x its source byte length, so a 5 MiB
/// source-byte cap bounds tree RAM to ~200 MB even on 1M+ line repositories.
const TREE_CACHE_MAX_SOURCE_BYTES: usize = 5 * 1024 * 1024;
const TREE_CACHE_MAX_ENTRIES: usize = 2048;

/// The length of a text from which on only a part of it is parsed: a whole tree
/// takes a second for ten megabytes, and is too large for the cache
pub(crate) const LONG_SOURCE: usize = 500_000;

struct CachedTree {
    source: Arc<str>,
    source_bytes: usize,
    tree: Arc<Tree>,
    stamp: u64,
}

#[derive(Default)]
pub struct TreeCache {
    map: HashMap<String, CachedTree>,
    order: VecDeque<(String, u64)>,
    total_source_bytes: usize,
    clock: u64,
}

impl TreeCache {
    pub(crate) fn get(&mut self, uri: &str, source: &Arc<str>) -> Option<Arc<Tree>> {
        let same = self
            .map
            .get(uri)
            .map(|entry| Arc::ptr_eq(&entry.source, source))?;
        if !same {
            self.remove(uri);
            return None;
        }
        if self.map.len() > 1 {
            self.clock += 1;
            let stamp = self.clock;
            let entry = self.map.get_mut(uri)?;
            entry.stamp = stamp;
            let tree = Arc::clone(&entry.tree);
            self.order.push_back((uri.to_string(), stamp));
            if self.order.len() > self.map.len() * 4 + 64 {
                self.compact_order();
            }
            Some(tree)
        } else {
            Some(Arc::clone(&self.map.get(uri)?.tree))
        }
    }

    pub(crate) fn insert(&mut self, uri: String, source: Arc<str>, tree: Arc<Tree>) {
        self.insert_with_limits(
            uri,
            source,
            tree,
            TREE_CACHE_MAX_SOURCE_BYTES,
            TREE_CACHE_MAX_ENTRIES,
        );
    }

    fn insert_with_limits(
        &mut self,
        uri: String,
        source: Arc<str>,
        tree: Arc<Tree>,
        max_source_bytes: usize,
        max_entries: usize,
    ) {
        let source_bytes = source.len();
        if source_bytes > max_source_bytes || max_entries == 0 {
            self.remove(&uri);
            return;
        }
        if let Some(old) = self.map.remove(&uri) {
            self.total_source_bytes = self.total_source_bytes.saturating_sub(old.source_bytes);
        }
        while self.total_source_bytes + source_bytes > max_source_bytes
            || self.map.len() >= max_entries
        {
            let Some((evict_uri, stamp)) = self.order.pop_front() else {
                break;
            };
            if self.map.get(&evict_uri).is_some_and(|e| e.stamp == stamp) {
                if let Some(evicted) = self.map.remove(&evict_uri) {
                    self.total_source_bytes = self
                        .total_source_bytes
                        .saturating_sub(evicted.source_bytes);
                }
            }
        }
        self.clock += 1;
        let stamp = self.clock;
        self.total_source_bytes += source_bytes;
        self.map.insert(
            uri.clone(),
            CachedTree {
                source,
                source_bytes,
                tree,
                stamp,
            },
        );
        self.order.push_back((uri, stamp));
        if self.order.len() > self.map.len() * 4 + 64 {
            self.compact_order();
        }
    }

    pub(crate) fn remove(&mut self, uri: &str) {
        if let Some(old) = self.map.remove(uri) {
            self.total_source_bytes = self.total_source_bytes.saturating_sub(old.source_bytes);
        }
    }

    fn compact_order(&mut self) {
        let map = &self.map;
        self.order
            .retain(|(uri, stamp)| map.get(uri).is_some_and(|e| e.stamp == *stamp));
    }
}

thread_local! {
    static ELM_TS_PARSER: RefCell<Parser> = RefCell::new({
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_elm::LANGUAGE.into())
            .expect("tree-sitter-elm language");
        parser
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocatedDeclaration {
    pub line: u32,
    pub character: u32,
    pub kind: &'static str,
    pub container: Option<String>,
}

#[derive(Default)]
pub struct ElmParser;

impl ElmParser {
    pub fn new() -> Self {
        Self
    }

    pub fn parse(&self, source: &str) -> Option<Tree> {
        ELM_TS_PARSER.with(|cell| cell.borrow_mut().parse(source, None))
    }

    /// The tree of a text for what stands at a point of it. That of a long text
    /// has only the declaration around that place.
    pub fn parse_around(&self, source: &str, at: Point) -> Option<Tree> {
        if source.len() <= LONG_SOURCE {
            return self.parse(source);
        }
        let above = source.split_inclusive('\n').take(at.row);
        let byte = above.map(str::len).sum::<usize>() + at.column;
        let entries = scan_elm_decls(source).map_or(Vec::new(), |scanned| scanned.entries);
        let mut spans = entries
            .iter()
            .map(|entry| entry.span.start_byte..entry.span.end_byte);
        match spans.find(|span| span.contains(&byte)) {
            Some(around) => self.parse_stretches(source, &[around]),
            None => self.parse(source),
        }
    }

    /// The tree of some stretches of a text, in their order, as if nothing stood
    /// between them. Each node is where it stands in the whole text.
    pub fn parse_stretches(&self, source: &str, stretches: &[Span<usize>]) -> Option<Tree> {
        let bytes = source.as_bytes();
        let (mut row, mut read) = (0, 0);
        let mut point_at = |at: usize| {
            row += bytes[read..at]
                .iter()
                .filter(|byte| **byte == b'\n')
                .count();
            read = at;
            Point::new(row, at - line_start(source, at))
        };
        let ranges: Vec<_> = stretches
            .iter()
            .map(|stretch| tree_sitter::Range {
                start_byte: stretch.start,
                start_point: point_at(stretch.start),
                end_byte: stretch.end,
                end_point: point_at(stretch.end),
            })
            .collect();
        ELM_TS_PARSER.with(|cell| {
            let mut parser = cell.borrow_mut();
            parser.set_included_ranges(&ranges).ok()?;
            let tree = parser.parse(source, None);
            // None at all stands for the whole text
            parser.set_included_ranges(&[]).ok()?;
            tree
        })
    }

    pub fn extract_symbols(&self, tree: &Tree, source: &str) -> Vec<ElmSymbol> {
        let mut symbols = Vec::new();
        let root = tree.root_node();

        // Type annotations are siblings of the declarations they belong to
        let mut type_annotations: HashMap<&str, Range> = HashMap::new();
        let mut cursor = root.walk();
        for child in root.children(&mut cursor) {
            if child.kind() == "type_annotation" {
                if let Some(name) = child_of_kind(child, "lower_case_identifier") {
                    type_annotations.insert(&source[name.byte_range()], range_of(name));
                }
            }
        }

        Self::walk_node(root, source, &mut symbols, &type_annotations);

        symbols
    }

    /// The stretches of a file that the parser could not read: each declaration that is
    /// a syntax error or holds one. The grammar does not know every layout that the
    /// compiler accepts, and it reads on through a file that is being edited. Around such
    /// a stretch a declaration can be missing from the symbols, or begin and end somewhere
    /// else than its symbol says.
    pub fn unread_ranges(&self, tree: &Tree) -> Vec<Range> {
        let root = tree.root_node();
        let mut cursor = root.walk();
        root.children(&mut cursor)
            .filter(|child| child.has_error())
            .map(|child| range_of(child))
            .collect()
    }

    /// Locate top-level declarations (and their variants or record fields) by name,
    /// kind (`type`, `variant`, `function`, `field`), and optional enclosing type name.
    /// A field in a record that a variant holds goes by the name of the variant as well.
    pub fn locate_declarations(
        &self,
        tree: &Tree,
        source: &str,
        name: &str,
        kinds: &[String],
        container: Option<&str>,
    ) -> Vec<LocatedDeclaration> {
        let wants = |k: &str| kinds.is_empty() || kinds.iter().any(|x| x == k);
        let want_type = wants("type");
        let want_variant = wants("variant");
        let want_function = wants("function");
        let want_field = wants("field");

        let mut matches = Vec::new();
        let mut in_variants = Vec::new();
        let root = tree.root_node();
        let mut cursor = root.walk();
        for child in root.children(&mut cursor) {
            match child.kind() {
                "value_declaration" if want_function && container.is_none() => {
                    if let Some(id) = child_of_kind(child, "function_declaration_left")
                        .and_then(|left| left.child(0))
                        .filter(|id| &source[id.byte_range()] == name)
                    {
                        push_located(&mut matches, id, "function", None);
                    }
                }
                "port_annotation" if want_function && container.is_none() => {
                    if let Some(id) = child_of_kind(child, "lower_case_identifier")
                        .filter(|id| &source[id.byte_range()] == name)
                    {
                        push_located(&mut matches, id, "function", None);
                    }
                }
                "type_declaration" => {
                    let Some(type_id) = child_of_kind(child, "upper_case_identifier") else {
                        continue;
                    };
                    let type_name = &source[type_id.byte_range()];
                    let is_meant = container.is_none_or(|it| it == type_name);
                    if want_type && is_meant && type_name == name {
                        push_located(&mut matches, type_id, "type", None);
                    }
                    let mut vc = child.walk();
                    let variants = child.children(&mut vc);
                    for variant in variants.filter(|n| n.kind() == "union_variant") {
                        let Some(id) = variant.child(0) else {
                            continue;
                        };
                        let variant_name = &source[id.byte_range()];
                        if want_variant && is_meant && variant_name == name {
                            push_located(&mut matches, id, "variant", Some(type_name.to_string()));
                        }
                        if want_field && (is_meant || container == Some(variant_name)) {
                            let found = &mut in_variants;
                            collect_record_fields(variant, source, name, variant_name, found);
                        }
                    }
                }
                "type_alias_declaration" => {
                    let Some(alias_id) = child_of_kind(child, "upper_case_identifier") else {
                        continue;
                    };
                    let alias_name = &source[alias_id.byte_range()];
                    if container.is_some_and(|c| c != alias_name) {
                        continue;
                    }
                    if want_type && alias_name == name {
                        push_located(&mut matches, alias_id, "type", None);
                    }
                    if want_field {
                        collect_record_fields(child, source, name, alias_name, &mut matches);
                    }
                }
                _ => {}
            }
        }
        // A module that keeps its type to itself often has a function that reads a field of
        // it and goes by the name of the field. That one is meant where the call leaves it open.
        if !matches.iter().any(|found| found.kind == "function") {
            matches.append(&mut in_variants);
            matches.sort_by_key(|found| (found.line, found.character));
        }
        matches
    }

    fn walk_node(
        root: Node,
        source: &str,
        symbols: &mut Vec<ElmSymbol>,
        type_annotations: &HashMap<&str, Range>,
    ) {
        let mut stack = vec![root];
        let mut children_buf = Vec::new();
        while let Some(node) = stack.pop() {
            let declared = match node.kind() {
                "value_declaration" => child_of_kind(node, "function_declaration_left")
                    .and_then(|left| left.child(0))
                    .map(|name| (name, SymbolKind::Function)),
                "type_declaration" => child_of_kind(node, "upper_case_identifier")
                    .map(|name| (name, SymbolKind::Type)),
                "type_alias_declaration" => child_of_kind(node, "upper_case_identifier")
                    .map(|name| (name, SymbolKind::Alias)),
                "port_annotation" => child_of_kind(node, "lower_case_identifier")
                    .map(|name| (name, SymbolKind::Port)),
                _ => None,
            };
            let mut cursor = node.walk();
            if let Some((name_node, kind)) = declared {
                let is_top_level = node.parent().is_some_and(|p| p.kind() == "file");
                let name = &source[name_node.byte_range()];
                let mut range = range_of(node);
                let type_annotation_range = type_annotations
                    .get(name)
                    .copied()
                    .filter(|_| kind == SymbolKind::Function && is_top_level);
                // A function begins at its type annotation
                if let Some(annotation) = type_annotation_range {
                    range.start = annotation.start;
                }
                let variants = node
                    .children(&mut cursor)
                    .filter(|child| child.kind() == "union_variant")
                    .filter_map(|variant| variant.child(0))
                    .map(|name| VariantInfo {
                        name: source[name.byte_range()].to_string(),
                        range: range_of(name),
                    })
                    .collect();
                let is_record_alias = kind == SymbolKind::Alias && is_closed_record_alias(node);
                symbols.push(ElmSymbol {
                    name: name.to_string(),
                    kind,
                    range,
                    definition_range: range_of(name_node),
                    type_annotation_range,
                    variants,
                    is_record_alias,
                    is_top_level,
                });
            }

            children_buf.clear();
            let mut walk_cursor = node.walk();
            children_buf.extend(node.children(&mut walk_cursor));
            for child in children_buf.drain(..).rev() {
                stack.push(child);
            }
        }
    }
}

pub(crate) fn range_of(node: Node) -> Range {
    Range::new(
        to_position(node.start_position()),
        to_position(node.end_position()),
    )
}

pub(crate) fn to_position(point: Point) -> Position {
    Position::new(point.row as u32, point.column as u32)
}

pub(crate) fn to_point(position: Position) -> Point {
    Point::new(position.line as usize, position.character as usize)
}

/// Where the line begins that a byte of a text is on
pub(crate) fn line_start(text: &str, at: usize) -> usize {
    text[..at].rfind('\n').map_or(0, |newline| newline + 1)
}

/// Where that line ends, in front of its line break
pub(crate) fn line_end(text: &str, at: usize) -> usize {
    text[at..].find('\n').map_or(text.len(), |rest| at + rest)
}

/// True for `type alias A = { ... }` (including parenthesized record types),
/// which makes a constructor `A`. An alias of an extensible record makes none.
pub(crate) fn is_closed_record_alias(node: Node) -> bool {
    let Some(mut expression) = node.child_by_field_name("typeExpression") else {
        return false;
    };
    loop {
        match expression.kind() {
            "record_type" => return expression.child_by_field_name("baseRecord").is_none(),
            "type_expression" | "tuple_type" => {
                let mut cursor = expression.walk();
                let mut parts = expression
                    .named_children(&mut cursor)
                    .filter(|c| !matches!(c.kind(), "line_comment" | "block_comment"));
                let Some(first) = parts.next() else {
                    return false;
                };
                if parts.next().is_some() {
                    return false;
                }
                expression = first;
            }
            _ => return false,
        }
    }
}

/// The top-level declaration that a node stands in
pub(crate) fn declaration_of(node: Node) -> Node {
    std::iter::successors(Some(node), |below| {
        below.parent().filter(|parent| parent.kind() != "file")
    })
    .last()
    .unwrap_or(node)
}

pub(crate) fn child_of_kind<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    let found = node
        .children(&mut cursor)
        .find(|child| child.kind() == kind);
    found
}

fn push_located(
    matches: &mut Vec<LocatedDeclaration>,
    node: Node,
    kind: &'static str,
    container: Option<String>,
) {
    let start = node.start_position();
    let entry = LocatedDeclaration {
        line: start.row as u32,
        character: start.column as u32,
        kind,
        container,
    };
    if !matches.contains(&entry) {
        matches.push(entry);
    }
}

fn collect_record_fields(
    node: Node,
    source: &str,
    name: &str,
    container: &str,
    matches: &mut Vec<LocatedDeclaration>,
) {
    if node.kind() == "field_type" {
        if let Some(id) = node
            .child_by_field_name("name")
            .filter(|id| &source[id.byte_range()] == name)
        {
            push_located(matches, id, "field", Some(container.to_string()));
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_record_fields(child, source, name, container, matches);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unread_lines(source: &str) -> Vec<(u32, u32)> {
        let parser = ElmParser::new();
        let tree = parser.parse(source).unwrap();
        parser
            .unread_ranges(&tree)
            .iter()
            .map(|range| (range.start.line, range.end.line))
            .collect()
    }

    #[test]
    fn test_a_file_that_the_parser_reads_has_no_unread_stretch() {
        let source = "module Main exposing (..)\n\n\none : Int\none =\n    1\n\n\ntwo =\n    2\n";
        assert_eq!(unread_lines(source), vec![]);
    }

    #[test]
    fn test_a_declaration_with_a_syntax_error_is_an_unread_stretch() {
        let source =
            "module Main exposing (..)\n\n\none =\n    1\n\n\ntwo =\n    let\n\n\nthree =\n    3\n";
        let unread = unread_lines(source);
        assert!(!unread.is_empty());
        // The first declaration lies above the error and is read
        assert!(unread.iter().all(|(start, _)| *start >= 7), "{:?}", unread);
    }

    #[test]
    fn test_a_layout_that_the_grammar_does_not_know_is_an_unread_stretch() {
        // Elm accepts a top-level value named `infix`, which tree-sitter-elm fails to parse
        let source = "module Main exposing (..)\n\n\ninfix =\n    1\n\n\ntwo =\n    2\n";
        let unread = unread_lines(source);
        assert_eq!(
            unread.first().map(|(start, _)| *start),
            Some(3),
            "{:?}",
            unread
        );
    }

    #[test]
    fn test_locate_declarations_handles_multiline_types_fields_containers_and_comments() {
        let source = "\
module Demo exposing (..)

-- type Fake = Fake

type
    Msg appMsg
    = Alpha
    | Beta

type Box = Box Int

type alias First =
    { count : Int
    , label : String
    }

type alias Second =
    { count : Float }

helper : Int -> Int
helper x =
    x
";
        let parser = ElmParser::new();
        let tree = parser.parse(source).unwrap();
        let kinds = |ks: &[&str]| ks.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        // Multi-line custom type and its variant
        let msg = parser.locate_declarations(&tree, source, "Msg", &kinds(&["type"]), None);
        assert_eq!(msg.len(), 1);
        assert_eq!((msg[0].line, msg[0].character), (5, 4));

        let alpha = parser.locate_declarations(&tree, source, "Alpha", &kinds(&["variant"]), None);
        assert_eq!(alpha.len(), 1);
        assert_eq!(alpha[0].container.as_deref(), Some("Msg"));
        assert_eq!(alpha[0].line, 6);

        // Same-named type and variant disambiguated by kind
        let both = parser.locate_declarations(&tree, source, "Box", &kinds(&["type", "variant"]), None);
        assert_eq!(both.len(), 2);
        let only_type = parser.locate_declarations(&tree, source, "Box", &kinds(&["type"]), None);
        assert_eq!(only_type.len(), 1);
        assert_eq!(only_type[0].kind, "type");

        // Record fields disambiguated by container type alias
        let all_count = parser.locate_declarations(&tree, source, "count", &kinds(&["field"]), None);
        assert_eq!(all_count.len(), 2);
        let first_count = parser.locate_declarations(&tree, source, "count", &kinds(&["field"]), Some("First"));
        assert_eq!(first_count.len(), 1);
        assert_eq!(first_count[0].container.as_deref(), Some("First"));

        // Function and comment-ignored fake
        let helper = parser.locate_declarations(&tree, source, "helper", &kinds(&["function"]), None);
        assert_eq!(helper.len(), 1);
        assert_eq!(helper[0].line, 20);
        let fake = parser.locate_declarations(&tree, source, "Fake", &kinds(&["type", "variant"]), None);
        assert!(fake.is_empty());
    }

    #[test]
    fn a_field_of_a_record_in_a_variant_is_found_by_the_type_or_the_variant() {
        let source = "module Page exposing (Page, title)\n\n\ntype Page\n    = Loaded { count : Int, title : String }\n    | Failed { title : String }\n\n\ntitle (Loaded page) =\n    page.title\n";
        let parser = ElmParser::new();
        let tree = parser.parse(source).unwrap();
        let found = |name: &str, kinds: &[&str], container: Option<&str>| {
            let kinds: Vec<String> = kinds.iter().map(|kind| kind.to_string()).collect();
            let found = parser.locate_declarations(&tree, source, name, &kinds, container);
            let told = found.into_iter().map(|it| {
                let holder = it.container.unwrap_or_default();
                format!("{}:{} {} {holder}", it.line, it.character, it.kind)
            });
            told.collect::<Vec<_>>()
        };
        let any = ["function", "field"];
        for container in [None, Some("Page"), Some("Loaded")] {
            assert_eq!(found("count", &any, container), ["4:15 field Loaded"]);
        }
        assert!(found("count", &any, Some("Failed")).is_empty());
        let both = ["4:28 field Loaded", "5:15 field Failed"];
        assert_eq!(found("title", &["field"], None), both);
        assert_eq!(found("title", &any, Some("Page")), both);
        assert_eq!(found("title", &any, Some("Failed")), ["5:15 field Failed"]);
        // Without a word about the type the function is meant
        assert_eq!(found("title", &any, None), ["8:0 function "]);
    }

    #[test]
    fn test_tree_cache_lru_byte_budget_and_staleness_guard() {
        let parser = ElmParser::new();
        let a_src: Arc<str> = Arc::from("module A exposing (a)\na = 1\n");
        let b_src: Arc<str> = Arc::from("module B exposing (b)\nb = 2\n");
        let c_src: Arc<str> = Arc::from("module C exposing (c)\nc = 3\n");
        let a_tree = Arc::new(parser.parse(&a_src).unwrap());
        let b_tree = Arc::new(parser.parse(&b_src).unwrap());
        let c_tree = Arc::new(parser.parse(&c_src).unwrap());

        // Budget fits two files (~28 bytes each), not three
        let (max_bytes, max_entries) = (64, 16);
        let mut cache = TreeCache::default();
        cache.insert_with_limits("file:///A.elm".into(), Arc::clone(&a_src), Arc::clone(&a_tree), max_bytes, max_entries);
        cache.insert_with_limits("file:///B.elm".into(), Arc::clone(&b_src), Arc::clone(&b_tree), max_bytes, max_entries);
        // Touch A so B becomes least recently used
        assert!(cache.get("file:///A.elm", &a_src).is_some());
        cache.insert_with_limits("file:///C.elm".into(), Arc::clone(&c_src), Arc::clone(&c_tree), max_bytes, max_entries);
        assert!(cache.get("file:///A.elm", &a_src).is_some());
        assert!(cache.get("file:///C.elm", &c_src).is_some());
        assert!(cache.get("file:///B.elm", &b_src).is_none(), "B should have been evicted by byte budget");

        // Updated content (different Arc<str>) must never hit a stale cached tree
        let a_new: Arc<str> = Arc::from("module A exposing (a)\na = 99\n");
        assert!(cache.get("file:///A.elm", &a_new).is_none());

        // Oversized file is skipped without corrupting total_source_bytes
        let huge: Arc<str> = Arc::from("module H exposing (..)\n".repeat(10));
        let huge_tree = Arc::new(parser.parse(&huge).unwrap());
        cache.insert_with_limits("file:///H.elm".into(), Arc::clone(&huge), huge_tree, max_bytes, max_entries);
        assert!(cache.get("file:///H.elm", &huge).is_none());
        assert!(cache.total_source_bytes <= max_bytes);

        // Touching the sole cached entry must not orphan it from LRU eviction
        let mut tight = TreeCache::default();
        let tight_bytes = 40;
        tight.insert_with_limits("file:///A.elm".into(), Arc::clone(&a_src), Arc::clone(&a_tree), tight_bytes, 1);
        assert!(tight.get("file:///A.elm", &a_src).is_some());
        tight.insert_with_limits("file:///B.elm".into(), Arc::clone(&b_src), Arc::clone(&b_tree), tight_bytes, 1);
        assert_eq!(tight.map.len(), 1);
        assert!(tight.total_source_bytes <= tight_bytes);
        assert!(tight.get("file:///A.elm", &a_src).is_none(), "A must be evicted after single-entry get");
        tight.insert_with_limits("file:///C.elm".into(), Arc::clone(&c_src), Arc::clone(&c_tree), tight_bytes, 1);
        assert_eq!(tight.map.len(), 1);
        assert!(tight.total_source_bytes <= tight_bytes);
        assert!(tight.get("file:///C.elm", &c_src).is_some());

        // Same check when two entries fit before eviction triggers
        let mut pair_cache = TreeCache::default();
        pair_cache.insert_with_limits("file:///A.elm".into(), Arc::clone(&a_src), Arc::clone(&a_tree), 60, 2);
        assert!(pair_cache.get("file:///A.elm", &a_src).is_some());
        pair_cache.insert_with_limits("file:///B.elm".into(), Arc::clone(&b_src), Arc::clone(&b_tree), 60, 2);
        pair_cache.insert_with_limits("file:///C.elm".into(), Arc::clone(&c_src), Arc::clone(&c_tree), 60, 2);
        assert_eq!(pair_cache.map.len(), 2);
        assert!(pair_cache.total_source_bytes <= 60);
        assert!(pair_cache.get("file:///A.elm", &a_src).is_none(), "A must be evicted first");
        assert!(pair_cache.get("file:///B.elm", &b_src).is_some());
        assert!(pair_cache.get("file:///C.elm", &c_src).is_some());
    }
}
