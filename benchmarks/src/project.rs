//! The modules of an Elm project, and where each name that one of them declares stands in all

use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::{DirEntry, WalkDir};

use crate::config::below;
use crate::elm::{Import, Mention, Module, Role, Space, Type};
use crate::files::{at, read};

#[derive(Debug, Default)]
pub struct Project {
    /// In the order of their paths
    pub modules: Vec<Module>,
    /// The Elm files beside them, whose names lead nowhere
    pub outsiders: Vec<Module>,
    pub is_lamdera: bool,
    places: HashMap<String, usize>,
    uses: HashMap<(usize, Space, String), Vec<(usize, Mention)>>,
}

/// The directories of the code and of its tests, below the root
pub fn source_directories(root: &Path) -> Result<Vec<PathBuf>, String> {
    let elm: Value = read(&root.join("elm.json"))?;
    let mut names = match elm["source-directories"].as_array() {
        Some(names) => names.iter().filter_map(Value::as_str).collect(),
        // A package has no list of them
        None => vec!["src"],
    };
    names.push("tests");
    // A session's changes elsewhere would not be seen
    let checked = |name: &&str| {
        let problem = format!("the source directory {name} is outside of the Elm root");
        below(Path::new(name)).ok_or(problem)
    };
    names.iter().map(checked).collect()
}

fn is_read(entry: &DirEntry) -> bool {
    let name = entry.file_name().to_string_lossy();
    let is_other = name.starts_with('.') || name == "elm-stuff" || name == "node_modules";
    entry.depth() == 0 || !is_other
}

