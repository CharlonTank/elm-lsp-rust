//! The declarations of a file by their names, for the tools that take a name
//! where the language server takes a position

use serde::Serialize;
use tree_sitter::{Node, Tree};

/// A declaration of a file: where its name starts, what it declares, and the
/// type that holds it, for a variant or a field
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Declaration {
    /// 0-indexed
    pub line: u32,
    /// 0-indexed, in UTF-8 bytes, as the language server counts columns
    pub character: u32,
    /// `function`, `type`, `variant` or `field`
    pub kind: &'static str,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub type_name: Option<String>,
}

/// The declarations of `name` in a file: its functions and ports, its custom
/// types and type aliases, the variants of its custom types and the fields of
/// the records of its type aliases. Only those of `kinds`, or of every kind
/// when it is empty. Given `type_name`, only what that type declares: its
/// variants, its fields or itself.
pub fn declarations(
    tree: &Tree,
    source: &str,
    name: &str,
    kinds: &[String],
    type_name: Option<&str>,
) -> Vec<Declaration> {
    let wanted = |kind: &str| kinds.is_empty() || kinds.iter().any(|k| k == kind);
    let named = |node: &Node| &source[node.byte_range()] == name;
    let mut found = Vec::new();
    let mut add = |node: Node, kind: &'static str, owner: Option<&str>| {
        let start = node.start_position();
        found.push(Declaration {
            line: start.row as u32,
            character: start.column as u32,
            kind,
            type_name: owner.map(str::to_string),
        });
    };

    let root = tree.root_node();
    let mut cursor = root.walk();
    for declaration in root.children(&mut cursor) {
        match declaration.kind() {
            "value_declaration" | "port_annotation"
                if type_name.is_none() && wanted("function") =>
            {
                let name_node = if declaration.kind() == "value_declaration" {
                    child_of_kind(declaration, "function_declaration_left")
                        .and_then(|left| left.child(0))
                } else {
                    child_of_kind(declaration, "lower_case_identifier")
                };
                if let Some(node) = name_node.filter(named) {
                    add(node, "function", None);
                }
            }
            "type_declaration" | "type_alias_declaration" => {
                let Some(type_node) = declaration.child_by_field_name("name") else {
                    continue;
                };
                let declared = &source[type_node.byte_range()];
                if type_name.is_some_and(|owner| owner != declared) {
                    continue;
                }
                if wanted("type") && named(&type_node) {
                    add(type_node, "type", None);
                }
                if declaration.kind() == "type_declaration" && wanted("variant") {
                    let mut variants = declaration.walk();
                    for variant in declaration.children(&mut variants) {
                        if let Some(node) = (variant.kind() == "union_variant")
                            .then(|| variant.child(0))
                            .flatten()
                            .filter(named)
                        {
                            add(node, "variant", Some(declared));
                        }
                    }
                }
                if declaration.kind() == "type_alias_declaration" && wanted("field") {
                    // The fields of the record, and of the records within it
                    let mut stack = vec![declaration];
                    while let Some(node) = stack.pop() {
                        if let Some(field) = (node.kind() == "field_type")
                            .then(|| node.child_by_field_name("name"))
                            .flatten()
                            .filter(named)
                        {
                            add(field, "field", Some(declared));
                        }
                        let mut children = node.walk();
                        let mut below: Vec<Node> = node.children(&mut children).collect();
                        below.reverse();
                        stack.extend(below);
                    }
                }
            }
            _ => {}
        }
    }
    found
}

fn child_of_kind<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    let found = node
        .children(&mut cursor)
        .find(|child| child.kind() == kind);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "port module Shapes exposing (..)


type Shape
    = Circle Float
    | Square { side : Float }


type alias Box =
    { side : Float
    , label : { side : String }
    }


type alias Label =
    { side : String
    }


area : Shape -> Float
area shape =
    let
        side =
            1
    in
    side


port side : Float -> Cmd msg
";

    fn found(
        name: &str,
        kinds: &[&str],
        type_name: Option<&str>,
    ) -> Vec<(u32, u32, &'static str, Option<String>)> {
        let tree = crate::parser::parse_elm(SOURCE).unwrap();
        let kinds: Vec<String> = kinds.iter().map(|kind| kind.to_string()).collect();
        declarations(&tree, SOURCE, name, &kinds, type_name)
            .into_iter()
            .map(|d| (d.line, d.character, d.kind, d.type_name))
            .collect()
    }

    #[test]
    fn test_a_name_is_found_among_the_declarations_of_each_kind() {
        assert_eq!(found("Shape", &[], None), vec![(3, 5, "type", None)]);
        assert_eq!(
            found("Square", &[], None),
            vec![(5, 6, "variant", Some("Shape".to_string()))]
        );
        assert_eq!(found("area", &[], None), vec![(20, 0, "function", None)]);
        // A field of a record within a record is a field of the alias, and a
        // name of a `let` or a field of a variant's record is no declaration
        let box_ = Some("Box".to_string());
        let label = Some("Label".to_string());
        assert_eq!(
            found("side", &[], None),
            vec![
                (9, 6, "field", box_.clone()),
                (10, 16, "field", box_.clone()),
                (15, 6, "field", label.clone()),
                (28, 5, "function", None)
            ]
        );
        assert_eq!(
            found("side", &["field"], Some("Label")),
            vec![(15, 6, "field", label)]
        );
        assert_eq!(
            found("side", &["function"], None),
            vec![(28, 5, "function", None)]
        );
        assert_eq!(found("Box", &["variant"], None), vec![]);
    }
}
