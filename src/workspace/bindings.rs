//! What binds a name where a file writes it: a declaration of the file, a
//! parameter, a name of a pattern or a function of a `let`.

use tower_lsp::lsp_types::{Position, Range, Url};
use tree_sitter::{Node, Point};

use super::Workspace;
use crate::binder::{BoundSymbolKind, SymbolLinks};

impl Workspace {
    /// Where the file at `uri` binds the value written at `position`, when
    /// the file binds it itself: a parameter, a name of a pattern, a
    /// function of a `let` or a declaration of the file. Its own place for a
    /// name that a pattern binds there.
    pub fn local_definition(&self, uri: &Url, position: Position) -> Option<Range> {
        let tree = self.type_checker.get_tree(uri.as_str())?;
        let source = self.type_checker.get_source(uri.as_str())?;
        let links = self.type_checker.get_symbol_links(uri.as_str())?;
        let point = Point::new(position.line as usize, position.character as usize);
        let node = node_at(tree.root_node(), point);
        let written = std::iter::successors(Some(node), |node| node.parent()).find(|node| {
            matches!(
                node.kind(),
                "value_qid" | "record_base_identifier" | "lower_pattern"
            ) || binds_by_pattern(*node)
        })?;
        let binding = match written.kind() {
            "lower_pattern" | "lower_case_identifier" => written,
            // A name written after a module is no local one
            "value_qid" if written.named_child_count() != 1 => return None,
            _ => binding_of(links, source, written, &source[written.byte_range()])?,
        };
        let name = match binding.kind() {
            "function_declaration_left" => binding.named_child(0)?,
            _ => binding,
        };
        Some(self.node_to_lsp_range(name))
    }
}

/// The node that binds `name` where `node` is: a declaration of the file, a
/// parameter, a name of a pattern or a function of a `let`. Not the name of
/// a module or the alias of one, which `import AgencyCalendar as Calendar`
/// binds and which is no type nor value.
pub(super) fn binding_of<'t>(
    links: &SymbolLinks,
    source: &str,
    node: Node<'t>,
    name: &str,
) -> Option<Node<'t>> {
    std::iter::successors(Some(node), |node| node.parent()).find_map(|around| {
        let bound = links
            .get_all_symbols(around.id(), name)
            .into_iter()
            .find(|symbol| symbol.kind != BoundSymbolKind::Import)
            .and_then(|symbol| Workspace::find_node_by_id(around, symbol.node_id));
        // The binder leaves out the parameters of a function
        bound.or_else(|| {
            let left = (around.kind() == "value_declaration")
                .then(|| around.child_by_field_name("functionDeclarationLeft"))
                .flatten()?;
            let mut cursor = left.walk();
            let parameters: Vec<Node> = left.named_children(&mut cursor).skip(1).collect();
            parameters
                .into_iter()
                .find_map(|parameter| bound_in_pattern(parameter, source, name))
        })
    })
}

/// The node of the pattern `pattern` that binds `name`, if it binds it
fn bound_in_pattern<'t>(pattern: Node<'t>, source: &str, name: &str) -> Option<Node<'t>> {
    if pattern.kind() == "lower_pattern" || binds_by_pattern(pattern) {
        return (&source[pattern.byte_range()] == name).then_some(pattern);
    }
    let mut cursor = pattern.walk();
    let children: Vec<Node> = pattern.children(&mut cursor).collect();
    children
        .into_iter()
        .find_map(|child| bound_in_pattern(child, source, name))
}

/// Whether `node` is a field of a record pattern, `{ by }`, which binds the
/// field's name
fn binds_by_pattern(node: Node) -> bool {
    node.kind() == "lower_case_identifier"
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
