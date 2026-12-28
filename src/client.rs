//! A client of the program: an agent in its session. It names its project once, by the
//! first file that it gives in full. The answers name their files from the root of the
//! project, and so can every later call.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::files;
use crate::parallel::locked;
use crate::telling::told::Told;
use crate::tools::shape::{Arguments, Field};

/// The arguments that say where a file is or goes
const PATHS: [&str; 4] = ["file_path", "new_path", "old_path", "target_module"];

pub(crate) struct Client {
    pub told: Arc<Mutex<Told>>,
    /// Where the program was started
    directory: PathBuf,
    project: Mutex<Option<PathBuf>>,
}

impl Client {
    /// One that works in a directory, whose project is known from the start
    pub(crate) fn new(directory: PathBuf) -> Self {
        Self {
            told: Arc::default(),
            project: Mutex::new(files::project_of(&directory.join("elm.json"))),
            directory,
        }
    }

    /// The arguments of a call with its files in full. The elm.json stands for the
    /// project where a tool can do without a file. `drafted` is that of the draft which the
    /// call names.
    pub(crate) fn in_full(
        &self,
        input: &[Field],
        mut given: Arguments,
        drafted: Option<PathBuf>,
    ) -> Arguments {
        let mut project = locked(&self.project);
        let is_drafted = drafted.is_some();
        if is_drafted {
            *project = drafted;
        }
        for name in PATHS {
            if let Some(Value::String(path)) = given.get_mut(name) {
                *path = self.path_of(&mut project, path);
            }
        }
        let file = input.iter().find(|field| field.name == "file_path");
        if let (Some(root), true) = (&*project, file.is_some_and(|file| !file.is_required)) {
            let whole = || root.join("elm.json").to_string_lossy().into();
            given.entry("file_path").or_insert_with(whole);
        }
        // The other edits are in the project of the first one, and those beside something
        // else or for a draft in the project of that
        let is_first = file.is_none() && !is_drafted;
        let edits = given.get_mut("edits").filter(|_| is_first);
        let first = edits.and_then(|edits| edits.get_mut(0)?.get_mut("file"));
        if let Some(Value::String(path)) = first {
            *path = self.path_of(&mut project, path);
        }
        given
    }

    fn path_of(&self, project: &mut Option<PathBuf>, given: &str) -> String {
        let path = match project.as_ref().filter(|_| !Path::new(given).is_absolute()) {
            Some(root) => self.place_of(root, given),
            None => files::absolute(self.directory.join(given)),
        };
        if let Some(root) = files::project_of(&path) {
            *project = Some(root);
        }
        path.to_string_lossy().into_owned()
    }

    /// Where a file is, in the project before the working directory. One that is not
    /// there goes where its directory is.
    fn place_of(&self, root: &Path, given: &str) -> PathBuf {
        let mut places = files::directories_of(root);
        places.push(self.directory.clone());
        let places = places.into_iter();
        let mut places: Vec<PathBuf> = places.map(|it| files::absolute(it.join(given))).collect();
        let is_there = |place: &PathBuf| place.exists();
        let could_be = |place: &PathBuf| place.parent().is_some_and(Path::exists);
        let found = places.iter().position(is_there);
        let found = found.or_else(|| places.iter().position(could_be));
        places.swap_remove(found.unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::normalized;
    use crate::test_support::{real_place, write};
    use crate::tools::shape::Shape;
    use serde_json::json;
    use tempfile::TempDir;

    #[test]
    fn a_client_names_its_project_once() {
        let directory = TempDir::new().unwrap();
        let at = real_place(directory.path());
        for (name, text) in [
            (
                "app/elm.json",
                r#"{ "source-directories": ["src", "../shared"] }"#,
            ),
            ("app/src/A.elm", ""),
            ("app/tests/T.elm", ""),
            ("shared/S.elm", ""),
        ] {
            write(&at.join(name), text);
        }
        let input = [
            Field::new("file_path", Shape::Text, "").optional(),
            Field::new("target_module", Shape::Text, "").optional(),
        ];
        let client = Client::new(at.clone());
        let full = |given: Value| {
            let given = client.in_full(&input, given.as_object().unwrap().clone(), None);
            Value::Object(given)
        };
        let path = |name: &str| normalized(&at.join(name)).to_str().unwrap().to_string();
        // Nothing tells the project yet
        assert_eq!(full(json!({})), json!({}));
        assert_eq!(
            full(json!({ "file_path": "src/A.elm" })),
            json!({ "file_path": path("src/A.elm") })
        );
        full(json!({ "file_path": path("app/src/A.elm") }));
        assert_eq!(
            full(json!({ "target_module": "A.elm" })),
            json!({ "file_path": path("app/elm.json"), "target_module": path("app/src/A.elm") })
        );
        for (given, meant) in [
            ("src/A.elm", "app/src/A.elm"),
            ("tests/T.elm", "app/tests/T.elm"),
            ("S.elm", "shared/S.elm"),
            ("src/New.elm", "app/src/New.elm"),
        ] {
            assert_eq!(
                full(json!({ "file_path": given })),
                json!({ "file_path": path(meant) })
            );
        }
        // Without a file of its own, a tool has the first edit tell the project
        let edits = json!([{ "file": "src/A.elm" }, { "file": "S.elm" }]);
        let given = json!({ "edits": edits }).as_object().unwrap().clone();
        let edits = client.in_full(&[], given, None);
        assert_eq!(
            Value::Object(edits),
            json!({ "edits": [{ "file": path("app/src/A.elm") }, { "file": "S.elm" }] })
        );
    }
}
