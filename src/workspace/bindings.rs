//! What binds a name where a file writes it: a declaration of the file, a
//! parameter, a name of a pattern or a function of a `let`.

use tower_lsp::lsp_types::{Position, Range, TextEdit, Url};
use tree_sitter::{Node, Point};

use super::Workspace;
use crate::binder::{BoundSymbolKind, SymbolLinks};

/// The renaming of a name that a file binds within a declaration
pub struct LocalRename {
    pub old_name: String,
    /// The edits of the file, or why the name cannot take the new one
    pub edits: Result<Vec<TextEdit>, String>,
}

impl Workspace {
    /// Where the file at `uri` binds the value written at `position`, when
    /// the file binds it itself: a parameter, a name of a pattern, a
    /// function of a `let` or a declaration of the file. Its own place for a
    /// name that a pattern binds there.
    pub fn local_definition(&self, uri: &Url, position: Position) -> Option<Range> {
        let (binding, _) = self.binding_at(uri, position)?;
        Some(self.node_to_lsp_range(binding))
    }

    /// The places of the value written at `position` of the file at `uri`
    /// and of each use of it, where the file binds it within a declaration:
    /// a parameter, a name of a pattern or a function of a `let`. Its
    /// binding first. None for a declaration of the file, whose uses other
    /// modules may hold.
    pub fn local_references(&self, uri: &Url, position: Position) -> Option<Vec<Range>> {
        let (binding, scope) = self.binding_at(uri, position)?;
        if scope.kind() == "file" {
            return None;
        }
        let source = self.type_checker.get_source(uri.as_str())?;
        let links = self.type_checker.get_symbol_links(uri.as_str())?;
        let name = &source[binding.byte_range()];
        let mut places = vec![self.node_to_lsp_range(binding)];
        let mut stack = vec![scope];
        while let Some(node) = stack.pop() {
            let written = match node.kind() {
                "value_qid" if node.named_child_count() == 1 => true,
                "record_base_identifier" => true,
                _ => false,
            };
            if written && &source[node.byte_range()] == name {
                let same = binding_of(links, source, node, name)
                    .is_some_and(|(found, _)| found.byte_range() == binding.byte_range());
                if same {
                    places.push(self.node_to_lsp_range(node));
                }
                continue;
            }
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
        }
        places[1..].sort_by_key(|range| (range.start.line, range.start.character));
        Some(places)
    }

    /// The renaming to `new_name` of the value written at `position` of the
    /// file at `uri`, where the file binds it within a declaration: its
    /// binding, the uses of it and the annotation of a function of a `let`.
    /// None for a declaration of the file, whose uses other modules may
    /// hold. Refused where the compiler would refuse the result, or read it
    /// otherwise: where `new_name` is bound where the binding is seen, or is
    /// bound or used within what the binding holds, and for a field of a
    /// record pattern, whose name is the field's.
    pub fn rename_local(
        &self,
        uri: &Url,
        position: Position,
        new_name: &str,
    ) -> Option<LocalRename> {
        let (binding, scope) = self.binding_at(uri, position)?;
        if scope.kind() == "file" {
            return None;
        }
        let source = self.type_checker.get_source(uri.as_str())?;
        let links = self.type_checker.get_symbol_links(uri.as_str())?;
        let old_name = source[binding.byte_range()].to_string();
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
        if let Some((other, _)) = binding_of(links, source, binding, new_name) {
            return refuse(format!(
                "`{}` is bound already at line {}, where `{}` is seen, and a name may not shadow another",
                new_name,
                line(other),
                old_name
            ));
        }
        if let Some(other) = written_within(scope, source, new_name) {
            let used = matches!(other.kind(), "value_qid" | "record_base_identifier");
            return refuse(if used {
                format!(
                    "`{}` is used at line {}, where it means another value, which the new name would hide",
                    new_name,
                    line(other)
                )
            } else {
                format!(
                    "`{}` is bound at line {}, within what `{}` holds, and a name may not shadow another",
                    new_name,
                    line(other),
                    old_name
                )
            });
        }
        let mut places = self.local_references(uri, position)?;
        // The annotation of a function of a `let`
        let annotated = binding
            .parent()
            .filter(|left| left.kind() == "function_declaration_left")
            .map(|_| {
                let mut cursor = scope.walk();
                let annotations: Vec<Node> = scope
                    .children(&mut cursor)
                    .filter(|child| child.kind() == "type_annotation")
                    .filter_map(|annotation| annotation.child_by_field_name("name"))
                    .filter(|name| source[name.byte_range()] == old_name)
                    .collect();
                annotations
            })
            .unwrap_or_default();
        places.extend(
            annotated
                .into_iter()
                .map(|name| self.node_to_lsp_range(name)),
        );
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

    /// The name that binds the value written at `position` of the file at
    /// `uri`, with the node that it is bound in: the file, a declaration, a
    /// `let`, a lambda or a branch of a `case`
    fn binding_at(&self, uri: &Url, position: Position) -> Option<(Node<'_>, Node<'_>)> {
        let tree = self.type_checker.get_tree(uri.as_str())?;
        let source = self.type_checker.get_source(uri.as_str())?;
        let links = self.type_checker.get_symbol_links(uri.as_str())?;
        let point = Point::new(position.line as usize, position.character as usize);
        let node = node_at(tree.root_node(), point);
        let written = std::iter::successors(Some(node), |node| node.parent()).find(|node| {
            matches!(
                node.kind(),
                "value_qid" | "record_base_identifier" | "lower_pattern"
            ) || names_function(*node)
        })?;
        // A name written after a module is no local one
        if written.kind() == "value_qid" && written.named_child_count() != 1 {
            return None;
        }
        binding_of(links, source, written, &source[written.byte_range()])
    }
}

/// The first place within `node` that binds `name` or uses it by a bare name
fn written_within<'t>(node: Node<'t>, source: &str, name: &str) -> Option<Node<'t>> {
    let mut stack = vec![node];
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

