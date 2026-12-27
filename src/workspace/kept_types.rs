//! The types that Lamdera keeps or sends.
//!
//! Six types of the module `Types` hold what a Lamdera app stores and what
//! travels between its frontend and its backend. The values of every type
//! that one of them reaches live longer than the code that made them.
//!
//! Lamdera encodes a variant as its place among the variants of its type in
//! the order of their names, and a record as the values of its fields in the
//! order of theirs. `lamdera check` compares the shapes in that order and not
//! the names, except the full name of a recursive type. So a rename that
//! keeps the places changes nothing, and one that does not can go unnoticed
//! there and still have the values that are stored read as others.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use tower_lsp::lsp_types::*;
use tree_sitter::Node;

use super::resolve::{walk, Declared, Namespace, Occurrence, Site};
use super::{text_with_edits, KeptType, KeptTypeEffect, Workspace, LAMDERA_PROTECTED_TYPES};
use crate::field_inference::text;
use crate::parallel::in_parallel;
use crate::parser::{child_of_kind, range_of};

/// The module that declares the six types
const TYPES_MODULE: &str = "Types";

/// A type of the project: its module and its name
type TypeName = (String, String);

/// What the edits do to a type
struct Change {
    effect: Option<KeptTypeEffect>,
    /// Whether its full name changes
    renamed: bool,
}

impl Workspace {
    /// The types that Lamdera keeps or sends whose values the edits affect,
    /// in the order of their modules and names. None outside a Lamdera project.
    pub fn kept_types_changed(
        &self,
        changes: &HashMap<Url, Vec<TextEdit>>,
    ) -> anyhow::Result<Vec<KeptType>> {
        if !self.is_lamdera_project {
            return Ok(Vec::new());
        }
        let files: Vec<_> = changes.iter().collect();
        let mut changed = HashMap::new();
        for found in in_parallel(&files, |(uri, edits)| self.types_changed_in(uri, edits)) {
            changed.extend(found?);
        }
        self.kept_among(changed)
    }

    /// The types of a file that the edits change in a way that can count
    fn types_changed_in(
        &self,
        uri: &Url,
        edits: &[TextEdit],
    ) -> anyhow::Result<Vec<(TypeName, Change)>> {
        let mut changed = Vec::new();
        let Ok(path) = uri.to_file_path() else {
            return Ok(changed);
        };
        let Some(view) = self.module_view_at(&path)? else {
            return Ok(changed);
        };
        let root = view.tree.root_node();
        let declarations = type_declarations(root, &view.source);
        let touched = |node: Node| {
            let range = range_of(node);
            edits.iter().any(|edit| touches(&edit.range, &range))
        };
        let module_renamed = root
            .child_by_field_name("moduleDeclaration")
            .and_then(|declaration| child_of_kind(declaration, "upper_case_qid"))
            .is_some_and(touched);
        if !module_renamed && !declarations.iter().any(|(_, node)| touched(*node)) {
            return Ok(changed);
        }

        let source = text_with_edits(&view.source, edits);
        let tree = self.parser.parse(&source);
        let edited = tree
            .as_ref()
            .map(|tree| type_declarations(tree.root_node(), &source))
            .unwrap_or_default();
        for (index, (name, before)) in declarations.iter().enumerate() {
            if !module_renamed && !touched(*before) {
                continue;
            }
            let change = match edited.get(index) {
                Some((new_name, after)) => Change {
                    effect: effect(&ordered(*before, &view.source), &ordered(*after, &source)),
                    renamed: module_renamed || new_name != name,
                },
                None => Change {
                    effect: Some(KeptTypeEffect::Migration),
                    renamed: false,
                },
            };
            if change.effect.is_some() || change.renamed {
                changed.push(((view.module.module_name.clone(), name.to_string()), change));
            }
        }
        Ok(changed)
    }

