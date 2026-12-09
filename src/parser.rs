use serde::Serialize;
use std::collections::HashMap;
use tower_lsp::lsp_types::*;
use tree_sitter::{Node, Parser, Tree};

use crate::document::{ElmSymbol, VariantInfo};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_elm::LANGUAGE.into())
            .ok()?;
        parser.parse(source, None)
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

        self.walk_node(root, source, &mut symbols, &type_annotations);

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
                    if container.is_some_and(|c| c != type_name) {
                        continue;
                    }
                    if want_type && type_name == name {
                        push_located(&mut matches, type_id, "type", None);
                    }
                    if want_variant {
                        let mut vc = child.walk();
                        for variant in child.children(&mut vc).filter(|n| n.kind() == "union_variant")
                        {
                            if let Some(vid) = variant
                                .child(0)
                                .filter(|id| &source[id.byte_range()] == name)
                            {
                                push_located(
                                    &mut matches,
                                    vid,
                                    "variant",
                                    Some(type_name.to_string()),
                                );
                            }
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
        matches
    }

    fn walk_node(
        &self,
        node: Node,
        source: &str,
        symbols: &mut Vec<ElmSymbol>,
        type_annotations: &HashMap<&str, Range>,
    ) {
        let declared =
            match node.kind() {
                "value_declaration" => child_of_kind(node, "function_declaration_left")
                    .and_then(|left| left.child(0))
                    .map(|name| (name, SymbolKind::FUNCTION)),
                "type_declaration" => child_of_kind(node, "upper_case_identifier")
                    .map(|name| (name, SymbolKind::ENUM)),
                "type_alias_declaration" => child_of_kind(node, "upper_case_identifier")
                    .map(|name| (name, SymbolKind::STRUCT)),
                "port_annotation" => child_of_kind(node, "lower_case_identifier")
                    .map(|name| (name, SymbolKind::INTERFACE)),
                _ => None,
            };
        let mut cursor = node.walk();
        if let Some((name_node, kind)) = declared {
            let name = &source[name_node.byte_range()];
            let mut range = range_of(node);
            let type_annotation_range = type_annotations
                .get(name)
                .copied()
                .filter(|_| kind == SymbolKind::FUNCTION);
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
            symbols.push(ElmSymbol {
                name: name.to_string(),
                kind,
                range,
                definition_range: range_of(name_node),
                type_annotation_range,
                variants,
            });
        }

        for child in node.children(&mut cursor) {
            self.walk_node(child, source, symbols, type_annotations);
        }
    }
}

pub(crate) fn range_of(node: Node) -> Range {
    let (start, end) = (node.start_position(), node.end_position());
    Range {
        start: Position::new(start.row as u32, start.column as u32),
        end: Position::new(end.row as u32, end.column as u32),
    }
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
    alias_name: &str,
    matches: &mut Vec<LocatedDeclaration>,
) {
    if node.kind() == "field_type" {
        if let Some(id) = node
            .child_by_field_name("name")
            .filter(|id| &source[id.byte_range()] == name)
        {
            push_located(matches, id, "field", Some(alias_name.to_string()));
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_record_fields(child, source, name, alias_name, matches);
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
        // The compiler accepts a case in parentheses that close on the line of its last branch
        let source = "module Main exposing (..)\n\n\none n =\n    n\n        |> (\\p ->\n             case p of\n              1 -> 2\n              _ -> p)\n\n\ntwo =\n    2\n";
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
}
