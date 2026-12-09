use tower_lsp::lsp_types::*;
use tree_sitter::{Language, Parser, Tree};

use crate::document::{ElmSymbol, VariantInfo};

fn elm_language() -> Language {
    tree_sitter_elm::LANGUAGE.into()
}

/// Parse Elm source with a parser of its own, so that any thread can call it
pub fn parse_elm(source: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&elm_language()).ok()?;
    parser.parse(source, None)
}

pub struct ElmParser {
    _parser: Parser,
}

impl ElmParser {
    pub fn new() -> Self {
        let mut parser = Parser::new();
        parser
            .set_language(&elm_language())
            .expect("Failed to load Elm grammar");
        Self { _parser: parser }
    }

    pub fn parse(&self, source: &str) -> Option<Tree> {
        parse_elm(source)
    }

    pub fn extract_symbols(&self, tree: &Tree, source: &str) -> Vec<ElmSymbol> {
        let mut symbols = Vec::new();
        let root = tree.root_node();

        // First pass: collect type annotations (they're siblings to value_declaration)
        // Store (signature_text, name_range) where name_range is the range of the function name in the annotation
        let mut type_annotations: std::collections::HashMap<String, (String, Range)> =
            std::collections::HashMap::new();
        let mut cursor = root.walk();
        for child in root.children(&mut cursor) {
            if child.kind() == "type_annotation" {
                if let Some((name, sig, name_range)) = self.parse_type_annotation(child, source) {
                    type_annotations.insert(name, (sig, name_range));
                }
            }
        }

        // Second pass: extract all symbols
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
            .map(|child| self.node_to_range(child))
            .collect()
    }

    fn parse_type_annotation(
        &self,
        node: tree_sitter::Node,
        source: &str,
    ) -> Option<(String, String, Range)> {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "lower_case_identifier" {
                let name = self.node_text(child, source).to_string();
                let sig = self.node_text(node, source).to_string();
                let name_range = self.node_to_range(child);
                return Some((name, sig, name_range));
            }
        }
        None
    }

    fn walk_node(
        &self,
        node: tree_sitter::Node,
        source: &str,
        symbols: &mut Vec<ElmSymbol>,
        type_annotations: &std::collections::HashMap<String, (String, Range)>,
    ) {
        match node.kind() {
            "value_declaration" => {
                if let Some(symbol) = self.parse_value_declaration(node, source, type_annotations) {
                    symbols.push(symbol);
                }
            }
            "type_declaration" => {
                if let Some(symbol) = self.parse_type_declaration(node, source) {
                    symbols.push(symbol);
                }
            }
            "type_alias_declaration" => {
                if let Some(symbol) = self.parse_type_alias_declaration(node, source) {
                    symbols.push(symbol);
                }
            }
            "port_annotation" => {
                if let Some(symbol) = self.parse_port_annotation(node, source) {
                    symbols.push(symbol);
                }
            }
            _ => {}
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.walk_node(child, source, symbols, type_annotations);
        }
    }

    fn parse_value_declaration(
        &self,
        node: tree_sitter::Node,
        source: &str,
        type_annotations: &std::collections::HashMap<String, (String, Range)>,
    ) -> Option<ElmSymbol> {
        let mut name = None;
        let mut name_range = None;

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "function_declaration_left" {
                if let Some(name_node) = child.child(0) {
                    name = Some(self.node_text(name_node, source).to_string());
                    name_range = Some(self.node_to_range(name_node));
                }
            }
        }

        let name = name?;
        // Use the full node range so contains_position works for finding enclosing functions
        let mut full_range = self.node_to_range(node);

        // Look up the type annotation from the pre-collected map
        let (signature, type_annotation_range) = match type_annotations.get(&name) {
            Some((sig, range)) => (Some(sig.clone()), Some(*range)),
            None => (None, None),
        };

        // Extend range to include type annotation if present (for CodeLens positioning)
        if let Some(ta_range) = type_annotation_range {
            full_range.start = ta_range.start;
        }

        let mut symbol = ElmSymbol::new(name, SymbolKind::FUNCTION, full_range);
        symbol.signature = signature;
        symbol.definition_range = name_range;
        symbol.type_annotation_range = type_annotation_range;

        Some(symbol)
    }

    fn parse_type_declaration(&self, node: tree_sitter::Node, source: &str) -> Option<ElmSymbol> {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "upper_case_identifier" {
                let name = self.node_text(child, source).to_string();
                let name_range = self.node_to_range(child);
                let full_range = self.node_to_range(node);
                let mut symbol = ElmSymbol::new(name, SymbolKind::ENUM, full_range);
                // definition_range is just the identifier name (for renaming)
                symbol.definition_range = Some(name_range);
                symbol.signature = Some(self.node_text(node, source).to_string());

                self.extract_type_constructors(node, source, &mut symbol);

                return Some(symbol);
            }
        }
        None
    }

    fn extract_type_constructors(
        &self,
        node: tree_sitter::Node,
        source: &str,
        parent_symbol: &mut ElmSymbol,
    ) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "union_variant" {
                if let Some(name_node) = child.child(0) {
                    let name = self.node_text(name_node, source).to_string();
                    let range = self.node_to_range(name_node);
                    let full_range = self.node_to_range(child);
                    parent_symbol.variants.push(VariantInfo {
                        name,
                        range,
                        full_range,
                    });
                }
            }
        }
    }

    fn parse_type_alias_declaration(
        &self,
        node: tree_sitter::Node,
        source: &str,
    ) -> Option<ElmSymbol> {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "upper_case_identifier" {
                let name = self.node_text(child, source).to_string();
                let name_range = self.node_to_range(child);
                let full_range = self.node_to_range(node);
                let mut symbol = ElmSymbol::new(name, SymbolKind::STRUCT, full_range);
                // definition_range is just the identifier name (for renaming)
                symbol.definition_range = Some(name_range);
                symbol.signature = Some(self.node_text(node, source).to_string());
                return Some(symbol);
            }
        }
        None
    }

    fn parse_port_annotation(&self, node: tree_sitter::Node, source: &str) -> Option<ElmSymbol> {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "lower_case_identifier" {
                let name = self.node_text(child, source).to_string();
                let name_range = self.node_to_range(child);
                let full_range = self.node_to_range(node);
                let mut symbol = ElmSymbol::new(name, SymbolKind::INTERFACE, full_range);
                // definition_range is just the identifier name (for renaming)
                symbol.definition_range = Some(name_range);
                symbol.signature = Some(self.node_text(node, source).to_string());
                return Some(symbol);
            }
        }
        None
    }

    fn node_text<'a>(&self, node: tree_sitter::Node, source: &'a str) -> &'a str {
        &source[node.byte_range()]
    }

    pub(crate) fn node_to_range(&self, node: tree_sitter::Node) -> Range {
        let start = node.start_position();
        let end = node.end_position();
        Range {
            start: Position::new(start.row as u32, start.column as u32),
            end: Position::new(end.row as u32, end.column as u32),
        }
    }
}

impl Default for ElmParser {
    fn default() -> Self {
        Self::new()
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
}
