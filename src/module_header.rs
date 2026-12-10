//! What the header of a module says: its name, what it exposes and what it
//! imports. Read from the syntax tree alone, so the index, the type checker
//! and the inference all read it the same way.

use tree_sitter::{Node, Tree};

#[derive(Debug, Clone)]
pub struct ImportInfo {
    pub module_name: String,
    pub alias: Option<String>,
    pub exposing: ExposingInfo,
}

#[derive(Debug, Clone)]
pub enum ExposingInfo {
    All,
    /// The names in the list, a type that exposes its variants as `Type(..)`
    /// and an operator in its parentheses, as `(|.)`
    Explicit(Vec<String>),
}

impl ExposingInfo {
    /// Whether the value `name` is in the list
    pub fn exposes_value(&self, name: &str) -> bool {
        match self {
            ExposingInfo::All => true,
            ExposingInfo::Explicit(names) => names.iter().any(|n| n == name),
        }
    }

    /// Whether the type `name` is in the list, with its variants or without
    pub fn exposes_type(&self, name: &str) -> bool {
        match self {
            ExposingInfo::All => true,
            ExposingInfo::Explicit(names) => names
                .iter()
                .any(|n| n == name || n.strip_suffix("(..)") == Some(name)),
        }
    }
}

/// The top-level declaration of the module, if the file has one
fn module_declaration(tree: &Tree) -> Option<Node<'_>> {
    let root = tree.root_node();
    let mut cursor = root.walk();
    let declaration = root
        .children(&mut cursor)
        .find(|child| child.kind() == "module_declaration");
    declaration
}

/// The name that the module declares
pub fn module_name(tree: &Tree, source: &str) -> Option<String> {
    let declaration = module_declaration(tree)?;
    let mut cursor = declaration.walk();
    let name = declaration
        .children(&mut cursor)
        .find(|child| child.kind() == "upper_case_qid")
        .map(|name| source[name.byte_range()].to_string());
    name
}

/// The name that the module declares, read from the text of its first
/// line that is not a comment: `module Name`, `port module Name` or
/// `effect module Name`. None where the text starts otherwise, which only the
/// syntax tree tells.
pub fn module_name_in_text(source: &str) -> Option<&str> {
    let mut rest = source;
    loop {
        rest = rest.trim_start();
        if let Some(comment) = rest.strip_prefix("{-") {
            rest = &comment[comment.find("-}")? + 2..];
        } else if rest.starts_with("--") {
            rest = &rest[rest.find('\n')?..];
        } else {
            break;
        }
    }
    let rest = rest
        .strip_prefix("port ")
        .or_else(|| rest.strip_prefix("effect "))
        .unwrap_or(rest);
    let rest = rest.strip_prefix("module")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start();
    let length = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
        .unwrap_or(rest.len());
    let name = &rest[..length];
    name.starts_with(char::is_uppercase).then_some(name)
}

/// What the module exposes
pub fn exposing(tree: &Tree, source: &str) -> ExposingInfo {
    let Some(declaration) = module_declaration(tree) else {
        return ExposingInfo::Explicit(Vec::new());
    };
    let mut cursor = declaration.walk();
    let list = declaration
        .children(&mut cursor)
        .find(|child| child.kind() == "exposing_list");
    list.map_or(ExposingInfo::Explicit(Vec::new()), |list| {
        parse_exposing_list(list, source)
    })
}

/// The imports that every module has without writing them
pub fn default_imports() -> Vec<ImportInfo> {
    let import = |module: &str, alias: Option<&str>, items: &[&str]| ImportInfo {
        module_name: module.to_string(),
        alias: alias.map(str::to_string),
        exposing: ExposingInfo::Explicit(items.iter().map(|item| item.to_string()).collect()),
    };
    vec![
        ImportInfo {
            module_name: "Basics".to_string(),
            alias: None,
            exposing: ExposingInfo::All,
        },
        import("List", None, &["List", "(::)"]),
        import("Maybe", None, &["Maybe(..)"]),
        import("Result", None, &["Result(..)"]),
        import("String", None, &["String"]),
        import("Char", None, &["Char"]),
        import("Tuple", None, &[]),
        import("Debug", None, &[]),
        import("Platform", None, &["Program"]),
        import("Platform.Cmd", Some("Cmd"), &["Cmd"]),
        import("Platform.Sub", Some("Sub"), &["Sub"]),
    ]
}