    /// Those of the changed types that one of the six types reaches, or is
    fn kept_among(&self, mut changed: HashMap<TypeName, Change>) -> anyhow::Result<Vec<KeptType>> {
        if changed.is_empty() {
            return Ok(Vec::new());
        }
        let mut graph = TypeGraph {
            workspace: self,
            declared: self.all_declarations(),
            named: HashMap::new(),
        };
        let mut kept = Vec::new();
        for root in LAMDERA_PROTECTED_TYPES {
            if changed.is_empty() {
                break;
            }
            let start = (TYPES_MODULE.to_string(), root.to_string());
            for name in graph.reached_from(start)? {
                let Some(change) = changed.remove(&name) else {
                    continue;
                };
                let effect = match change.effect {
                    None if change.renamed && graph.is_recursive(&name)? => {
                        Some(KeptTypeEffect::Migration)
                    }
                    effect => effect,
                };
                if let Some(effect) = effect {
                    kept.push(KeptType {
                        module: name.0,
                        name: name.1,
                        reached_from: root,
                        effect,
                    });
                }
            }
        }
        kept.sort_by(|a, b| (&a.module, &a.name).cmp(&(&b.module, &b.name)));
        Ok(kept)
    }
}

/// Which types of the project the declaration of each type names
struct TypeGraph<'w> {
    workspace: &'w Workspace,
    declared: BTreeMap<String, Declared>,
    /// By module, for the modules that were read
    named: HashMap<String, HashMap<String, Vec<TypeName>>>,
}

impl TypeGraph<'_> {
    /// The type itself and those that it reaches, the nearest first
    fn reached_from(&mut self, start: TypeName) -> anyhow::Result<Vec<TypeName>> {
        let mut seen = HashSet::from([start.clone()]);
        let mut reached = vec![start];
        let mut asked = 0;
        while asked < reached.len() {
            self.read_modules_of(&reached[asked..])?;
            let mut next = Vec::new();
            for name in &reached[asked..] {
                for named in self.named_by(name) {
                    if seen.insert(named.clone()) {
                        next.push(named.clone());
                    }
                }
            }
            asked = reached.len();
            reached.extend(next);
        }
        Ok(reached)
    }

    fn is_recursive(&mut self, name: &TypeName) -> anyhow::Result<bool> {
        self.read_modules_of(std::slice::from_ref(name))?;
        for next in self.named_by(name).to_vec() {
            if self.reached_from(next)?.contains(name) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Find what the types of these modules name, for those not read yet
    fn read_modules_of(&mut self, names: &[TypeName]) -> anyhow::Result<()> {
        let unread: BTreeSet<&String> = names
            .iter()
            .map(|(module, _)| module)
            .filter(|module| !self.named.contains_key(*module))
            .collect();
        let unread = Vec::from_iter(unread);
        let named = in_parallel(&unread, |module| self.named_in(module));
        for (module, named) in unread.into_iter().zip(named) {
            self.named.insert(module.clone(), named?);
        }
        Ok(())
    }

    /// The types that the declaration of a type names, in a module that was
    /// read. A type of a package is not in the index, and names none of the
    /// project's.
    fn named_by(&self, (module, name): &TypeName) -> &[TypeName] {
        self.named
            .get(module)
            .and_then(|types| types.get(name))
            .map_or(&[], |named| named.as_slice())
    }

    fn named_in(&self, module: &str) -> anyhow::Result<HashMap<String, Vec<TypeName>>> {
        let workspace = self.workspace;
        let mut named = HashMap::new();
        let Some(module) = workspace.modules.get(module) else {
            return Ok(named);
        };
        let Some(view) = workspace.module_view_at(&module.path)? else {
            return Ok(named);
        };
        for (name, declaration) in type_declarations(view.tree.root_node(), &view.source) {
            let mut types = Vec::new();
            let mut visit = |occurrence: Occurrence, bound: &[&str]| {
                if occurrence.namespace != Namespace::Type || occurrence.site != Site::Use {
                    return;
                }
                let home = workspace.resolve_occurrence(&self.declared, &view, &occurrence, bound);
                if let Some(home) = home {
                    types.push((home.to_string(), occurrence.name.to_string()));
                }
            };
            walk(declaration, &view.source, &mut Vec::new(), &mut visit);
            named.insert(name.to_string(), types);
        }
        Ok(named)
    }
}

/// The custom types and the aliases that a module declares, by name
fn type_declarations<'t>(root: Node<'t>, source: &'t str) -> Vec<(&'t str, Node<'t>)> {
    let mut cursor = root.walk();
    let declarations = root
        .children(&mut cursor)
        .filter(|node| matches!(node.kind(), "type_declaration" | "type_alias_declaration"))
        .filter_map(|node| Some((text(node.child_by_field_name("name")?, source), node)))
        .collect();
    declarations
}

