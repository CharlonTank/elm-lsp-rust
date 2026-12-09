//! Where the variables that a pattern binds are seen.
//!
//! A pattern is bound by a `case` branch, a lambda, the parameters of a
//! function or a `let` declaration, and its variables are seen in that
//! branch, that lambda, that function or that whole `let`. Elm lets no
//! binding hide another, not even a declaration at the top of the module, so
//! every name used there without a qualifier is the pattern's variable where
//! the pattern binds that name.

use tree_sitter::Node;

/// The nodes that bind the variables of the patterns right below them
pub const BINDERS: [&str; 4] = [
    "case_of_branch",
    "anonymous_function_expr",
    "function_declaration_left",
    "value_declaration",
];

/// The whole pattern that `part` belongs to, and the node that binds it
pub fn binding_pattern(part: Node) -> Option<(Node, Node)> {
    let mut root = part;
    while let Some(parent) = root.parent() {
        if BINDERS.contains(&parent.kind()) {
            return Some((root, parent));
        }
        root = parent;
    }
    None
}

/// The part of the tree where the variables of the pattern that `part`
/// belongs to are seen
pub fn pattern_scope(part: Node) -> Option<Node> {
    let (_, binder) = binding_pattern(part)?;
    match binder.kind() {
        "function_declaration_left" => binder.parent(),
        // A declaration of a `let` that takes a pattern apart
        "value_declaration" => binder.parent(),
        _ => Some(binder),
    }
}

/// Whether `pattern` binds a variable called `name`
pub fn binds(pattern: Node, name: &str, source: &str) -> bool {
    if pattern.kind() == "lower_pattern" {
        return &source[pattern.byte_range()] == name;
    }
    let mut cursor = pattern.walk();
    let found = pattern
        .named_children(&mut cursor)
        .any(|child| binds(child, name, source));
    found
}

/// The parameters of a function, after its name
pub fn parameters(left: Node) -> Vec<Node> {
    let mut cursor = left.walk();
    let parameters = left
        .named_children(&mut cursor)
        .filter(|child| child.kind() != "lower_case_identifier")
        .collect();
    parameters
}

/// The name that a declaration of a function or a value declares, where it
/// takes no pattern apart
pub fn declared_name<'a>(declaration: Node, source: &'a str) -> Option<&'a str> {
    let left = declaration.child_by_field_name("functionDeclarationLeft")?;
    let name = left.named_child(0)?;
    Some(&source[name.byte_range()])
}

/// The uses of the variable `name` in `scope`, a value or the record of an
/// update written with that name alone
pub fn variable_uses<'a>(scope: Node<'a>, name: &str, source: &str) -> Vec<Node<'a>> {
    let mut uses = Vec::new();
    let mut pending = vec![scope];
    while let Some(node) = pending.pop() {
        if matches!(node.kind(), "value_expr" | "record_base_identifier")
            && &source[node.byte_range()] == name
        {
            uses.push(node);
            continue;
        }
        let mut cursor = node.walk();
        pending.extend(node.children(&mut cursor));
    }
    uses.sort_by_key(|node| node.start_byte());
    uses
}

/// Whether the pattern that `part` belongs to could not bind a variable
/// called `name`: a module's declaration, a binding around the pattern or in
/// its scope already has that name, or the scope uses another value of that
/// name
pub fn name_taken(part: Node, name: &str, source: &str) -> bool {
    let Some(scope) = pattern_scope(part) else {
        return true;
    };
    if !variable_uses(scope, name, source).is_empty() || binds_within(scope, name, source) {
        return true;
    }
    let mut ancestor = scope.parent();
    while let Some(node) = ancestor {
        if binds_here(node, name, source) {
            return true;
        }
        ancestor = node.parent();
    }
    false
}

/// Whether a binding in `scope`, at any depth, has the name `name`
fn binds_within(scope: Node, name: &str, source: &str) -> bool {
    let mut pending = vec![scope];
    while let Some(node) = pending.pop() {
        let named = match node.kind() {
            "lower_pattern" => &source[node.byte_range()] == name,
            "value_declaration" => declared_name(node, source) == Some(name),
            _ => false,
        };
        if named {
            return true;
        }
        let mut cursor = node.walk();
        pending.extend(node.children(&mut cursor));
    }
    false
}

