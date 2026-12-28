//! Renames: of a function whose name other modules use too, of a field that other records have
//! too, and of a type. What tells them apart is where a name belongs, which a replacement of
//! text does not know.

use std::collections::{HashMap, HashSet};

use super::{Change, Edit, Edits, Target};
use crate::elm::Space;
use crate::judge::Freedom;
use crate::project::Project;

/// The end of every new name
const SUFFIX: &str = "Renamed";

/// A shorter name is likely to stand inside of other words
const SHORTEST: usize = 4;

/// How many times the name of a function or a field is declared, at least
const SHARED: usize = 3;

/// The types that Lamdera looks for by their names
const KNOWN: &str = "FrontendModel BackendModel FrontendMsg BackendMsg ToBackend ToFrontend";

/// The names that are declared this often and can be renamed
fn shared<'p>(
    project: &Project,
    names: impl Iterator<Item = &'p String>,
    least: usize,
) -> HashSet<&'p String> {
    let mut counts: HashMap<&String, usize> = HashMap::new();
    names.for_each(|name| *counts.entry(name).or_default() += 1);
    let is_taken = |name: &str| project.has(&format!("{name}{SUFFIX}"));
    let fits = |name: &&String| name.chars().count() >= SHORTEST && !is_taken(name);
    let often = counts.into_iter().filter(|(_, count)| *count >= least);
    often.map(|(name, _)| name).filter(fits).collect()
}

/// A name to rename in all its uses. `what` it is, and which `others` keep it, is for the agent.
fn target<'p>(
    project: &'p Project,
    (home, name): (usize, &'p String),
    spaces: &'static [Space],
    [what, others]: [&'static str; 2],
) -> Target<'p> {
    let module = &project.modules[home];
    let change = move || {
        let (to, mut solution) = (format!("{name}{SUFFIX}"), Edits::new());
        let uses = |space: &Space| project.uses(home, *space, name);
        for (place, mention) in spaces.iter().flat_map(uses) {
            let edits = solution.entry(project.modules[*place].file.clone());
            let edit = Edit::new(mention.name.clone(), &to);
            edits.or_default().push(edit);
        }
        let (of, file) = (&module.name, &module.file);
        let prompt = format!(
            "Rename the {what} `{name}` of the module `{of}` (`{file}`) to `{to}`, and update every place \
             that names it in the project. {others} keep their name."
        );
        Change::new(prompt, solution, Freedom::None)
    };
    let size = project.users(home, spaces[0], name).len();
    Target::new(module, name, size, change)
}

pub fn functions(project: &Project) -> Vec<Target<'_>> {
    let names = |home: usize| project.modules[home].functions.iter().map(|(name, _)| name);
    let all = || (0..project.modules.len()).flat_map(|home| names(home).map(move |it| (home, it)));
    let shared = shared(project, all().map(|(_, name)| name), SHARED);
    let words = ["function", "The functions of that name in other modules"];
    let target = |function| target(project, function, &[Space::Value], words);
    let chosen = all().filter(|(_, name)| shared.contains(name));
    chosen.map(target).collect()
}

pub fn types(project: &Project) -> Vec<Target<'_>> {
    let shared = shared(project, project.types().map(|(_, it)| &it.name), 1);
    let others = "Variants of that name, and types of that name in other modules,";
    let mut targets = Vec::new();
    for (home, it) in project.types() {
        let is_known = project.is_lamdera && KNOWN.split(' ').any(|known| known == it.name);
        if is_known || !shared.contains(&it.name) {
            continue;
        }
        let (what, spaces) = match (it.is_custom, it.parts.is_empty()) {
            // The name of a record's alias also makes the record
            (false, false) => ("type alias", &[Space::Type, Space::Constructor][..]),
            (false, true) => ("type alias", &[Space::Type][..]),
            (true, _) => ("custom type", &[Space::Type][..]),
        };
        targets.push(target(project, (home, &it.name), spaces, [what, others]));
    }
    targets
}

