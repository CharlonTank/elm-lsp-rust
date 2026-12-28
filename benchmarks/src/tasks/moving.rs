//! The move of a function to another module, where it needs no judgment: the destination has
//! every import that the function needs, no import goes in a circle, and no name clashes

use std::collections::BTreeSet;
use std::ops::Range;

use super::{edited, Change, Edit, Edits, Target};
use crate::elm::{Exposing, Import, Mention, Module, Role, Space};
use crate::judge::Freedom;
use crate::project::Project;

/// A function with what a move has to know of it
struct Moved<'p> {
    project: &'p Project,
    home: usize,
    module: &'p Module,
    name: &'p str,
    /// From the comment that documents it to its end
    place: &'p Range<usize>,
    /// The other modules that call it or list it in an import
    users: BTreeSet<usize>,
}

impl<'p> Moved<'p> {
    /// What the function names, but for itself, each with whether its own module declares it
    fn names(&self) -> impl Iterator<Item = (&'p Mention, bool)> + '_ {
        let mentions = self.module.mentions.iter();
        let inside = mentions.filter(|it| self.place.contains(&it.start));
        let others = inside.filter(|it| self.module.split(it) != ("", self.name));
        others.map(|it| (it, self.project.home_of(self.home, it) == Some(self.home)))
    }

    /// Whether a module can be left by the function: others use it, and the module itself has no
    /// use for it
    fn can_leave(&self) -> bool {
        let uses = self.project.uses(self.home, Space::Value, self.name).iter();
        let mut own = uses.filter(|(user, it)| *user == self.home && it.role == Role::Used);
        !self.users.is_empty() && own.all(|(_, it)| self.place.contains(&it.start))
    }

    /// Whether the function can stand in another module as it is, but for the names of its own
    fn fits(&self, there: &Module) -> bool {
        let knows_home = there.has_import(&self.module.name);
        let is_there = |(mention, is_own): (&Mention, bool)| {
            let (qualifier, name) = self.module.split(mention);
            let givers = there.givers(qualifier, name);
            let mut needed = self.module.givers(qualifier, name).into_iter();
            let item = self.module.item(mention.space, name);
            match is_own {
                true => knows_home && item.is_some_and(|item| self.module.exposing.gives(&item)),
                false if qualifier.is_empty() && there.declares(name) => false,
                false => needed.all(|import| givers.iter().any(|it| it.module == import.module)),
            }
        };
        !there.words.contains(self.name) && self.names().all(is_there)
    }

    /// The function as it stands in another module
    fn written(&self, there: &Module) -> String {
        let (start, qualifier) = (self.place.start, qualifier_of(&self.module.name, there));
        let own = self.names().filter(|(_, is_own)| *is_own);
        let place = |it: &Mention| it.start - start..it.name.start - start;
        let edits: Vec<Edit> = own
            .map(|(it, _)| Edit::new(place(it), &qualifier))
            .collect();
        edited(&self.module.text[self.place.clone()], &edits)
    }

    fn change(&self, there: &Module) -> Change {
        let (home, name, end) = (self.module, self.name, there.text.len());
        let gone = Edit::new(self.place.clone(), "");
        let left = vec![gone, relisted(&home.exposing, name, false)];
        let written = Edit::new(end..end, format!("\n\n\n{}\n", self.written(there)));
        let came = vec![written, relisted(&there.exposing, name, true)];
        let files = [(home.file.clone(), left), (there.file.clone(), came)];
        let mut solution = Edits::from(files);
        for user in &self.users {
            let file = self.project.modules[*user].file.clone();
            solution.insert(file, self.followed(*user, there));
        }
        let prompt = format!(
            "Move the function `{name}`, with its type annotation, from the module `{}` in `{}` to the module `{}` in `{}`. \
             The new module exposes it from then on, and the old one no longer does. \
             Update every module that uses it. The new module has every import that the function needs. \
             Leave every other import as it is, but for what no code needs after the move, which can stay or go.",
            home.name, home.file, there.name, there.file
        );
        let homes = [home.name.clone(), there.name.clone()];
        Change::new(prompt, solution, Freedom::Place(name.to_string(), homes))
    }

    /// The edits of a module that uses the function: every call has a qualifier from then on
    fn followed(&self, user: usize, there: &Module) -> Vec<Edit> {
        let module = &self.project.modules[user];
        let old = |import: &&Import| import.module == self.module.name;
        let old = module.imports.iter().filter(old);
        let relisted = old.map(|import| relisted(&import.exposing, self.name, false));
        let mut edits: Vec<Edit> = relisted.collect();
        if !module.has_import(&there.name) {
            edits[0].text += &format!("\nimport {}", there.name);
        }
        let uses = self.project.uses(self.home, Space::Value, self.name).iter();
        let calls = uses.filter(|(place, it)| *place == user && it.role == Role::Used);
        let qualifier = qualifier_of(&there.name, module);
        edits.extend(calls.map(|(_, it)| Edit::new(it.start..it.name.start, &qualifier)));
        edits
    }
}

/// How the names of a module are written in another one
fn qualifier_of(name: &String, there: &Module) -> String {
    let import = there.imports.iter().find(|import| import.module == *name);
    format!("{}.", import.map_or(name, |import| &import.qualifier))
}

/// What a module exposes or an import lists, with a function more or less
fn relisted(exposing: &Exposing, name: &str, is_added: bool) -> Edit {
    let mut listed = exposing.clone();
    match is_added && !exposing.all {
        true => listed.items.insert(name.to_string()),
        false => listed.items.remove(name),
    };
    Edit::new(exposing.place.clone(), listed.shown())
}

pub fn functions(project: &Project) -> Vec<Target<'_>> {
    let modules = &project.modules;
    let reached = (0..modules.len()).map(|place| project.reached_from([place]));
    let reached: Vec<BTreeSet<usize>> = reached.collect();
    let mut targets = Vec::new();
    for (home, module) in modules.iter().enumerate() {
        for (name, place) in &module.functions {
            let users = project.users(home, Space::Value, name);
            let size = users.len();
            let moved = Moved {
                project,
                home,
                module,
                name,
                place,
                users,
            };
            let can_import = |to: &usize| reached[*to].is_disjoint(&moved.users) && *to != home;
            let fits = |to: &usize| can_import(to) && moved.fits(&modules[*to]);
            let known = |to: &usize| {
                let has_it = |user: &&usize| modules[**user].has_import(&modules[*to].name);
                moved.users.iter().filter(has_it).count()
            };
            // The module that most users import already
            let all = (0..modules.len()).filter(|_| moved.can_leave());
            if let Some(to) = all.filter(fits).max_by_key(known) {
                let there = &modules[to];
                let mut target = Target::new(module, name, size, move || moved.change(there));
                target.homes.push(&there.name);
                targets.push(target);
            }
        }
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::super::tests::{assert_has, change_of, solved, targets_of};
    use super::*;
    use crate::project::tests::project;

    const HOME: &str = "module Home exposing (Row, area, other)

import Html.Attributes as Attr exposing (class)
import Json.Decode as Decode


type alias Row =
    { x : Int }


{-| How large it is.
-}
area : Row -> Decode.Value -> String
area row value =
    -- of a row
    String.fromInt row.x ++ Attr.none (class \"a\") value


other : Int
other =
    1
";

    /// It has the imports that the function needs
    const PLACE: &str = "module Place exposing (one)

import Home as H
import Html.Attributes as Attr exposing (class, id)
import Json.Decode as Decode


one =
    1
";

    fn with_users(home: &str, place: &str) -> Project {
        project(&[
            ("Home.elm", home),
            ("Place.elm", place),
            ("Bare.elm", "module Bare exposing (..)\n\nimport Home as H exposing (area)\n\na = area (H.area 1)\n"),
            ("Both.elm", "module Both exposing (..)\n\nimport Home exposing (Row, area)\nimport Place as P exposing (one)\n\na = area Home.other\n"),
            ("Full.elm", "module Full exposing (..)\n\nimport Home\n\na = Home.area Home.other\n"),
        ])
    }

    #[test]
    fn a_function_moves_and_its_calls_follow() {
        let project = with_users(HOME, PLACE);
        let change = change_of(&project, "move-function", "area");
        let of =
            "from the module `Home` in `src/Home.elm` to the module `Place` in `src/Place.elm`";
        assert_has(&change.prompt, &["Move the function `area`", of]);
        let solved = |file: &str| solved(&project, &change, &format!("src/{file}.elm"));
        let home = solved("Home");
        assert_has(
            &home,
            &[
                "module Home exposing (Row, other)\n",
                "import Json.Decode as Decode",
            ],
        );
        assert!(
            !home.contains("area") && !home.contains("How large"),
            "{home}"
        );
        let place = solved("Place");
        let function = HOME
            .split("\n\n\n")
            .nth(2)
            .unwrap()
            .replace("Row ->", "H.Row ->");
        assert_has(
            &place,
            &[
                "module Place exposing (area, one)\n",
                &format!("1\n\n\n\n{function}\n"),
            ],
        );
        let bare = "import Home as H\nimport Place\n\na = Place.area (Place.area 1)\n";
        assert_has(&solved("Bare"), &[bare]);
        let both = "import Home exposing (Row)\nimport Place as P exposing (one)\n\na = P.area Home.other\n";
        assert_has(&solved("Both"), &[both]);
        let full = "import Home\nimport Place\n\na = Place.area Home.other\n";
        assert_has(&solved("Full"), &[full]);
    }

    #[test]
    fn a_function_stays_where_a_move_would_need_judgment() {
        let destinations = |project: &Project| {
            let targets = targets_of(project, "move-function").into_iter();
            let area = targets.filter(|it| it.name == "area");
            area.map(|it| format!("{} {}", it.homes[1], it.size))
                .collect::<Vec<_>>()
        };
        let moves = |home: &str, place: &str| destinations(&with_users(home, place));
        assert_eq!(moves(HOME, PLACE), ["Place 3"]);
        // Of two modules that could take it, the one that more of its users import
        let mut two = with_users(HOME, PLACE).modules;
        let also = PLACE.replace("module Place", "module Also");
        two.push(Module::read("src/Also.elm", &also));
        assert_eq!(
            destinations(&Project::of(two, Vec::new(), false)),
            ["Place 3"]
        );
        let home = |from: &str, to: &str| (HOME.replace(from, to), PLACE.to_string());
        let place = |from: &str, to: &str| (HOME.to_string(), PLACE.replace(from, to));
        for (what, (home, place)) in [
            (
                "its module calls it",
                home("other =\n    1", "other =\n    area 1"),
            ),
            (
                "nothing else is exposed",
                home("(Row, area, other)", "(area)"),
            ),
            (
                "a name does not leave the module",
                home("(Row, area,", "(area,"),
            ),
            (
                "an import is missing",
                place("import Json.Decode as Decode\n", ""),
            ),
            (
                "a qualifier is another one there",
                place("Json.Decode as Decode", "Json.Decode as D"),
            ),
            ("a name is not listed there", place("(class, id)", "(id)")),
            (
                "a name is declared there",
                place("one =", "class =\n    2\n\n\none ="),
            ),
            (
                "the destination has the name",
                place("one =\n    1", "one =\n    .area"),
            ),
            (
                "the own module is unknown there",
                place("import Home as H\n", ""),
            ),
            (
                "an import would go in a circle",
                place("import Html.", "import Full\nimport Html."),
            ),
        ] {
            assert!(moves(&home, &place).is_empty(), "{what}");
        }
        let unused = project(&[("Home.elm", HOME), ("Place.elm", PLACE)]);
        assert!(targets_of(&unused, "move-function").is_empty());
        let open =
            |text: &str| text.replace("import Json", "import Url exposing (..)\nimport Json");
        assert!(moves(&open(HOME), PLACE).is_empty());
        assert_eq!(moves(&open(HOME), &open(PLACE)).len(), 1);
    }
}