/// Whether `node` binds the name `name` for all that it holds
fn binds_here(node: Node, name: &str, source: &str) -> bool {
    let mut cursor = node.walk();
    match node.kind() {
        "case_of_branch" => node
            .child_by_field_name("pattern")
            .is_some_and(|pattern| binds(pattern, name, source)),
        "anonymous_function_expr" => node
            .children_by_field_name("param", &mut cursor)
            .any(|param| binds(param, name, source)),
        "value_declaration" => node
            .child_by_field_name("functionDeclarationLeft")
            .is_some_and(|left| {
                parameters(left)
                    .into_iter()
                    .any(|param| binds(param, name, source))
            }),
        "let_in_expr" => node
            .children_by_field_name("valueDeclaration", &mut cursor)
            .any(|declaration| {
                declared_name(declaration, source) == Some(name)
                    || declaration
                        .child_by_field_name("pattern")
                        .is_some_and(|pattern| binds(pattern, name, source))
            }),
        "file" => node
            .children(&mut cursor)
            .any(|declaration| match declaration.kind() {
                "value_declaration" => declared_name(declaration, source) == Some(name),
                "port_annotation" => declaration
                    .child_by_field_name("name")
                    .is_some_and(|port| &source[port.byte_range()] == name),
                _ => false,
            }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_elm::LANGUAGE.into())
            .unwrap();
        parser.parse(source, None).unwrap()
    }

    /// The lower pattern called `name`
    fn pattern<'a>(tree: &'a tree_sitter::Tree, source: &str, name: &str) -> Node<'a> {
        let mut pending = vec![tree.root_node()];
        while let Some(node) = pending.pop() {
            if node.kind() == "lower_pattern" && &source[node.byte_range()] == name {
                return node;
            }
            let mut cursor = node.walk();
            pending.extend(node.children(&mut cursor));
        }
        panic!("no pattern {name}")
    }

    const SOURCE: &str = "module M exposing (..)\n\nheight =\n    1\n\n\nwide shape =\n    case shape of\n        Square { width } ->\n            width * 2\n\n        Circle size ->\n            size\n\n\ndouble size =\n    let\n        { depth } =\n            size\n\n        twice =\n            depth * 2\n    in\n    twice + depth\n";

    #[test]
    fn test_the_scope_of_a_pattern_is_its_branch_or_its_whole_let() {
        let tree = parse(SOURCE);
        let width = pattern(&tree, SOURCE, "width");
        let scope = pattern_scope(width).unwrap();
        assert_eq!(scope.kind(), "case_of_branch");
        let uses: Vec<_> = variable_uses(scope, "width", SOURCE)
            .iter()
            .map(|node| node.start_position().row)
            .collect();
        assert_eq!(uses, vec![9]);

        let depth = pattern(&tree, SOURCE, "depth");
        let scope = pattern_scope(depth).unwrap();
        assert_eq!(scope.kind(), "let_in_expr");
        let uses: Vec<_> = variable_uses(scope, "depth", SOURCE)
            .iter()
            .map(|node| node.start_position().row)
            .collect();
        assert_eq!(uses, vec![21, 23]);
    }

    #[test]
    fn test_a_name_is_taken_around_a_pattern_and_in_its_scope_only() {
        let tree = parse(SOURCE);
        let width = pattern(&tree, SOURCE, "width");
        assert!(
            name_taken(width, "height", SOURCE),
            "a declaration of the module"
        );
        assert!(name_taken(width, "shape", SOURCE), "a parameter around it");
        assert!(
            !name_taken(width, "size", SOURCE),
            "another branch's variable"
        );
        assert!(!name_taken(width, "breadth", SOURCE));
        let depth = pattern(&tree, SOURCE, "depth");
        assert!(
            name_taken(depth, "twice", SOURCE),
            "a declaration of its let"
        );
        assert!(
            name_taken(depth, "size", SOURCE),
            "a parameter of its function"
        );
    }
}
