//! The places that name something by its spelling alone: the namesakes of what
//! was changed, and its mentions in comments and strings.

use lsp_types::{Location, Url};
use std::sync::Arc;

use super::Workspace;
use crate::parallel::in_parallel;
use crate::parser::range_of;
use crate::wording::name_of;

#[derive(Debug, Default)]
pub struct LeftoversReport {
    pub code_count: usize,
    pub code_examples: Vec<String>,
    pub comment_count: usize,
    pub string_count: usize,
}

pub(super) fn collect_leftovers(
    node: tree_sitter::Node,
    source: &str,
    name: &str,
    rel: &str,
    seen_code_file: &mut bool,
    report: &mut LeftoversReport,
) {
    match node.kind() {
        "line_comment" | "block_comment" => {
            if crate::elm_scan::contains_whole_word(&source[node.byte_range()], name) {
                report.comment_count += 1;
            }
            return;
        }
        "string_constant_expr" => {
            if crate::elm_scan::contains_whole_word(&source[node.byte_range()], name) {
                report.string_count += 1;
            }
            return;
        }
        "lower_case_identifier" | "upper_case_identifier" => {
            if &source[node.byte_range()] == name {
                report.code_count += 1;
                if !*seen_code_file && report.code_examples.len() < 5 {
                    *seen_code_file = true;
                    report
                        .code_examples
                        .push(format!("{}:{}", rel, node.start_position().row + 1));
                }
            }
            return;
        }
        _ => {}
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_leftovers(child, source, name, rel, seen_code_file, report);
    }
}

/// The identifiers of this name at and below `node`
pub(super) fn identifiers<'t>(
    node: tree_sitter::Node<'t>,
    source: &str,
    name: &str,
    found: &mut Vec<tree_sitter::Node<'t>>,
) {
    if matches!(
        node.kind(),
        "lower_case_identifier" | "upper_case_identifier"
    ) && &source[node.byte_range()] == name
    {
        found.push(node);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        identifiers(child, source, name, found);
    }
}

/// Whether the identifier stands in the left side of a declaration, or is the
/// name of a module or a part of one, and no use of a name
pub(super) fn is_declaration(identifier: tree_sitter::Node) -> bool {
    let mut node = identifier;
    while let Some(parent) = node.parent() {
        match parent.kind() {
            "value_qid" | "upper_case_qid" => {
                return node.next_sibling().is_some()
                    || parent.parent().is_some_and(|outer| {
                        matches!(outer.kind(), "import_clause" | "module_declaration")
                    })
            }
            "exposing_list" => return false,
            "function_declaration_left"
            | "type_declaration"
            | "type_alias_declaration"
            | "port_annotation"
            | "module_declaration"
            | "import_clause" => return true,
            _ => node = parent,
        }
    }
    false
}

impl Workspace {
    /// The places in the index that use a name of this spelling, whatever it
    /// names. For what `uses_of` and the field inference have no answer for,
    /// such as a name of a package.
    pub fn namesakes(&self, name: &str) -> Vec<Location> {
        let matching: Vec<(&String, &Arc<str>)> = self
            .sources
            .iter()
            .filter(|(_, source)| source.contains(name))
            .collect();
        let each = in_parallel(&matching, |(file, source)| {
            let Ok(uri) = Url::parse(file) else {
                return Vec::new();
            };
            let Some(tree) = self.parser.parse(source) else {
                return Vec::new();
            };
            let mut found = Vec::new();
            identifiers(tree.root_node(), source, name, &mut found);
            found
                .into_iter()
                .filter(|node| !is_declaration(*node))
                .map(|node| Location::new(uri.clone(), range_of(node)))
                .collect::<Vec<_>>()
        });
        let mut places: Vec<Location> = each.into_iter().flatten().collect();
        places.sort_by(|a, b| (&a.uri, a.range.start).cmp(&(&b.uri, b.range.start)));
        places
    }

