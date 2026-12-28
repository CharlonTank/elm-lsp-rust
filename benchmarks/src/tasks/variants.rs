//! A variant that comes to a custom type, and one that goes with the branches that match it

use std::collections::BTreeSet;
use std::iter::successors;
use tree_sitter::Node;

use super::{Change, Edit, Edits, Target};
use crate::elm::{parse, Mention, Module, Role, Space, Type};
use crate::judge::Freedom;
use crate::project::Project;

const NEW_VARIANT: &str = "AddedByBenchmark";

/// The custom types with this many variants at least
fn customs(project: &Project, least: usize) -> impl Iterator<Item = (usize, &Type)> {
    let types = project.types();
    types.filter(move |(_, it)| it.is_custom && it.parts.len() >= least)
}

/// The solution has the new variant alone. Where the project then lacks a branch is for the
/// compiler to tell.
pub fn to_extend(project: &Project) -> Vec<Target<'_>> {
    let mut targets = Vec::new();
    if project.has(NEW_VARIANT) {
        return targets;
    }
    for (home, Type { name, parts, .. }) in customs(project, 3) {
        let uses = |name: &String| project.uses(home, Space::Constructor, name).iter();
        let uses = parts.iter().flat_map(|(variant, _)| uses(variant));
        let matches = uses.filter(|(_, it)| it.role == Role::Matched);
        // The files with a branch for one of its variants
        let files: BTreeSet<usize> = matches.map(|(place, _)| *place).collect();
        let module = &project.modules[home];
        let change = move || {
            let (file, end) = (&module.file, parts[parts.len() - 1].1.end);
            let prompt = format!(
                "Add a variant `{NEW_VARIANT}`, without arguments, as the last variant of the custom type `{name}` in `{file}`. \
                 Wherever the compiler then reports a missing case, add a branch for `{NEW_VARIANT}` whose body is \
                 `Debug.todo` with a string literal of your choice for its message."
            );
            let added = Edit::new(end..end, format!("\n    | {NEW_VARIANT}"));
            let solution = Edits::from([(file.clone(), vec![added])]);
            Change::new(prompt, solution, Freedom::Branches(NEW_VARIANT.to_string()))
        };
        targets.push(Target::new(module, name, files.len(), change));
    }
    targets
}

pub fn to_remove(project: &Project) -> Vec<Target<'_>> {
    let mut targets = Vec::new();
    for (home, custom) in customs(project, 2) {
        for (at, (name, _)) in custom.parts.iter().enumerate() {
            let size = 1 + project.users(home, Space::Constructor, name).len();
            let change = move || removed(project, home, custom, at);
            targets.push(Target::new(&project.modules[home], name, size, change));
        }
    }
    targets
}

fn removed(project: &Project, home: usize, custom: &Type, at: usize) -> Change {
    let ((name, place), file) = (&custom.parts[at], &project.modules[home].file);
    let message = format!("{name} was removed");
    // It goes with the bar behind it or, as the last one, with the one in front
    let gone = match custom.parts.get(at + 1) {
        Some((_, next)) => place.start..next.start,
        None => custom.parts[at - 1].1.end..place.end,
    };
    let mut solution = Edits::from([(file.clone(), vec![Edit::new(gone, "")])]);
    let uses = project.uses(home, Space::Constructor, name);
    for uses in uses.chunk_by(|(one, _), (other, _)| one == other) {
        let module = &project.modules[uses[0].0];
        let edits = solution.entry(module.file.clone()).or_default();
        edits.extend(without(module, uses, &message));
    }
    let of = &custom.name;
    let prompt = format!(
        "Remove the variant `{name}` from the custom type `{of}` in `{file}`. \
         Remove every branch of a `case` whose pattern names `{name}`, also where it stands inside a tuple or inside the pattern of another variant, as in `( {name}, _ )` or `Just {name}`, since such a branch can no longer match. \
         A `case` that is left with one branch stays a `case`. \
         Replace every other use of `{name}`, also one written with a qualifier, with `Debug.todo` and a string literal of your choice for its message. \
         Where arguments follow `{name}` directly, as in `{name} a b`, the whole application with its arguments is replaced. \
         Elsewhere, as in `List.map {name} items` or `{name} <| a`, only the name is. \
         Leave every other function, variable and import as it is, also one that the removal leaves unused."
    );
    Change::new(prompt, solution, Freedom::Messages(message))
}