/// The names in a declaration whose order counts, as the source has them: the
/// variants of a custom type, then the fields of each record
fn ordered<'t>(declaration: Node<'t>, source: &'t str) -> Vec<Vec<&'t str>> {
    let mut lists = Vec::new();
    let mut stack = vec![declaration];
    while let Some(node) = stack.pop() {
        let field = match node.kind() {
            "type_declaration" => Some("unionVariant"),
            "record_type" => Some("fieldType"),
            _ => None,
        };
        let mut cursor = node.walk();
        if let Some(field) = field {
            lists.push(
                node.children_by_field_name(field, &mut cursor)
                    .filter_map(|named| named.child_by_field_name("name"))
                    .map(|name| text(name, source))
                    .collect(),
            );
        }
        let children: Vec<Node> = node.children(&mut cursor).collect();
        stack.extend(children.into_iter().rev());
    }
    lists
}

/// What a change of these names does to the values that are stored
fn effect(before: &[Vec<&str>], after: &[Vec<&str>]) -> Option<KeptTypeEffect> {
    let same_shape = before.len() == after.len()
        && before
            .iter()
            .zip(after)
            .all(|(before, after)| before.len() == after.len());
    if !same_shape {
        return Some(KeptTypeEffect::Migration);
    }
    before.iter().zip(after).find_map(|(before, after)| {
        let renamed = (0..before.len()).find(|&index| before[index] != after[index])?;
        let (old_places, new_places) = (places(before), places(after));
        (old_places != new_places).then(|| KeptTypeEffect::Reorder {
            old_name: before[renamed].to_string(),
            new_name: after[renamed].to_string(),
            old_place: old_places[renamed] + 1,
            new_place: new_places[renamed] + 1,
        })
    })
}

/// The place of each name when they are sorted as Lamdera sorts them, by their bytes
fn places(names: &[&str]) -> Vec<usize> {
    names
        .iter()
        .map(|name| names.iter().filter(|other| *other < name).count())
        .collect()
}

