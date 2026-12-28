//! What a build of a change that is not written yet has to look at.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{Workspace, TEST_DIRECTORY};
use crate::draft::Draft;

/// How many modules a project has that is compiled ahead of a change
const LARGE: usize = 300;

impl Workspace {
    /// The draft of the project in which the files at `texts` have those texts.
    /// The index has to hold the texts already. A build of it checks every
    /// module that can feel the change: the changed ones and those that import
    /// them, over any number of modules in between.
    pub fn draft_of(&self, texts: Vec<(PathBuf, Arc<str>)>) -> Draft {
        self.draft_from(texts, false)
    }

    /// Whether a build can have the file at a path, with those tests that none has
    fn is_in_builds(&self, path: &Path, left_out: &Option<PathBuf>) -> bool {
        let is_left_out = left_out.as_ref().is_some_and(|it| path.starts_with(it));
        !is_left_out && self.is_in_source_directory(path)
    }

    /// The tests of a package. elm-test picks the versions of what they use, so elm make
    /// cannot build them.
    fn left_out_of_builds(&self) -> Option<PathBuf> {
        let elm_json = self.elm_json();
        let is_package = elm_json.get("type").is_some_and(|kind| kind == "package");
        is_package.then(|| self.source_directory(TEST_DIRECTORY))
    }

    /// Those of some files that no build of the project has
    pub fn beyond_builds(&self, mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
        let left_out = self.left_out_of_builds();
        paths.retain(|path| !self.is_in_builds(path, &left_out));
        paths
    }

    /// The draft of the project as it is, where it is so large that the first
    /// build of a change can take long
    pub fn draft_to_ready(&self) -> Option<Draft> {
        let is_large = self.modules.len() >= LARGE;
        is_large.then(|| self.draft_from(Vec::new(), true))
    }

    /// What the compiler could check in a build of the modules `built`, where
    /// the ones at the paths `broken` have errors
    pub fn checked_of(&self, built: Vec<String>, broken: &[PathBuf]) -> Checked {
        let broken = broken.iter().filter_map(|path| self.module_at.get(path));
        let broken: Vec<&str> = broken.map(String::as_str).collect();
        let above = Imports::of(self).with_importers(broken.clone());
        let is_broken = |name: &str| broken.contains(&name);
        let is_reached = |name: &str| is_broken(name) || !above.contains(name);
        let read = self.with_imports(built.iter().map(String::as_str).collect());
        let (reached, unreached): (Vec<&str>, Vec<&str>) =
            read.into_iter().partition(|name| is_reached(name));
        let files = |names: Vec<&str>| {
            let paths = names.iter().map(|name| self.modules[*name].path.clone());
            paths.collect()
        };
        let (reached, unreached) = (files(reached), files(unreached));
        let whole = built.into_iter().filter(|name| !is_broken(name));
        let (checked, unchecked) = whole.partition(|name| !above.contains(name.as_str()));
        Checked {
            checked,
            unchecked,
            reached,
            unreached,
        }
    }

    /// Some modules of the project with all that they import
    fn with_imports<'a>(&'a self, names: Vec<&'a str>) -> BTreeSet<&'a str> {
        let mut found = BTreeSet::new();
        let mut next = names;
        while let Some(name) = next.pop() {
            let Some(module) = self.modules.get(name) else {
                continue;
            };
            if found.insert(name) {
                next.extend(
                    module
                        .imports
                        .iter()
                        .map(|import| import.module_name.as_str()),
                );
            }
        }
        found
    }

    /// A draft whose build checks what can feel the change, or the `whole` project
    fn draft_from(&self, texts: Vec<(PathBuf, Arc<str>)>, whole: bool) -> Draft {
        let imports = Imports::of(self);
        let changed = texts.iter().filter(|(path, _)| imports.has(path));
        let changed = changed.filter_map(|(path, _)| self.module_at.get(path));
        let at_the_top = imports.at_the_top(match whole {
            true => imports.modules(),
            false => changed.map(String::as_str).collect(),
        });
        let modules = at_the_top.into_iter().map(str::to_string).collect();
        let source_dirs = self.source_dirs.iter();
        let source_dirs = source_dirs
            .filter(|dir| imports.has(dir))
            .cloned()
            .collect();

        Draft {
            root: self.root_path.clone(),
            programs: self.programs.clone(),
            source_dirs,
            texts,
            modules,
        }
    }
}

/// What the compiler could check in a build. A module with an error is in none of these.
#[derive(Debug, Default)]
pub struct Checked {
    /// The modules that were built and compile, with all that they import
    pub checked: Vec<String>,
    /// Those that were to be built and import one with an error
    pub unchecked: Vec<String>,
    /// The files that the compiler read whole, and those of modules that import
    /// one with an error
    pub reached: Vec<PathBuf>,
    pub unreached: Vec<PathBuf>,
}

/// Which modules of a project import which, as far as a build has them
struct Imports<'a> {
    workspace: &'a Workspace,
    importers: HashMap<&'a str, Vec<&'a str>>,
    left_out: Option<PathBuf>,
}