/// The solution has the field of the record alone. Which reads are of that record is for the
/// compiler to tell, so those may have either name.
pub fn fields(project: &Project) -> Vec<Target<'_>> {
    let records = || project.types().filter(|(_, it)| !it.is_custom);
    let names = records().flat_map(|(_, record)| record.parts.iter().map(|(field, _)| field));
    let mut shared = shared(project, names, SHARED);
    // A function on { a | name : String } takes every record with the field. With the field
    // renamed on one of them, a call that passes that one no longer compiles.
    for field in project.modules.iter().flat_map(|it| &it.open_fields) {
        shared.remove(field);
    }
    let mut targets = Vec::new();
    for (home, record) in records() {
        let (module, of) = (&project.modules[home], &record.name);
        for (field, place) in &record.parts {
            if !shared.contains(field) {
                continue;
            }
            let change = move || {
                let (file, to) = (&module.file, format!("{field}{SUFFIX}"));
                let name = Edit::new(place.start..place.start + field.len(), &to);
                let prompt = format!(
                    "Rename the field `{field}` of the record type alias `{of}` in `{file}` to `{to}`. \
                     Update every place that reads, sets or pattern-matches that field on a value of type `{of}`. \
                     Where a record pattern binds the field to a variable, the variable takes the new name as well. \
                     Other record types have a field called `{field}` too. It keeps that name there."
                );
                let solution = Edits::from([(file.clone(), vec![name])]);
                Change::new(prompt, solution, Freedom::Field(field.clone(), to))
            };
            let mut users = project.users(home, Space::Type, of);
            users.retain(|user| project.modules[*user].words.contains(field));
            let mut target = Target::new(module, field, users.len(), change);
            target.is_field = true;
            targets.push(target);
        }
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::super::tests::{assert_has, change_of, solved, targets_of};
    use super::*;
    use crate::elm::Module;
    use crate::project::tests::project;

    const LIB: &str = "module Lib exposing (Entry, Badge(..), label)

type alias Entry = { label : String, size : Int }

type Badge = Badge Entry | Other

label : Entry -> String
label { size } = \"label\" -- label
";

    const MAIN: &str = "module Main exposing (..)

import A
import Lib as L exposing (Entry, Badge(..), label)

main = L.label (Entry \"label\" 1) ++ label row ++ A.label { label = \"\" }

of : Entry -> L.Badge
of row = Badge row
";

    /// Four modules with a function, a record and a type that share their names
    fn shared() -> Project {
        let namesake = |name: &str| {
            format!("module {name} exposing (..)\n\ntype alias Entry = {{ label : String }}\n\nlabel : Entry -> String\nlabel row = row.label\n")
        };
        project(&[
            ("A.elm", &namesake("A")),
            ("B.elm", &namesake("B")),
            ("C.elm", &namesake("C")),
            ("Lib.elm", LIB),
            ("Main.elm", MAIN),
            // It names the record, and not its field
            ("Use.elm", "module Use exposing (..)\n\nimport Lib exposing (Entry)\n\nsize : Entry -> Int\nsize row = row.size\n"),
        ])
    }

    /// The change of the target in the module Lib
    fn lib_change(project: &Project, id: &str, name: &str) -> Change {
        let targets = targets_of(project, id).into_iter();
        let mut named = targets.filter(|it| it.name == name && it.homes == ["Lib"]);
        named.next().unwrap().change()
    }

    #[test]
    fn a_function_is_renamed_where_its_module_is_meant() {
        let project = shared();
        let targets = targets_of(&project, "rename-shared-function");
        let sizes = targets.iter().map(|it| (it.homes[0], it.name, it.size));
        let expected = [
            ("A", "label", 1),
            ("B", "label", 0),
            ("C", "label", 0),
            ("Lib", "label", 1),
        ];
        assert_eq!(sizes.collect::<Vec<_>>(), expected);
        let change = lib_change(&project, "rename-shared-function", "label");
        let what =
            "Rename the function `label` of the module `Lib` (`src/Lib.elm`) to `labelRenamed`";
        let others = "The functions of that name in other modules keep their name.";
        assert_has(&change.prompt, &[what, others]);
        assert_eq!(change.solution.len(), 2);
        let lib = solved(&project, &change, "src/Lib.elm");
        let own = "labelRenamed : Entry -> String\nlabelRenamed { size } = \"label\" -- label\n";
        assert_has(
            &lib,
            &[
                "exposing (Entry, Badge(..), labelRenamed)",
                "{ label : String, size",
                own,
            ],
        );
        let main = solved(&project, &change, "src/Main.elm");
        let calls = "main = L.labelRenamed (Entry \"label\" 1) ++ labelRenamed row ++ A.label { label = \"\" }";
        assert_has(&main, &["exposing (Entry, Badge(..), labelRenamed)", calls]);
    }

    #[test]
    fn a_type_is_renamed_with_what_makes_its_records_and_without_its_variant() {
        let project = shared();
        let change = lib_change(&project, "rename-type", "Entry");
        let what =
            "Rename the type alias `Entry` of the module `Lib` (`src/Lib.elm`) to `EntryRenamed`";
        assert_has(&change.prompt, &[what, "Variants of that name, and types"]);
        let main = solved(&project, &change, "src/Main.elm");
        let imported = "import Lib as L exposing (EntryRenamed, Badge(..), label)";
        let used = [
            "L.label (EntryRenamed \"label\" 1)",
            "of : EntryRenamed -> L.Badge",
        ];
        assert_has(&main, &[imported, used[0], used[1]]);
        let change = change_of(&project, "rename-type", "Badge");
        assert_has(&change.prompt, &["Rename the custom type `Badge`"]);
        let main = solved(&project, &change, "src/Main.elm");
        let used = "of : Entry -> L.BadgeRenamed\nof row = Badge row";
        assert_has(&main, &["exposing (Entry, BadgeRenamed(..), label)", used]);
        let lib = solved(&project, &change, "src/Lib.elm");
        assert_has(&lib, &["type BadgeRenamed = Badge Entry | Other"]);
    }

    #[test]
    fn a_field_is_renamed_on_one_record_where_no_function_takes_any_record_with_it() {
        let project = shared();
        let targets = targets_of(&project, "rename-field");
        let sizes = targets.iter().map(|it| (it.homes[0], it.name, it.size));
        let expected = [
            ("A", "label", 0),
            ("B", "label", 0),
            ("C", "label", 0),
            ("Lib", "label", 1),
        ];
        assert_eq!(sizes.collect::<Vec<_>>(), expected);
        let change = lib_change(&project, "rename-field", "label");
        assert_has(
            &change.prompt,
            &["the field `label` of the record type alias `Entry`"],
        );
        assert_eq!(change.solution["src/Lib.elm"].len(), 1);
        let lib = solved(&project, &change, "src/Lib.elm");
        assert_has(
            &lib,
            &["type alias Entry = { labelRenamed : String, size : Int }"],
        );
        let mut modules = shared().modules;
        let open = "module Z exposing (..)\n\nf : { r | label : String } -> String\nf = .label\n";
        modules.push(Module::read("src/Z.elm", open));
        assert!(targets_of(&Project::of(modules, Vec::new(), false), "rename-field").is_empty());
    }

    #[test]
    fn a_name_stays_where_lamdera_looks_for_it_or_where_the_new_one_is_taken() {
        let names = |project: &Project| {
            let targets = targets_of(project, "rename-type").into_iter();
            targets
                .map(|target| target.name.to_string())
                .collect::<Vec<_>>()
        };
        let text = "module Types exposing (..)\n\ntype alias BackendModel = { x : Int }\n\ntype Page = PageRenamed\n\ntype Tag = A\n\ntype Other = B\n";
        let mut project = project(&[("Types.elm", text)]);
        assert_eq!(names(&project), ["BackendModel", "Other"]);
        project.is_lamdera = true;
        assert_eq!(names(&project), ["Other"]);
    }
}
