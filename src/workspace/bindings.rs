//! Lexical binding resolution within a single Elm file: top-level declarations,
//! function parameters, pattern bindings (case/lambda/let), and `let` functions.

use tower_lsp::lsp_types::{Location, Position, Range, TextEdit, Url};
use tree_sitter::{Node, Point};

use super::Workspace;
use crate::parser::range_of;

/// The result of renaming a local binding (parameter, pattern variable, or `let` function).
pub struct LocalRename {
    pub old_name: String,
    pub edits: Result<Vec<TextEdit>, String>,
}

impl Workspace {
    /// Where the file at `uri` binds the value written at `position`, if bound in
    /// the same file (parameter, pattern variable, `let` function, or top-level
    /// declaration). Returns `None` for qualified names or external/imported names.
    pub fn local_definition(&self, uri: &Url, position: Position) -> Option<Range> {
        let (tree, source) = self.parse_uri(uri.as_str())?;
        let (binding, _) = binding_at_in(&tree, &source, position)?;
        Some(range_of(binding))
    }

    /// The binding and all uses of the local variable written at `position`
    /// (whether `position` is on the binder or on a use). Returns `None` for
    /// top-level declarations, whose uses may span other modules.
    pub fn local_references(&self, uri: &Url, position: Position) -> Option<Vec<Location>> {
        let (tree, source) = self.parse_uri(uri.as_str())?;
        let source = source.as_ref();
        let (binding, scope) = binding_at_in(&tree, source, position)?;
        if scope.kind() == "file" {
            return None;
        }
        let name = &source[binding.byte_range()];
        let mut ranges = vec![range_of(binding)];
        // Include type annotation of a `let` function
        if binding
            .parent()
            .is_some_and(|parent| parent.kind() == "function_declaration_left")
        {
            let mut cursor = scope.walk();
            for child in scope.children(&mut cursor) {
                if child.kind() == "type_annotation" {
                    if let Some(name_node) = child.child_by_field_name("name") {
                        if &source[name_node.byte_range()] == name {
                            ranges.push(range_of(name_node));
                        }
                    }
                }
            }
        }
        let mut stack = vec![scope];
        while let Some(node) = stack.pop() {
            let is_use = match node.kind() {
                "value_qid" => node.named_child_count() == 1,
                "record_base_identifier" => true,
                _ => false,
            };
            if is_use && &source[node.byte_range()] == name {
                if binding_of(node, source, name)
                    .is_some_and(|(found, _)| found.byte_range() == binding.byte_range())
                {
                    ranges.push(range_of(node));
                }
                continue;
            }
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
        }
        ranges.sort_by_key(|r| (r.start.line, r.start.character));
        ranges.dedup();
        Some(
            ranges
                .into_iter()
                .map(|r| Location::new(uri.clone(), r))
                .collect(),
        )
    }

    /// Rename a local binding (parameter, pattern variable, or `let` function)
    /// to `new_name`, including its uses and any `let` type annotation.
    /// Returns `None` for top-level declarations. Refuses record-pattern fields,
    /// shadowing, and bare-name capture.
    pub fn rename_local(
        &self,
        uri: &Url,
        position: Position,
        new_name: &str,
    ) -> Option<LocalRename> {
        let (tree, source) = self.parse_uri(uri.as_str())?;
        let source = source.as_ref();
        let (binding, scope) = binding_at_in(&tree, source, position)?;
        if scope.kind() == "file" {
            return None;
        }
        let old_name = source[binding.byte_range()].to_string();
        if old_name == new_name {
            return Some(LocalRename {
                old_name,
                edits: Ok(Vec::new()),
            });
        }
        let refuse = |reason: String| {
            Some(LocalRename {
                old_name: old_name.clone(),
                edits: Err(format!(
                    "Cannot rename `{}` to `{}`: {}",
                    old_name, new_name, reason
                )),
            })
        };
        let line = |node: Node| node.start_position().row + 1;

        if is_record_field(binding) {
            return refuse(format!(
                "`{}` is a field of a record pattern, whose name is the field's. Rename the field with elm_rename_field, or take the record apart in a `let`",
                old_name
            ));
        }
        if let Some((other, _)) = binding_of(binding, source, new_name) {
            return refuse(format!(
                "`{}` is bound already at line {}, where `{}` is seen, and a name may not shadow another",
                new_name,
                line(other),
                old_name
            ));
        }
        if let Some(other) = written_within(scope, source, new_name) {
            let reason = if is_binding_node(other) {
                format!(
                    "`{}` is bound at line {}, within what `{}` holds, and a name may not shadow another",
                    new_name,
                    line(other),
                    old_name
                )
            } else {
                format!(
                    "`{}` is used at line {}, within what `{}` holds, and would come to mean `{}`",
                    new_name,
                    line(other),
                    old_name,
                    old_name
                )
            };
            return refuse(reason);
        }

        let places: Vec<Range> = self
            .local_references(uri, position)?
            .into_iter()
            .map(|loc| loc.range)
            .collect();
        let edits = places
            .into_iter()
            .map(|range| TextEdit {
                range,
                new_text: new_name.to_string(),
            })
            .collect();
        Some(LocalRename {
            old_name,
            edits: Ok(edits),
        })
    }

}