/// Whether two ranges share a place. The end of one can be the start of the
/// other: a new variant is inserted right behind the last one.
fn touches(a: &Range, b: &Range) -> bool {
    a.start <= b.end && b.start <= a.end
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{project, uri_of};
    use super::*;
    use tempfile::TempDir;

    const TYPES: &str = "module Types exposing (..)

import Shape exposing (Shape)
import Ui


type alias BackendModel =
    { shapes : List Shape, owner : { first : String, last : String } }


type alias FrontendModel =
    { drawer : Ui.Drawer }


type ToBackend
    = Draw Int
    | Erase


type ToFrontend
    = Drawn


type BackendMsg
    = Tick


type FrontendMsg
    = Clicked


type Unused
    = Admin
    | Member
";
    const SHAPE: &str = "module Shape exposing (Colour(..), Shape(..), Style)


type Shape
    = Circle Style
    | Group (List Shape)


type alias Style =
    { colour : Colour, width : Int }


type Colour
    = Blue
    | Green
    | Red
";
    const UI: &str = "module Ui exposing (Drawer(..))


type Drawer
    = Open
    | Closed
";

    fn lamdera_project() -> (TempDir, Workspace) {
        let (dir, mut workspace) =
            project(&[("Types.elm", TYPES), ("Shape.elm", SHAPE), ("Ui.elm", UI)]);
        workspace.is_lamdera_project = true;
        (dir, workspace)
    }

    /// What becomes of the kept types when the first `old` in a file becomes `new`
    fn changed(
        (dir, workspace): &(TempDir, Workspace),
        file: &str,
        old: &str,
        new: &str,
    ) -> Vec<String> {
        let source = std::fs::read_to_string(dir.path().join("src").join(file)).unwrap();
        let before = &source[..source.find(old).unwrap()];
        let line = before.matches('\n').count() as u32;
        let column = before.rsplit('\n').next().unwrap().len() as u32;
        let range = Range::new(
            Position::new(line, column),
            Position::new(line, column + old.len() as u32),
        );
        let edits = vec![TextEdit::new(range, new.to_string())];
        workspace
            .kept_types_changed(&HashMap::from([(uri_of(dir, file), edits)]))
            .unwrap()
            .into_iter()
            .map(|kept| {
                let effect = match kept.effect {
                    KeptTypeEffect::Migration => "migration".to_string(),
                    KeptTypeEffect::Reorder {
                        old_name,
                        new_name,
                        old_place,
                        new_place,
                    } => format!("{old_name} {old_place} -> {new_name} {new_place}"),
                };
                format!(
                    "{}.{} from {}: {effect}",
                    kept.module, kept.name, kept.reached_from
                )
            })
            .collect()
    }

    #[test]
    fn a_variant_or_a_field_that_comes_or_goes_takes_a_migration() {
        let project = lamdera_project();
        assert_eq!(
            changed(&project, "Types.elm", "Erase", "Erase\n    | Fill"),
            ["Types.ToBackend from ToBackend: migration"]
        );
        assert_eq!(
            changed(&project, "Shape.elm", "    | Green\n", ""),
            ["Shape.Colour from BackendModel: migration"]
        );
        assert_eq!(
            changed(&project, "Types.elm", ", last : String", ""),
            ["Types.BackendModel from BackendModel: migration"]
        );
    }

    #[test]
    fn a_rename_counts_only_where_the_order_of_the_names_changes() {
        let project = lamdera_project();
        assert!(changed(&project, "Shape.elm", "Green", "Lime").is_empty());
        assert_eq!(
            changed(&project, "Shape.elm", "Green", "Azure"),
            ["Shape.Colour from BackendModel: Green 2 -> Azure 1"]
        );
        // A record inside a declaration has an order of its own
        assert!(changed(&project, "Types.elm", "first", "given").is_empty());
        assert_eq!(
            changed(&project, "Types.elm", "first", "surname"),
            ["Types.BackendModel from BackendModel: first 1 -> surname 2"]
        );
        // The source has Open before Closed, and Lamdera Closed before Open
        assert!(changed(&project, "Ui.elm", "Open\n", "Wide\n").is_empty());
        assert_eq!(
            changed(&project, "Ui.elm", "Open\n", "Ajar\n"),
            ["Ui.Drawer from FrontendModel: Open 2 -> Ajar 1"]
        );
    }

    #[test]
    fn a_new_full_name_counts_only_for_a_recursive_type() {
        let project = lamdera_project();
        assert!(changed(&project, "Shape.elm", "Colour\n", "Color\n").is_empty());
        assert_eq!(
            changed(&project, "Shape.elm", "Shape\n    =", "Figure\n    ="),
            ["Shape.Shape from BackendModel: migration"]
        );
        assert_eq!(
            changed(&project, "Shape.elm", "Shape exposing", "Figure exposing"),
            ["Shape.Shape from BackendModel: migration"]
        );
    }

    #[test]
    fn what_lamdera_does_not_keep_does_not_count() {
        let mut project = lamdera_project();
        assert!(changed(&project, "Types.elm", "Admin", "Owner").is_empty());
        project.1.is_lamdera_project = false;
        assert!(changed(&project, "Shape.elm", "Green", "Azure").is_empty());
    }
}