/// The name that binds `name` where `node` is, with the node that it is
/// bound in: a declaration of the file, a parameter, a name of a pattern or
/// a function of a `let`. Not the name of a module or the alias of one,
/// which `import AgencyCalendar as Calendar` binds and which is no type nor
/// value.
pub(super) fn binding_of<'t>(
    links: &SymbolLinks,
    source: &str,
    node: Node<'t>,
    name: &str,
) -> Option<(Node<'t>, Node<'t>)> {
    std::iter::successors(Some(node), |node| node.parent()).find_map(|around| {
        let bound = links
            .get_all_symbols(around.id(), name)
            .into_iter()
            .find(|symbol| symbol.kind != BoundSymbolKind::Import)
            .and_then(|symbol| Workspace::find_node_by_id(around, symbol.node_id))
            .and_then(|binding| name_in(binding, source, name));
        // The binder leaves out the parameters of a function
        let binding = bound.or_else(|| {
            let left = (around.kind() == "value_declaration")
                .then(|| around.child_by_field_name("functionDeclarationLeft"))
                .flatten()?;
            let mut cursor = left.walk();
            let parameters: Vec<Node> = left.named_children(&mut cursor).skip(1).collect();
            parameters
                .into_iter()
                .find_map(|parameter| bound_in_pattern(parameter, source, name))
        })?;
        Some((binding, around))
    })
}

/// The node that holds the name `name` in the binding `binding`: the name of
/// a function, or the name that a pattern binds
fn name_in<'t>(binding: Node<'t>, source: &str, name: &str) -> Option<Node<'t>> {
    match binding.kind() {
        "function_declaration_left" => binding.named_child(0),
        "lower_pattern" => Some(binding),
        _ => bound_in_pattern(binding, source, name),
    }
}

/// The node of the pattern `pattern` that binds `name`, if it binds it
fn bound_in_pattern<'t>(pattern: Node<'t>, source: &str, name: &str) -> Option<Node<'t>> {
    if pattern.kind() == "lower_pattern" {
        return (&source[pattern.byte_range()] == name).then_some(pattern);
    }
    let mut cursor = pattern.walk();
    let children: Vec<Node> = pattern.children(&mut cursor).collect();
    children
        .into_iter()
        .find_map(|child| bound_in_pattern(child, source, name))
}

/// Whether `node` is the name of a function where it is declared
fn names_function(node: Node) -> bool {
    node.kind() == "lower_case_identifier"
        && node
            .parent()
            .is_some_and(|parent| parent.kind() == "function_declaration_left")
}

/// Whether `node` is a field of a record pattern, `{ by }`, which binds the
/// field's name
fn is_record_field(node: Node) -> bool {
    node.kind() == "lower_pattern"
        && node
            .parent()
            .is_some_and(|parent| parent.kind() == "record_pattern")
}

/// The smallest node at `point`: the one that starts there, rather than the
/// one that ends there, as `(` ends where `Circle` starts in `(Circle 1)`
pub(super) fn node_at(root: Node, point: Point) -> Node {
    let mut node = root;
    loop {
        let mut cursor = node.walk();
        let children: Vec<Node> = node.children(&mut cursor).collect();
        let within = children
            .iter()
            .find(|child| child.start_position() <= point && point < child.end_position())
            .or_else(|| children.iter().find(|child| child.end_position() == point));
        match within {
            Some(child) => node = *child,
            None => return node,
        }
    }
}