impl<'a> Imports<'a> {
    fn of(workspace: &'a Workspace) -> Self {
        let mut imports = Imports {
            workspace,
            importers: HashMap::new(),
            left_out: workspace.left_out_of_builds(),
        };
        for name in imports.modules() {
            for import in &workspace.modules[name].imports {
                let importers = imports.importers.entry(&import.module_name);
                importers.or_default().push(name);
            }
        }
        imports
    }

    /// The modules that a build can have
    fn modules(&self) -> Vec<&'a str> {
        let modules = self.workspace.modules.iter();
        modules
            .filter(|(_, module)| self.has(&module.path))
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// Whether a build can have the module at a path
    fn has(&self, path: &Path) -> bool {
        self.workspace.is_in_builds(path, &self.left_out)
    }

    /// The modules of `begin` and all that import them, over any number of
    /// modules in between
    fn with_importers(&self, begin: Vec<&'a str>) -> HashSet<&'a str> {
        let mut reached: HashSet<&str> = begin.iter().copied().collect();
        let mut waiting = begin;
        while let Some(name) = waiting.pop() {
            let above = self.importers.get(name).into_iter().flatten();
            waiting.extend(above.filter(|name| reached.insert(name)));
        }
        reached
    }

    /// The modules that bring in those of `begin` and all that imports them:
    /// the ones that nothing imports
    fn at_the_top(&self, begin: Vec<&'a str>) -> BTreeSet<&'a str> {
        let mut reached = self.with_importers(begin);
        let is_top = |name: &&&str| !self.importers.contains_key(**name);
        let mut at_the_top: BTreeSet<&str> = reached.iter().filter(is_top).copied().collect();
        // Modules that import each other in a circle have none above them, so one of those comes along
        let mut waiting: Vec<&str> = at_the_top.iter().copied().collect();
        loop {
            while let Some(name) = waiting.pop() {
                if reached.remove(name) {
                    let imports = self.workspace.modules[name].imports.iter();
                    waiting.extend(imports.map(|import| import.module_name.as_str()));
                }
            }
            match reached.iter().min() {
                Some(name) => {
                    at_the_top.insert(name);
                    waiting.push(name);
                }
                None => return at_the_top,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::project;
    use std::collections::BTreeSet;
    use std::fs;
    use std::sync::Arc;

    #[test]
    fn a_draft_is_built_from_the_modules_that_nothing_imports() {
        let (dir, mut workspace) = project(&[]);
        let src = dir.path().join("src");
        for (name, imports) in [
            ("Main", &["Page", "Unrelated"][..]),
            ("Page", &["Color"]),
            ("Worker", &["Color"]),
            ("Color", &[]),
            ("Unrelated", &[]),
            ("Round", &["Circle"]),
            ("Circle", &["Round"]),
        ] {
            let imports: String = imports.iter().map(|it| format!("import {it}\n")).collect();
            let text = format!("module {name} exposing (..)\n\n{imports}\n\nx =\n    1\n");
            fs::write(src.join(format!("{name}.elm")), text).unwrap();
        }
        workspace.initialize().unwrap();
        let modules = |file: &str| {
            workspace
                .draft_of(vec![(src.join(file), Arc::from(""))])
                .modules
        };
        assert_eq!(modules("Color.elm"), ["Main", "Worker"]);
        assert_eq!(modules("Page.elm"), ["Main"]);
        assert_eq!(modules("Main.elm"), ["Main"]);
        assert_eq!(modules("Round.elm"), ["Circle"]);
        assert!(workspace.draft_of(Vec::new()).modules.is_empty());

        let checked_with = |broken: &str| {
            let found = workspace.checked_of(modules("Color.elm"), &[src.join(broken)]);
            (found.checked.join(" "), found.unchecked.join(" "))
        };
        let two = |checked: &str, unchecked: &str| (checked.to_string(), unchecked.to_string());
        assert_eq!(checked_with("Page.elm"), two("Worker", "Main"));
        assert_eq!(checked_with("Color.elm"), two("", "Main Worker"));
        assert_eq!(checked_with("Worker.elm"), two("Main", ""));
        let found = workspace.checked_of(modules("Color.elm"), &[src.join("Color.elm")]);
        let unreached: BTreeSet<_> = found.unreached.into_iter().collect();
        let above = ["Main.elm", "Page.elm", "Worker.elm"].map(|file| src.join(file));
        assert_eq!(unreached, BTreeSet::from(above));
        assert_eq!(found.reached.len(), 2);
        let found = workspace.checked_of(modules("Page.elm"), &[src.join("Page.elm")]);
        let read = ["Color.elm", "Page.elm", "Unrelated.elm"].map(|file| src.join(file));
        assert_eq!(found.reached, read);
        let whole = workspace.draft_from(Vec::new(), true).modules;
        assert!(["Main", "Worker"]
            .iter()
            .all(|top| whole.contains(&top.to_string())));
        assert!(!whole.contains(&"Color".to_string()));
    }
}