impl Project {
    /// Reads all Elm files below a directory. Those that elm.json names no directory for, or
    /// that a link leads to, are outsiders.
    pub fn read(root: &Path) -> Result<Self, String> {
        let sources = source_directories(root)?;
        let elm: Value = read(&root.join("elm.json"))?;
        let root = root.canonicalize().map_err(at(root))?;
        let (mut modules, mut outsiders) = (Vec::new(), Vec::new());
        let entries = WalkDir::new(&root).follow_links(true).into_iter();
        for entry in entries.filter_entry(is_read).flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|it| it != "elm") || !path.is_file() {
                continue;
            }
            let file = path.strip_prefix(&root).unwrap_or(path);
            let text = fs::read_to_string(path).map_err(at(path))?;
            let module = Module::read(&file.to_string_lossy(), &text);
            let is_itself = path.canonicalize().is_ok_and(|real| real == path);
            match is_itself && sources.iter().any(|source| file.starts_with(source)) {
                true => modules.push(module),
                false => outsiders.push(module),
            }
        }
        let is_lamdera = !elm["dependencies"]["direct"]["lamdera/core"].is_null();
        Ok(Self::of(modules, outsiders, is_lamdera))
    }

    pub fn of(mut modules: Vec<Module>, outsiders: Vec<Module>, is_lamdera: bool) -> Self {
        modules.sort_by(|one, other| one.file.cmp(&other.file));
        let names = modules.iter().map(|module| module.name.clone());
        let mut project = Self {
            places: names.zip(0..).collect(),
            modules,
            outsiders,
            is_lamdera,
            uses: HashMap::new(),
        };
        let mut uses: HashMap<_, Vec<_>> = HashMap::new();
        for (place, module) in project.modules.iter().enumerate() {
            for mention in &module.mentions {
                let Some(home) = project.home_of(place, mention) else {
                    continue;
                };
                let symbol = (home, mention.space, module.split(mention).1.to_string());
                let uses = uses.entry(symbol).or_default();
                uses.push((place, mention.clone()));
            }
        }
        project.uses = uses;
        project
    }

    /// The project of these modules alone, with the others outside of it
    pub fn within(self, places: &BTreeSet<usize>) -> Self {
        let modules = self.modules.into_iter().enumerate();
        let (inside, left): (Vec<_>, Vec<_>) = modules.partition(|(at, _)| places.contains(at));
        let [inside, left] = [inside, left].map(|it| it.into_iter().map(|(_, module)| module));
        let outsiders = left.chain(self.outsiders).collect();
        Self::of(inside.collect(), outsiders, self.is_lamdera)
    }

    /// Whether the code has a word somewhere
    pub fn has(&self, word: &str) -> bool {
        let mut modules = self.modules.iter();
        modules.any(|module| module.words.contains(word))
    }

    pub fn place_of(&self, module: &str) -> Option<usize> {
        self.places.get(module).copied()
    }

    /// Every type of the project with the place of its module
    pub fn types(&self) -> impl Iterator<Item = (usize, &Type)> {
        let modules = self.modules.iter().enumerate();
        modules.flat_map(|(home, module)| module.types.iter().map(move |it| (home, it)))
    }

    /// The module that an import takes this name from, where it has it and exposes it
    fn giver(&self, import: &Import, space: Space, name: &str, is_bare: bool) -> Option<usize> {
        let place = self.place_of(&import.module)?;
        let home = &self.modules[place];
        let item = home.item(space, name)?;
        let is_given = home.exposing.gives(&item) && (!is_bare || import.exposing.gives(&item));
        is_given.then_some(place)
    }

    /// The module of the project that declares what a name stands for
    pub fn home_of(&self, place: usize, mention: &Mention) -> Option<usize> {
        let module = &self.modules[place];
        let (qualifier, name) = module.split(mention);
        let (space, is_bare) = (mention.space, qualifier.is_empty());
        if let Role::Listed(import) = mention.role {
            return self.giver(module.imports.get(import)?, space, name, false);
        }
        // What a module declares itself wins over what it imports
        if is_bare && module.item(space, name).is_some() {
            return Some(place);
        }
        let imports = module.imports.iter();
        let mut imports = imports.filter(|it| is_bare || it.qualifier == qualifier);
        imports.find_map(|import| self.giver(import, space, name, is_bare))
    }

    /// Every place where a name of a module stands, its declaration too
    pub fn uses(&self, home: usize, space: Space, name: &str) -> &[(usize, Mention)] {
        let uses = self.uses.get(&(home, space, name.to_string()));
        uses.map_or(&[], Vec::as_slice)
    }

    /// The other modules that name it
    pub fn users(&self, home: usize, space: Space, name: &str) -> BTreeSet<usize> {
        let users = self.uses(home, space, name).iter().map(|(place, _)| *place);
        users.filter(|user| *user != home).collect()
    }

    /// These modules and all that they import, directly or not
    pub fn reached_from(&self, start: impl IntoIterator<Item = usize>) -> BTreeSet<usize> {
        let mut left: Vec<usize> = start.into_iter().collect();
        let mut reached = BTreeSet::new();
        while let Some(place) = left.pop() {
            if reached.insert(place) {
                let imports = self.modules[place].imports.iter();
                left.extend(imports.filter_map(|import| self.place_of(&import.module)));
            }
        }
        reached
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A project of these modules, each with its path below src
    pub fn project(modules: &[(&str, &str)]) -> Project {
        let modules = modules.iter();
        let read = modules.map(|(file, text)| Module::read(&format!("src/{file}"), text));
        Project::of(read.collect(), Vec::new(), false)
    }

    /// The places of a name, each as its file with the text that stands there
    fn places(project: &Project, of: &str, space: Space, name: &str) -> Vec<String> {
        let home = project.place_of(of).unwrap();
        let uses = project.uses(home, space, name).iter();
        let places = uses.map(|(place, it)| {
            let module = &project.modules[*place];
            format!("{} {}", module.name, &module.text[it.start..it.name.end])
        });
        places.collect()
    }

    #[test]
    fn a_name_is_followed_to_the_module_that_declares_it() {
        let project = project(&[
            (
                "Lib.elm",
                "module Lib exposing (Point, Shape(..), size)\n\ntype Shape = Dot | Shape\n\ntype alias Point = { x : Int }\n\nsize : Shape -> Int\nsize shape = hidden\n\nhidden = 1\n",
            ),
            (
                "Named.elm",
                "module Named exposing (..)\n\nimport Lib as L exposing (Point, Shape(..), size)\nimport Other\n\nuse : Shape -> Point\nuse shape =\n    case shape of\n        Dot -> Point (size Dot)\n        L.Shape -> Point (Other.size + L.size shape)\n",
            ),
            (
                "Open.elm",
                "module Open exposing (..)\n\nimport Lib exposing (..)\nimport Html exposing (..)\n\ntype Dot = Round\n\nuse = { size | x = hidden }\n\nother size = size\n\ndot = Dot\n",
            ),
            ("Other.elm", "module Other exposing (..)\n\nimport Lib exposing (Shape)\n\nsize = Lib.hidden Dot\n\nsame = size\n"),
            ("Main.elm", "module Main exposing (..)\n\nimport Named\n"),
        ]);
        assert_eq!(
            places(&project, "Lib", Space::Value, "size"),
            [
                "Lib size",
                "Lib size",
                "Lib size",
                "Named size",
                "Named size",
                "Named L.size",
                "Open size"
            ]
        );
        // The module keeps this one to itself
        assert_eq!(
            places(&project, "Lib", Space::Value, "hidden"),
            ["Lib hidden", "Lib hidden"]
        );
        assert_eq!(
            places(&project, "Other", Space::Value, "size"),
            ["Named Other.size", "Other size", "Other size"]
        );
        // A variant can have the name of its type or of another one, and an alias of a record
        // is a function too
        assert_eq!(
            places(&project, "Lib", Space::Constructor, "Shape"),
            ["Lib Shape", "Named L.Shape"]
        );
        assert_eq!(
            places(&project, "Lib", Space::Constructor, "Dot"),
            ["Lib Dot", "Named Dot", "Named Dot", "Open Dot"]
        );
        assert_eq!(
            places(&project, "Lib", Space::Constructor, "Point"),
            ["Named Point", "Named Point"]
        );
        assert_eq!(places(&project, "Lib", Space::Type, "Shape").len(), 6);
        let names = |places: BTreeSet<usize>| {
            let names = places
                .iter()
                .map(|place| project.modules[*place].name.clone());
            names.collect::<Vec<_>>().join(" ")
        };
        let lib = project.place_of("Lib").unwrap();
        assert_eq!(
            names(project.users(lib, Space::Value, "size")),
            "Named Open"
        );
        let main = project.place_of("Main");
        assert_eq!(names(project.reached_from(main)), "Lib Main Named Other");
    }

    #[test]
    fn a_project_is_read_from_the_directories_that_its_elm_json_names() {
        let directory = TempDir::new().unwrap();
        let write = |file: &str, text: &str| {
            let path = directory.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        let elm = |directories: &str| {
            format!(
                r#"{{ "source-directories": {directories}, "dependencies": {{ "direct": {{ "lamdera/core": "1.0.0" }} }} }}"#
            )
        };
        write("elm.json", &elm(r#"["./app"]"#));
        write("app/B.elm", "module B exposing (..)\n");
        write("app/A.elm", "module A exposing (..)\n");
        write("app/notes.txt", "module C exposing (..)\n");
        write("tests/T.elm", "module T exposing (..)\n");
        write("examples/E.elm", "module E exposing (..)\n");
        write("app/elm-stuff/S.elm", "module S exposing (..)\n");
        let linked = directory.path().join("app/Linked");
        std::os::unix::fs::symlink(directory.path().join("examples"), linked).unwrap();
        let project = Project::read(directory.path()).unwrap();
        let files = |modules: &[Module]| {
            let mut files: Vec<_> = modules.iter().map(|it| it.file.clone()).collect();
            files.sort();
            files
        };
        assert_eq!(
            files(&project.modules),
            ["app/A.elm", "app/B.elm", "tests/T.elm"]
        );
        assert_eq!(
            files(&project.outsiders),
            ["app/Linked/E.elm", "examples/E.elm"]
        );
        assert!(project.is_lamdera);
        let project = project.within(&BTreeSet::from([1]));
        assert_eq!(files(&project.modules), ["app/B.elm"]);
        assert_eq!((project.outsiders.len(), project.is_lamdera), (4, true));
        write("elm.json", &elm(r#"["app", "../shared"]"#));
        let refused = Project::read(directory.path()).unwrap_err();
        assert!(
            refused.ends_with("the source directory ../shared is outside of the Elm root"),
            "{refused}"
        );
        write("elm.json", "{}");
        assert_eq!(
            files(&Project::read(directory.path()).unwrap().modules),
            ["tests/T.elm"]
        );
    }
}