/// The edits that take every branch for a variant out of a module, and put a message in the
/// place of its other uses
fn without(module: &Module, uses: &[(usize, Mention)], message: &str) -> Vec<Edit> {
    let tree = parse(&module.text);
    let edit = |(_, mention): &(usize, Mention)| {
        let (root, start, end) = (tree.root_node(), mention.start, mention.name.end);
        let name = root.descendant_for_byte_range(start, end)?;
        let mut above = successors(name.parent(), Node::parent);
        if mention.role == Role::Matched {
            let branch = above.find(|it| it.kind() == "case_of_branch")?;
            return Some(Edit::new(branch.byte_range(), ""));
        }
        let value = above.find(|it| it.kind() == "value_expr")?;
        let is_call = |it: &Node| it.kind() == "function_call_expr" && it.child(0) == Some(value);
        let used = value.parent().filter(is_call).unwrap_or(value);
        Some(Edit::new(
            used.byte_range(),
            format!("(Debug.todo \"{message}\")"),
        ))
    };
    uses.iter().filter_map(edit).collect()
}

#[cfg(test)]
mod tests {
    use super::super::tests::{assert_has, change_of, solved, targets_of};
    use crate::project::tests::project;

    const LIB: &str = "module Lib exposing (Shape(..), name)\n\ntype Shape\n    = Circle Float\n    | Square -- the last\n    | Dot { x : Int } -- of all\n\n\nname : Shape -> String\nname shape =\n    case shape of\n        Circle _ ->\n            \"circle\"\n\n        Square ->\n            \"square\"\n\n        Dot _ ->\n            \"dot\"\n";

    const MAIN: &str = "module Main exposing (..)\n\nimport Lib exposing (Shape(..))\n\nall =\n    [ Circle 1, Lib.Square, Dot { x = 1 } ] ++ List.map Circle [ 2 ]\n\npairs one other =\n    case ( one, other ) of\n        ( Circle a, _ ) ->\n            case other of\n                Circle b ->\n                    Circle (a + b)\n\n                _ ->\n                    Circle <| a\n\n        ( _, Just Square ) ->\n            Square\n\n        ( Circle _, _ ) ->\n            one\n";

    #[test]
    fn a_variant_is_added_behind_the_last_one() {
        // Nothing is missing where no branch is
        let user = "module Use exposing (..)\n\nimport Lib\n\none = Lib.Square\n";
        let shapes = project(&[("Lib.elm", LIB), ("Main.elm", MAIN), ("Use.elm", user)]);
        let targets = targets_of(&shapes, "add-variant");
        let sizes = targets.iter().map(|it| (it.name, it.size));
        assert_eq!(sizes.collect::<Vec<_>>(), [("Shape", 2)]);
        let change = change_of(&shapes, "add-variant", "Shape");
        let lib = solved(&shapes, &change, "src/Lib.elm");
        assert_has(
            &lib,
            &["    | Dot { x : Int }\n    | AddedByBenchmark -- of all\n"],
        );
        assert_eq!(change.solution.len(), 1);
        let taken = project(&[("Lib.elm", &format!("{LIB}\nx = AddedByBenchmark\n"))]);
        assert!(targets_of(&taken, "add-variant").is_empty());
    }

    #[test]
    fn a_variant_is_removed_with_its_branches_and_its_uses_become_messages() {
        let shapes = project(&[("Lib.elm", LIB), ("Main.elm", MAIN)]);
        let targets = targets_of(&shapes, "remove-variant");
        let sizes = targets.iter().map(|it| (it.name, it.size));
        assert_eq!(
            sizes.collect::<Vec<_>>(),
            [("Circle", 2), ("Square", 2), ("Dot", 2)]
        );
        let solved = |name: &str, file: &str| {
            let solved = solved(&shapes, &change_of(&shapes, "remove-variant", name), file);
            // What a branch leaves behind is layout
            let lines = solved.lines().filter(|line| !line.trim().is_empty());
            lines.collect::<Vec<_>>().join("\n")
        };
        let lib = solved("Circle", "src/Lib.elm");
        assert_has(
            &lib,
            &[
                "    = Square -- the last\n    | Dot",
                "case shape of\n        Square ->\n",
            ],
        );
        let main = solved("Circle", "src/Main.elm");
        let todo = "(Debug.todo \"Circle was removed\")";
        let used = format!("[ {todo}, Lib.Square, Dot {{ x = 1 }} ] ++ List.map {todo} [ 2 ]");
        // The first branch goes with all that it holds
        let left = "( one, other ) of\n        ( _, Just Square ) ->\n            Square";
        assert_has(&main, &[&used, left]);
        assert!(main.ends_with(left), "{main}");
        let main = solved("Square", "src/Main.elm");
        assert_has(
            &main,
            &["[ Circle 1, (Debug.todo \"Square was removed\"), Dot"],
        );
        assert_has(
            &main,
            &["Circle <| a\n        ( Circle _, _ ) ->\n            one"],
        );
        assert_has(
            &solved("Square", "src/Lib.elm"),
            &["    = Circle Float\n    | Dot"],
        );
        let lib = solved("Dot", "src/Lib.elm");
        assert_has(
            &lib,
            &[
                "    | Square -- of all\nname",
                "Square ->\n            \"square\"",
            ],
        );
        assert!(!lib.contains("Dot"), "{lib}");
    }
}