/// Find the binding node and its introducing scope for the value written at `position`.
fn binding_at_in<'a>(
    tree: &'a tree_sitter::Tree,
    source: &str,
    position: Position,
) -> Option<(Node<'a>, Node<'a>)> {
    let point = Point::new(position.line as usize, position.character as usize);
    let node = node_at(tree.root_node(), point);
    let written = std::iter::successors(Some(node), |n| n.parent()).find(|n| {
        matches!(
            n.kind(),
            "value_qid" | "record_base_identifier" | "lower_pattern"
        ) || names_function(*n)
            || names_let_annotation(*n)
    })?;
    // A qualified name is never a local binding
    if written.kind() == "value_qid" && written.named_child_count() != 1 {
        return None;
    }
    // Ignore names inside module headers or import clauses
    if std::iter::successors(Some(written), |n| n.parent())
        .any(|n| matches!(n.kind(), "module_declaration" | "import_clause"))
    {
        return None;
    }
    let name = &source[written.byte_range()];
    binding_of(written, source, name)
}

/// Smallest AST node covering `point`, also handling cursor sitting immediately at a token's end.
pub(super) fn node_at<'t>(root: Node<'t>, point: Point) -> Node<'t> {
    if let Some(node) = root.descendant_for_point_range(point, point) {
        if node.child_count() == 0 {
            return node;
        }
    }
    if point.column > 0 {
        let before = Point::new(point.row, point.column - 1);
        if let Some(node) = root.descendant_for_point_range(before, before) {
            return node;
        }
    }
    root.descendant_for_point_range(point, point)
        .unwrap_or(root)
}

