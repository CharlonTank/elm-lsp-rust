//! The types of tasks. Each one finds targets in a project, words the request for the agent, and
//! makes the change itself: the solution that the plan builds, and that the result of a session
//! is compared with.

use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ops::Range;

use crate::elm::Module;
use crate::judge::Freedom;
use crate::project::Project;

mod moving;
mod renaming;
mod variants;

type Find = fn(&Project) -> Vec<Target<'_>>;

/// The types by their ids, each with what finds its targets
pub const TYPES: [(&str, Find); 6] = [
    ("rename-shared-function", renaming::functions),
    ("rename-field", renaming::fields),
    ("add-variant", variants::to_extend),
    ("rename-type", renaming::types),
    ("move-function", moving::functions),
    ("remove-variant", variants::to_remove),
];

/// A stretch of a text, and what takes its place
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Edit {
    pub from: usize,
    pub to: usize,
    pub text: String,
}

/// The edits of each file, by its path from the root of the project
pub type Edits = BTreeMap<String, Vec<Edit>>;

impl Edit {
    fn new(place: Range<usize>, text: impl Into<String>) -> Self {
        let (from, to, text) = (place.start, place.end, text.into());
        Self { from, to, text }
    }
}

/// The text with the edits made. One that lies in another is made with that one.
pub fn edited(text: &str, edits: &[Edit]) -> String {
    let mut edits: Vec<&Edit> = edits.iter().collect();
    edits.sort_by_key(|edit| (edit.from, edit.to > edit.from, Reverse(edit.to)));
    let (mut written, mut at) = (String::new(), 0);
    for edit in edits {
        if edit.from >= at {
            written = written + &text[at..edit.from] + &edit.text;
            at = edit.to;
        }
    }
    written + &text[at..]
}

/// What an agent is asked, and what becomes of the project where it does that
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Change {
    pub prompt: String,
    pub solution: Edits,
    pub freedom: Freedom,
}

impl Change {
    pub fn new(prompt: String, solution: Edits, freedom: Freedom) -> Self {
        Self {
            prompt,
            solution,
            freedom,
        }
    }
}

/// What a task can be about
pub struct Target<'p> {
    pub name: &'p str,
    /// How many files the change involves
    pub size: usize,
    make: Box<dyn Fn() -> Change + 'p>,
    /// The modules that declare it, before the change and after it
    homes: Vec<&'p str>,
    is_field: bool,
}

impl<'p> Target<'p> {
    fn new(home: &'p Module, name: &'p str, size: usize, make: impl Fn() -> Change + 'p) -> Self {
        let (make, homes, is_field) = (Box::new(make), vec![home.name.as_str()], false);
        Self {
            name,
            size,
            make,
            homes,
            is_field,
        }
    }

    pub fn change(&self) -> Change {
        (self.make)()
    }

    /// Whether the check command compiles every file that the change can break. Its verdict
    /// would say nothing of what the change left behind in another one.
    pub fn is_checked(&self, project: &Project) -> bool {
        let can_break = |module: &Module| match self.is_field {
            // A field is used without an import of the module that declares it
            true => module.words.contains(self.name),
            false => self.homes.iter().any(|home| module.has_import(home)),
        };
        !project.outsiders.iter().any(can_break)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::project::tests::project;

    pub fn targets_of<'p>(project: &'p Project, id: &str) -> Vec<Target<'p>> {
        let (_, find) = TYPES.iter().find(|(name, _)| *name == id).unwrap();
        find(project)
    }

    /// The change of the largest target with this name, or of the first one
    pub fn change_of(project: &Project, id: &str, name: &str) -> Change {
        let targets = targets_of(project, id).into_iter();
        let named = targets.rev().filter(|target| target.name == name);
        named.max_by_key(|target| target.size).unwrap().change()
    }

    /// A module as a solution leaves it
    pub fn solved(project: &Project, change: &Change, file: &str) -> String {
        let mut modules = project.modules.iter();
        let module = modules.find(|module| module.file == file).unwrap();
        edited(
            &module.text,
            change.solution.get(file).map_or(&[], Vec::as_slice),
        )
    }

    /// Fails where a text lacks one of these parts
    #[track_caller]
    pub fn assert_has(text: &str, parts: &[&str]) {
        for part in parts {
            assert!(text.contains(part), "no {part:?} in\n{text}");
        }
    }

    #[test]
    fn edits_are_made_from_the_first_on_and_one_inside_another_with_that_one() {
        let edit = |from, to, text: &str| Edit::new(from..to, text);
        let (last, whole, inside) = (edit(9, 9, "!"), edit(2, 6, "-"), edit(3, 4, "lost"));
        let edits = [last, whole, inside, edit(6, 7, "+"), edit(6, 6, "_")];
        assert_eq!(edited("0123456789", &edits), "01-_+78!9");
        assert_eq!(edited("same", &[]), "same");
    }

    #[test]
    fn a_target_counts_where_no_file_outside_of_the_build_uses_it() {
        let mut project = project(&[
            ("Lib.elm", "module Lib exposing (..)\n"),
            ("Far.elm", "module Far exposing (..)\n"),
        ]);
        let outsider = "module Dev exposing (..)\n\nimport Far\n\ntwo = .label\n";
        project.outsiders = vec![Module::read("Dev.elm", outsider)];
        let nothing = || Change::new(String::new(), Edits::new(), Freedom::None);
        let is_checked = |home: usize, name: &str, others: &[&str], is_field| {
            let mut target = Target::new(&project.modules[home], name, 1, nothing);
            target.homes.extend(others);
            target.is_field = is_field;
            target.is_checked(&project)
        };
        let (far, lib) = (0, 1);
        assert!(is_checked(lib, "label", &[], false));
        assert!(!is_checked(far, "other", &[], false));
        assert!(!is_checked(lib, "other", &["Far"], false));
        assert!(!is_checked(lib, "label", &[], true));
        assert!(is_checked(far, "size", &[], true));
    }
}