    /// Count remaining mentions of `name` across all indexed Elm files,
    /// split into code identifiers (namesakes), comments, and string literals.
    pub fn leftovers(&self, name: &str) -> LeftoversReport {
        let mut files: Vec<_> = self
            .sources
            .iter()
            .filter(|(_, source)| source.contains(name))
            .collect();
        files.sort_by_key(|(uri, _)| *uri);

        // Each file on its own, on several threads, and then together in
        // their order. A file gives an example of its first use at most.
        let each = in_parallel(&files, |(uri_str, source)| {
            let rel = Url::parse(uri_str);
            let rel = rel.map_or(uri_str.to_string(), |uri| name_of(&self.root_path, &uri));
            let mut report = LeftoversReport::default();
            if let Some(scanned) = crate::elm_scan::scan_leftovers(source, name) {
                report.code_count = scanned.code_count;
                report.comment_count = scanned.comment_count;
                report.string_count = scanned.string_count;
                if let Some(line) = scanned.first_code_line {
                    report.code_examples.push(format!("{}:{}", rel, line));
                }
                return report;
            }
            let Some(tree) = self.parser.parse(source) else {
                return report;
            };
            let mut seen_code_file = false;
            collect_leftovers(
                tree.root_node(),
                source,
                name,
                &rel,
                &mut seen_code_file,
                &mut report,
            );
            report
        });
        let mut report = LeftoversReport::default();
        for file in each {
            report.code_count += file.code_count;
            report.comment_count += file.comment_count;
            report.string_count += file.string_count;
            if report.code_examples.len() < 5 {
                report.code_examples.extend(file.code_examples);
            }
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{project, uri_of};
    use super::*;
    use lsp_types::Position;

    #[test]
    fn test_a_binding_lists_its_uses_and_a_package_name_its_namesakes() {
        let main = "module Main exposing (..)

total item =
    let
        twice : Int -> Int
        twice n =
            n * item.price

        ( low, high ) =
            ( twice 1, List.sum [ 2 ] )
    in
    case low of
        n ->
            { item | price = n + high }

other item =
    List.sum item
";
        let (dir, workspace) = project(&[("Main.elm", main)]);
        let uri = uri_of(&dir, "Main.elm");
        let lines = |places: Vec<Location>| -> Vec<u32> {
            places.iter().map(|p| p.range.start.line + 1).collect()
        };
        let bound = |line: u32, character: u32| {
            let found = workspace.local_references(&uri, Position::new(line - 1, character));
            found.map(lines)
        };
        assert_eq!(bound(3, 6), Some(vec![3, 7, 14]));
        assert_eq!(bound(6, 8), Some(vec![5, 6, 10]));
        assert_eq!(bound(6, 14), Some(vec![6, 7]));
        assert_eq!(bound(9, 10), Some(vec![9, 12]));
        assert_eq!(bound(13, 8), Some(vec![13, 14]));
        assert_eq!(bound(16, 0), None);
        assert_eq!(lines(workspace.namesakes("sum")), [10, 17]);
    }

    #[test]
    fn test_leftovers_classifies_code_comments_and_strings() {
        let main = "module Main exposing (..)

-- Markdown in line comment
{- Markdown in block comment -}

label : String
label =
    \"Api.ScalarCodecs.Markdown\"

notWhole : String
notWhole =
    \"MarkdownRenamed\"
";
        let other = "module Other exposing (Markdown)

type Markdown = Markdown
";
        let (_dir, workspace) = project(&[("Main.elm", main), ("Other.elm", other)]);
        let report = workspace.leftovers("Markdown");
        assert_eq!(report.code_count, 3);
        assert_eq!(report.code_examples, vec!["src/Other.elm:1"]);
        assert_eq!(report.comment_count, 2);
        assert_eq!(report.string_count, 1);
    }

    #[test]
    fn test_leftovers_give_the_first_use_of_each_file_in_their_order_five_at_most() {
        let files: Vec<(String, String)> = (0..7)
            .map(|i| {
                let blank = "\n".repeat(i);
                (
                    format!("M{i}.elm"),
                    format!("module M{i} exposing (..)\n{blank}\nx = Markdown\n\ny = Markdown\n"),
                )
            })
            .collect();
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();
        let (_dir, workspace) = project(&files);
        let report = workspace.leftovers("Markdown");
        assert_eq!(report.code_count, 14);
        assert_eq!(
            report.code_examples,
            (0..5)
                .map(|i| format!("src/M{i}.elm:{}", i + 3))
                .collect::<Vec<_>>()
        );
    }
}