/// The imports of the module, in the order it writes them
pub fn imports(tree: &Tree, source: &str) -> Vec<ImportInfo> {
    let mut imports = Vec::new();
    let root = tree.root_node();
    let mut cursor = root.walk();

    for child in root.children(&mut cursor) {
        if child.kind() == "import_clause" {
            let mut module_name = None;
            let mut alias = None;
            let mut exposing = ExposingInfo::Explicit(Vec::new());

            let mut inner_cursor = child.walk();
            for inner_child in child.children(&mut inner_cursor) {
                match inner_child.kind() {
                    "upper_case_qid" => {
                        module_name = Some(source[inner_child.byte_range()].to_string());
                    }
                    "as_clause" => {
                        let mut as_cursor = inner_child.walk();
                        for as_child in inner_child.children(&mut as_cursor) {
                            if as_child.kind() == "upper_case_identifier" {
                                alias = Some(source[as_child.byte_range()].to_string());
                            }
                        }
                    }
                    "exposing_list" => {
                        exposing = parse_exposing_list(inner_child, source);
                    }
                    _ => {}
                }
            }

            if let Some(name) = module_name {
                imports.push(ImportInfo {
                    module_name: name,
                    alias,
                    exposing,
                });
            }
        }
    }

    imports
}

fn parse_exposing_list(node: Node, source: &str) -> ExposingInfo {
    let mut cursor = node.walk();
    let mut exposed = Vec::new();

    for child in node.children(&mut cursor) {
        match child.kind() {
            "double_dot" => return ExposingInfo::All,
            "exposed_value" => {
                let mut inner_cursor = child.walk();
                for inner_child in child.children(&mut inner_cursor) {
                    if inner_child.kind() == "lower_case_identifier" {
                        exposed.push(source[inner_child.byte_range()].to_string());
                    }
                }
            }
            "exposed_operator" => {
                if let Some(operator) = child.child_by_field_name("operator") {
                    exposed.push(format!("({})", &source[operator.byte_range()]));
                }
            }
            "exposed_type" => {
                // Capture the full exposed type including (..) if present
                // e.g., "EventType(..)" should be stored as "EventType(..)"
                let mut type_name = String::new();
                let mut has_all_constructors = false;
                let mut inner_cursor = child.walk();
                for inner_child in child.children(&mut inner_cursor) {
                    match inner_child.kind() {
                        "upper_case_identifier" => {
                            type_name = source[inner_child.byte_range()].to_string();
                        }
                        "exposed_union_constructors" => {
                            // Check if it's (..) meaning all constructors
                            let text = &source[inner_child.byte_range()];
                            if text.contains("..") {
                                has_all_constructors = true;
                            }
                        }
                        _ => {}
                    }
                }
                if !type_name.is_empty() {
                    if has_all_constructors {
                        exposed.push(format!("{}(..)", type_name));
                    } else {
                        exposed.push(type_name);
                    }
                }
            }
            _ => {}
        }
    }

    ExposingInfo::Explicit(exposed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_the_module_name_is_read_from_the_text_of_its_first_line() {
        assert_eq!(
            module_name_in_text("module Page.Home exposing (..)\n"),
            Some("Page.Home")
        );
        assert_eq!(
            module_name_in_text("port module Ports exposing (..)"),
            Some("Ports")
        );
        assert_eq!(
            module_name_in_text(
                "{- a\nmodule Wrong -}\n-- module Wrong\n\nmodule Right\n    exposing (..)"
            ),
            Some("Right")
        );
        assert_eq!(module_name_in_text("modules Wrong"), None);
        assert_eq!(module_name_in_text("x = 1"), None);
    }
}