/// Find the innermost lexical binding for `name` visible at `node`, returning
/// `(binding_node, scope_node)`.
pub(super) fn binding_of<'t>(node: Node<'t>, source: &str, name: &str) -> Option<(Node<'t>, Node<'t>)> {
    for ancestor in std::iter::successors(Some(node), |n| n.parent()) {
        match ancestor.kind() {
            "case_of_branch" => {
                if let Some(pattern) = ancestor.child_by_field_name("pattern") {
                    if let Some(found) = bound_in_pattern(pattern, source, name) {
                        return Some((found, ancestor));
                    }
                }
            }
            "anonymous_function_expr" => {
                let mut cursor = ancestor.walk();
                for child in ancestor.children(&mut cursor) {
                    if child.kind() == "pattern" {
                        if let Some(found) = bound_in_pattern(child, source, name) {
                            return Some((found, ancestor));
                        }
                    }
                }
            }
            "value_declaration" => {
                if let Some(left) = ancestor.child_by_field_name("functionDeclarationLeft") {
                    let mut cursor = left.walk();
                    for child in left.named_children(&mut cursor).skip(1) {
                        if let Some(found) = bound_in_pattern(child, source, name) {
                            return Some((found, ancestor));
                        }
                    }
                }
            }
            "let_in_expr" => {
                let mut cursor = ancestor.walk();
                for child in ancestor.children(&mut cursor) {
                    if child.kind() == "value_declaration" {
                        if let Some(found) = value_declaration_binding(child, source, name) {
                            return Some((found, ancestor));
                        }
                    }
                }
            }
            "file" => {
                let mut cursor = ancestor.walk();
                for child in ancestor.children(&mut cursor) {
                    match child.kind() {
                        "value_declaration" => {
                            if let Some(found) = value_declaration_binding(child, source, name) {
                                return Some((found, ancestor));
                            }
                        }
                        "port_annotation" => {
                            if let Some(port_name) = child.child_by_field_name("name") {
                                if &source[port_name.byte_range()] == name {
                                    return Some((port_name, ancestor));
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// Binding introduced by a `value_declaration` (either a function name or a destructuring pattern).
fn value_declaration_binding<'t>(decl: Node<'t>, source: &str, name: &str) -> Option<Node<'t>> {
    if let Some(left) = decl.child_by_field_name("functionDeclarationLeft") {
        let fn_name = left.named_child(0)?;
        return (&source[fn_name.byte_range()] == name).then_some(fn_name);
    }
    if let Some(pattern) = decl.child_by_field_name("pattern") {
        return bound_in_pattern(pattern, source, name);
    }
    None
}

/// First `lower_pattern` node inside `pattern` that binds `name`.
fn bound_in_pattern<'t>(pattern: Node<'t>, source: &str, name: &str) -> Option<Node<'t>> {
    if pattern.kind() == "lower_pattern" {
        return (&source[pattern.byte_range()] == name).then_some(pattern);
    }
    let mut cursor = pattern.walk();
    let found = pattern
        .children(&mut cursor)
        .find_map(|child| bound_in_pattern(child, source, name));
    found
}

/// First node inside `scope` that binds `name` or references it as a bare value.
fn written_within<'t>(scope: Node<'t>, source: &str, name: &str) -> Option<Node<'t>> {
    let mut stack = vec![scope];
    while let Some(node) = stack.pop() {
        let writes = match node.kind() {
            "value_qid" => node.named_child_count() == 1,
            "record_base_identifier" | "lower_pattern" => true,
            "lower_case_identifier" => names_function(node),
            _ => false,
        };
        if writes && &source[node.byte_range()] == name {
            return Some(node);
        }
        let mut cursor = node.walk();
        let mut children: Vec<Node> = node.children(&mut cursor).collect();
        children.reverse();
        stack.extend(children);
    }
    None
}

fn is_binding_node(node: Node) -> bool {
    node.kind() == "lower_pattern" || names_function(node)
}

fn names_function(node: Node) -> bool {
    node.kind() == "lower_case_identifier"
        && node
            .parent()
            .is_some_and(|parent| parent.kind() == "function_declaration_left")
}

fn names_let_annotation(node: Node) -> bool {
    node.kind() == "lower_case_identifier"
        && node.parent().is_some_and(|parent| {
            parent.kind() == "type_annotation"
                && parent
                    .parent()
                    .is_some_and(|gp| gp.kind() == "let_in_expr")
        })
}

fn is_record_field(node: Node) -> bool {
    node.kind() == "lower_pattern"
        && node
            .parent()
            .is_some_and(|parent| parent.kind() == "record_pattern")
}

#[cfg(test)]
mod tests {
    use super::super::tests::create_test_workspace;
    use super::*;
    use std::fs;

    #[test]
    fn local_definition_references_and_rename_cover_params_patterns_and_let() {
        let (temp_dir, mut workspace) = create_test_workspace();
        let src = temp_dir.path().join("src");
        fs::write(
            src.join("Other.elm"),
            "module Other exposing (item)\n\nitem : Int\nitem = 99\n",
        )
        .unwrap();
        let main_path = src.join("Main.elm");
        fs::write(
            &main_path,
            concat!(
                "module Main exposing (compute)\n",
                "\n",
                "import Other exposing (item)\n",
                "\n",
                "compute : Int -> Int\n",
                "compute item =\n",
                "    let\n",
                "        step : Int -> Int\n",
                "        step n =\n",
                "            n + item\n",
                "    in\n",
                "    step item\n",
            ),
        )
        .unwrap();
        workspace.initialize().unwrap();
        let uri = Url::from_file_path(&main_path).unwrap();

        // Definition from use of `item` at line 9 (`n + item`) jumps to param at line 5, not Other.item
        let def = workspace
            .local_definition(&uri, Position::new(9, 16))
            .expect("local param definition");
        assert_eq!(def.start.line, 5);
        assert_eq!(def.start.character, 8);

        // References from use of `item` returns binder + 2 uses
        let refs = workspace
            .local_references(&uri, Position::new(9, 16))
            .expect("local param references");
        assert_eq!(refs.len(), 3);
        assert_eq!(refs[0].range.start.line, 5);
        assert_eq!(refs[1].range.start.line, 9);
        assert_eq!(refs[2].range.start.line, 11);

        // Rename `step` from its use at line 11 includes declaration, type annotation, and use
        let renamed = workspace
            .rename_local(&uri, Position::new(11, 5), "advance")
            .expect("let rename");
        assert_eq!(renamed.old_name, "step");
        let edits = renamed.edits.expect("valid rename");
        let lines: Vec<u32> = edits.iter().map(|e| e.range.start.line).collect();
        assert_eq!(lines, vec![7, 8, 11]);

        // Shadowing `item` (already in scope) is refused
        let clash = workspace
            .rename_local(&uri, Position::new(11, 5), "item")
            .expect("clash check");
        assert!(clash.edits.is_err());

        // Renaming `item` to `n` (bound inside scope) is refused
        let inner_clash = workspace
            .rename_local(&uri, Position::new(5, 9), "n")
            .expect("inner clash check");
        assert!(inner_clash.edits.is_err());
    }

    #[test]
    fn rename_local_refuses_record_pattern_field_and_bare_use_capture() {
        let (temp_dir, mut workspace) = create_test_workspace();
        let src = temp_dir.path().join("src");
        let main_path = src.join("Main.elm");
        fs::write(
            &main_path,
            concat!(
                "module Main exposing (f)\n",
                "\n",
                "f : { by : Int } -> Int -> Int\n",
                "f { by } count =\n",
                "    by + count + identity 1\n",
            ),
        )
        .unwrap();
        workspace.initialize().unwrap();
        let uri = Url::from_file_path(&main_path).unwrap();

        let rec = workspace
            .rename_local(&uri, Position::new(3, 4), "factor")
            .expect("record pattern field");
        assert!(rec.edits.unwrap_err().contains("field of a record pattern"));

        let capture = workspace
            .rename_local(&uri, Position::new(3, 10), "identity")
            .expect("bare use capture");
        assert!(capture.edits.unwrap_err().contains("is used at line"));
    }
}
