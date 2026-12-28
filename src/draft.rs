//! The draft of a project: the project as a change would leave it, which is
//! compiled before any of its files is written.
//!
//! The draft lies under elm-stuff and is made of links to the project's files.
//! Only a file that the change touches is a file of its own there, so a draft
//! costs next to nothing, however large the project is, and the compiler keeps
//! the cache of one build for the next.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use lsp_types::{Range, Url};

use crate::diagnostics::{
    build_with, elm_json_of, in_words, read_report, with_test_dependencies, ElmMakeOutput,
    NoVerdict,
};
use crate::programs::Programs;

/// Where the draft of a project lies, below its elm-stuff, and the file by
/// which one server after the other builds a draft there
const DRAFT: &str = "elm-lsp-draft";
const TURN: &str = "elm-lsp-draft.lock";

/// The directory of the module that imports all that a build has to check
const ENTRY_DIRECTORY: &str = "elm-lsp-entry";

/// That module. One import for each module to check makes one build of them all,
/// and the compiler finds each one by its name, where the path of a link would
/// lead it out of the draft.
const ENTRY: &str = "ElmLspDraft";

/// What a build of a draft needs to know of its project
#[derive(Debug)]
pub struct Draft {
    pub root: PathBuf,
    /// Where the compiler of the project is found
    pub programs: Programs,
    /// The source directories, tests among them where the build includes it
    pub source_dirs: Vec<PathBuf>,
    /// The new text of each file that the change touches
    pub texts: Vec<(PathBuf, Arc<str>)>,
    /// The modules to check, with all that they import
    pub modules: Vec<String>,
}

/// A problem that the compiler found in a draft
#[derive(Debug, Clone, PartialEq)]
pub struct DraftProblem {
    /// The project's file that it is in, or none where the compiler names no file
    pub uri: Option<Url>,
    pub title: String,
    /// In the text of the draft. The compiler counts a column in characters.
    pub range: Range,
    pub message: String,
}

/// An error without what changes where other code has moved it: its file, its title and what
/// its message says
pub(crate) type Signature = (Option<Url>, String, String);

/// All the errors that a project has, each with how many read like it
pub(crate) type Errors = Arc<HashMap<Signature, usize>>;

impl DraftProblem {
    pub(crate) fn signature(&self) -> Signature {
        let says = without_line_numbers(&self.message);
        (self.uri.clone(), self.title.clone(), says)
    }
}

/// How many of some errors read the same
pub(crate) fn counted(errors: impl IntoIterator<Item = Signature>) -> Errors {
    let mut counts = HashMap::new();
    for error in errors {
        *counts.entry(error).or_default() += 1;
    }
    Arc::new(counts)
}

/// A message without the numbers of the lines of code in it, as in "12| code", and without
/// the blanks, some of which go with the width of those
pub(crate) fn without_line_numbers(message: &str) -> String {
    let lines = message.lines().map(|line| {
        let numbered = line.trim_start();
        let behind = numbered.trim_start_matches(|letter: char| letter.is_ascii_digit());
        let is_numbered = behind.len() < numbered.len();
        let code = behind.strip_prefix('|').filter(|_| is_numbered);
        code.unwrap_or(line)
    });
    let letters = lines.flat_map(str::chars);
    letters.filter(|letter| !letter.is_whitespace()).collect()
}

/// What is a file or a directory of its own in the draft, by its path below
/// the directory that is mirrored. All else is a link.
type Own<'a> = BTreeMap<PathBuf, Option<&'a str>>;

/// Compile a draft. An `Err` means that there is no verdict, which must never
/// look like a clean build.
pub fn check(draft: &Draft) -> Result<Vec<DraftProblem>, NoVerdict> {
    let elm_json = elm_json_of(&draft.root)?;
    let elm_stuff = draft.root.join("elm-stuff");
    let directory = elm_stuff.join(DRAFT);
    // It ends with this function, or with the process
    let _turn = turn_in(&elm_stuff)
        .map_err(|e| NoVerdict::Other(format!("The turn to build a draft did not come: {e}")))?;
    let is_package = elm_json.get("type").and_then(|t| t.as_str()) == Some("package");
    let places = places_of(draft);
    let entry_directory = if is_package {
        PathBuf::from("src")
    } else {
        PathBuf::from(ENTRY_DIRECTORY)
    };
    let entry = entry_directory.join(format!("{ENTRY}.elm"));

    lay_out(draft, &directory, &places, &entry, &elm_json, is_package).map_err(|e| {
        NoVerdict::Other(format!(
            "The draft of the project could not be written at {}: {}",
            directory.display(),
            e
        ))
    })?;

    let entry = entry.to_string_lossy();
    match build_with(&draft.programs, &elm_json, &directory, &entry)? {
        None => Ok(Vec::new()),
        Some(said) => {
            let report = read_report(&said).map_err(NoVerdict::Other)?;
            Ok(problems_in(report, &directory, &places))
        }
    }
}

/// Wait until no other server builds a draft in this directory. Each agent can
/// have a server of its own for the same project, and the text of one draft
/// would be compiled for another.
fn turn_in(elm_stuff: &Path) -> io::Result<Option<File>> {
    std::fs::create_dir_all(elm_stuff)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(elm_stuff.join(TURN))?;
    match file.lock() {
        Ok(()) => Ok(Some(file)),
        // A disk without locks, as some over a network are
        Err(e) if e.kind() == io::ErrorKind::Unsupported => Ok(None),
        Err(e) => Err(e),
    }
}

/// Where each source directory of the project stands in the draft: at its own
/// path below the project's root, or beside them where it lies outside of it
fn places_of(draft: &Draft) -> Vec<(PathBuf, PathBuf)> {
    draft
        .source_dirs
        .iter()
        .enumerate()
        .map(|(index, dir)| {
            let place = match dir.strip_prefix(&draft.root) {
                Ok(below) => below.to_path_buf(),
                Err(_) => PathBuf::from(format!("elm-lsp-outside-{index}")),
            };
            (dir.clone(), place)
        })
        .collect()
}

/// Bring the draft's directory in step with the project and the change
fn lay_out(
    draft: &Draft,
    directory: &Path,
    places: &[(PathBuf, PathBuf)],
    entry: &Path,
    elm_json: &serde_json::Value,
    is_package: bool,
) -> io::Result<()> {
    std::fs::create_dir_all(directory)?;

    let entry_text = entry_that_imports(&draft.modules);
    if !is_package {
        real_directory(&directory.join(ENTRY_DIRECTORY))?;
        write_if_new(&directory.join(entry), &entry_text)?;
    }

    let mut done: Vec<&PathBuf> = Vec::new();
    let mut by_depth: Vec<&(PathBuf, PathBuf)> = places.iter().collect();
    by_depth.sort_by_key(|(dir, _)| dir.components().count());
    for (dir, place) in by_depth {
        // A source directory inside another one is laid out with that one
        if done.iter().any(|outer| dir.starts_with(outer)) {
            continue;
        }
        done.push(dir);
        let mut own = own_in(dir, draft);
        if is_package && place == Path::new("src") {
            own.insert(PathBuf::from(format!("{ENTRY}.elm")), Some(&entry_text));
        }
        let at_the_root = place == Path::new("");
        mirror(dir, &directory.join(place), own, at_the_root)?;
    }

    let elm_json = match is_package {
        true => elm_json.clone(),
        false => elm_json_with_entry(elm_json, places),
    };
    write_if_new(&directory.join("elm.json"), &format!("{elm_json:#}"))
}

/// The text of the module by which a build checks these ones
fn entry_that_imports(modules: &[String]) -> String {
    let imports = modules.iter().map(|name| format!("import {name}\n"));
    let imports: String = imports.collect();
    // The compiler takes no module without a declaration
    format!("module {ENTRY} exposing (..)\n\n{imports}\n\nchecked : ()\nchecked =\n    ()\n")
}

/// What is own in the draft of a source directory: the source directories
/// inside it, and the files that the change touches
fn own_in<'a>(dir: &Path, draft: &'a Draft) -> Own<'a> {
    let dirs = draft.source_dirs.iter().map(|inner| (inner, None));
    let files = draft
        .texts
        .iter()
        .map(|(path, text)| (path, Some(&**text)));
    let own = dirs.chain(files).filter_map(|(path, text)| {
        let below = path.strip_prefix(dir).ok()?;
        (path != dir).then(|| (below.to_path_buf(), text))
    });
    own.collect()
}

/// The elm.json of an application for its draft, which has the directory of
/// the entry module as well
fn elm_json_with_entry(
    elm_json: &serde_json::Value,
    places: &[(PathBuf, PathBuf)],
) -> serde_json::Value {
    let places = places
        .iter()
        .map(|(_, place)| match place.to_string_lossy() {
            here if here.is_empty() => ".".to_string(),
            below => below.to_string(),
        });
    let entry = std::iter::once(ENTRY_DIRECTORY.to_string());
    let mut elm_json = with_test_dependencies(elm_json);
    elm_json["source-directories"] = entry.chain(places).collect::<Vec<String>>().into();
    elm_json
}

/// Make `to` hold what `from` holds, by links, except for what is its own.
/// `at_the_root` says that `to` is the draft's directory itself, which has
/// more in it than the source files.
fn mirror(from: &Path, to: &Path, own: Own, at_the_root: bool) -> io::Result<()> {
    real_directory(to)?;
    let (files, directories) = by_first_part(own);
    let ours = ["elm-stuff", "elm.json", ENTRY_DIRECTORY];
    let is_no_link = |name: &OsString| {
        files.contains_key(name)
            || directories.contains_key(name)
            || (at_the_root && ours.iter().any(|ours| name == ours))
    };

    let mut linked: HashSet<OsString> = HashSet::new();
    match std::fs::read_dir(from) {
        Ok(entries) => {
            for entry in entries {
                let name = entry?.file_name();
                if !is_no_link(&name) {
                    linked.insert(name);
                }
            }
        }
        // A directory that the change makes
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    for entry in std::fs::read_dir(to)? {
        let name = entry?.file_name();
        if !is_no_link(&name) && !linked.contains(&name) {
            remove(&to.join(&name))?;
        }
    }
    for name in &linked {
        link(&from.join(name), &to.join(name))?;
    }
    for (name, text) in &files {
        write_if_new(&to.join(name), text)?;
    }
    for (name, below) in directories {
        mirror(&from.join(&name), &to.join(&name), below, false)?;
    }
    Ok(())
}

/// What is own in a directory: the files in it, and in each directory in it
/// what is own there
fn by_first_part<'a>(own: Own<'a>) -> (BTreeMap<OsString, &'a str>, BTreeMap<OsString, Own<'a>>) {
    let mut files: BTreeMap<OsString, &str> = BTreeMap::new();
    let mut directories: BTreeMap<OsString, Own> = BTreeMap::new();
    for (path, text) in own {
        let mut parts = path.components();
        let Some(first) = parts.next().map(|part| part.as_os_str().to_os_string()) else {
            continue;
        };
        let rest = parts.as_path().to_path_buf();
        match (text, rest.as_os_str().is_empty()) {
            (Some(text), true) => {
                files.insert(first, text);
            }
            (None, true) => {
                directories.entry(first).or_default();
            }
            (_, false) => {
                directories.entry(first).or_default().insert(rest, text);
            }
        }
    }
    (files, directories)
}

/// Have a directory at `path` that is no link to one
fn real_directory(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(found) if found.is_dir() => Ok(()),
        Ok(_) => {
            remove(path)?;
            std::fs::create_dir_all(path)
        }
        Err(_) => std::fs::create_dir_all(path),
    }
}

/// Write a file that has another text, or is a link. One that has the text keeps
/// its date, by which the compiler knows that it has not changed.
fn write_if_new(path: &Path, text: &str) -> io::Result<()> {
    let is_file = std::fs::symlink_metadata(path).is_ok_and(|found| found.is_file());
    if is_file && std::fs::read(path).is_ok_and(|held| held == text.as_bytes()) {
        return Ok(());
    }
    // Written through a link, the text would go into the project's own file
    remove(path)?;
    std::fs::write(path, text)
}

/// Remove what is at `path`, a link and not what it leads to
fn remove(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(found) if found.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(_) => Ok(()),
    }
}

/// Have a link to `original` at a path
#[cfg(unix)]
fn link(original: &Path, at: &Path) -> io::Result<()> {
    if std::fs::read_link(at).is_ok_and(|there| there == original) {
        return Ok(());
    }
    remove(at)?;
    std::os::unix::fs::symlink(original, at)
}

/// Few users may make such a link on Windows. There a file gets a second name, and a
/// directory is one of its own. An editor can put a new file in the place of the
/// original, so the name is given anew each time.
#[cfg(not(unix))]
fn link(original: &Path, at: &Path) -> io::Result<()> {
    if original.is_dir() {
        return mirror(original, at, Own::new(), false);
    }
    remove(at)?;
    let named = std::fs::hard_link(original, at);
    // A second name is on the same disk
    named.or_else(|_| std::fs::copy(original, at).map(drop))
}

/// The problems of a report, each in the file of the project that it is about
fn problems_in(
    report: ElmMakeOutput,
    directory: &Path,
    places: &[(PathBuf, PathBuf)],
) -> Vec<DraftProblem> {
    // The compiler may name the resolved path of the draft's directory
    let resolved = directory
        .canonicalize()
        .unwrap_or_else(|_| directory.to_path_buf());
    let original = |path: &str| -> Option<Url> {
        let path = directory.join(path);
        let below = path
            .strip_prefix(directory)
            .or_else(|_| path.strip_prefix(&resolved))
            .ok()?;
        // Of nested source directories, the innermost holds the file
        let (dir, place) = places
            .iter()
            .filter(|(_, place)| below.starts_with(place))
            .max_by_key(|(_, place)| place.components().count())?;
        Url::from_file_path(dir.join(below.strip_prefix(place).ok()?)).ok()
    };
    match report {
        ElmMakeOutput::CompileErrors { errors } => errors
            .iter()
            .flat_map(|error| {
                let uri = original(&error.path);
                error.problems.iter().map(move |problem| DraftProblem {
                    uri: uri.clone(),
                    title: problem.title.clone(),
                    range: problem.range(),
                    message: in_words(&problem.message),
                })
            })
            .collect(),
        ElmMakeOutput::GeneralError {
            path,
            title,
            message,
        } => vec![DraftProblem {
            uri: path.as_deref().and_then(original),
            title,
            range: Range::default(),
            message: in_words(&message),
        }],
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::fs;

    fn write(path: PathBuf, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn is_link(path: &Path) -> bool {
        fs::symlink_metadata(path).unwrap().is_symlink()
    }

    #[test]
    fn a_draft_links_to_what_the_change_leaves_alone() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        write(root.join("src/Main.elm"), "main");
        write(root.join("src/Page/Home.elm"), "home");
        write(root.join("src/Page/About.elm"), "about");
        write(root.join("src/Data/Color.elm"), "color");
        let to = root.join("elm-stuff/draft/src");
        let lay = |texts: &[(&str, &str)]| {
            let own = texts
                .iter()
                .map(|(path, text)| (PathBuf::from(path), Some(*text)))
                .collect();
            mirror(&root.join("src"), &to, own, false).unwrap();
        };

        lay(&[("Page/Home.elm", "new home"), ("New/Deep.elm", "deep")]);
        assert!(is_link(&to.join("Main.elm")) && is_link(&to.join("Data")));
        assert!(!is_link(&to.join("Page")) && is_link(&to.join("Page/About.elm")));
        assert_eq!(
            fs::read_to_string(to.join("Page/Home.elm")).unwrap(),
            "new home"
        );
        assert_eq!(fs::read_to_string(to.join("New/Deep.elm")).unwrap(), "deep");
        assert_eq!(
            fs::read_to_string(root.join("src/Page/Home.elm")).unwrap(),
            "home"
        );

        // The next change touches another file: what the last one had of its own is a link again
        lay(&[("Data/Color.elm", "new color")]);
        assert!(is_link(&to.join("Page")) && !is_link(&to.join("Data")));
        assert!(!to.join("New").exists());
        assert_eq!(
            fs::read_to_string(root.join("src/Page/Home.elm")).unwrap(),
            "home"
        );
        assert_eq!(
            fs::read_to_string(root.join("src/Data/Color.elm")).unwrap(),
            "color"
        );
    }

    #[test]
    fn an_error_is_the_same_one_where_other_code_has_moved_it() {
        let error = |message: &str| DraftProblem {
            uri: None,
            title: "NAMING ERROR".to_string(),
            range: Range::default(),
            message: message.to_string(),
        };
        let before = error("I cannot find a `lost` variable:\n\n99|     lost\n        ^^^^");
        let moved = error("I cannot find a `lost` variable:\n\n100|     lost\n         ^^^^");
        assert_eq!(before.signature(), moved.signature());
        for other in [
            "I cannot find a `gone` variable:\n\n99|     gone\n        ^^^^",
            // The numbers of the code are no numbers of lines
            "I cannot find a `lost` variable:\n\n99|     lost 2\n        ^^^^",
        ] {
            assert_ne!(before.signature(), error(other).signature(), "{other}");
        }
        let marked = "In\n\n 9|>  [ 1\n10|>  , 2 | 3";
        assert_eq!(without_line_numbers(marked), "In>[1>,2|3");
    }

    #[test]
    fn one_draft_of_a_project_is_built_after_the_other() {
        let project = tempfile::tempdir().unwrap();
        let elm_stuff = project.path().join("elm-stuff");
        let first = turn_in(&elm_stuff).unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let second = turn_in(&elm_stuff).unwrap();
                sender.send(second.is_some()).unwrap();
            });
            let wait = std::time::Duration::from_millis(200);
            assert!(receiver.recv_timeout(wait).is_err());
            drop(first);
            assert!(receiver.recv().unwrap());
        });
    }

    #[test]
    fn a_file_of_a_draft_that_keeps_its_text_keeps_its_date() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("Main.elm");
        fs::write(&file, "main").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        fs::File::open(&file).unwrap().set_modified(old).unwrap();
        let date = || fs::metadata(&file).unwrap().modified().unwrap();
        let before = date();

        write_if_new(&file, "main").unwrap();
        assert_eq!(date(), before);
        write_if_new(&file, "other").unwrap();
        assert_ne!(date(), before);
    }

    #[test]
    fn source_directories_inside_and_outside_the_project_have_a_place_in_the_draft() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("app");
        write(root.join("src/Main.elm"), "main");
        write(root.join("src/vendored/Lib.elm"), "lib");
        write(base.path().join("shared/Common.elm"), "common");
        write(root.join("elm.json"), "{}");
        let draft = Draft {
            root: root.clone(),
            programs: Programs::default(),
            source_dirs: vec![
                root.join("src"),
                root.join("src/vendored"),
                base.path().join("shared"),
            ],
            texts: vec![(root.join("src/vendored/Lib.elm"), Arc::from("new lib"))],
            modules: vec!["Main".to_string()],
        };
        let directory = root.join("elm-stuff").join(DRAFT);
        let places = places_of(&draft);
        let entry = PathBuf::from(ENTRY_DIRECTORY).join("ElmLspDraft.elm");
        let elm_json = serde_json::json!({ "type": "application", "source-directories": ["src"] });
        lay_out(&draft, &directory, &places, &entry, &elm_json, false).unwrap();

        let read = |path: &str| fs::read_to_string(directory.join(path)).unwrap();
        assert_eq!(read("src/vendored/Lib.elm"), "new lib");
        assert_eq!(read("elm-lsp-outside-2/Common.elm"), "common");
        assert!(read("elm-lsp-entry/ElmLspDraft.elm").contains("import Main\n"));
        let written: serde_json::Value = serde_json::from_str(&read("elm.json")).unwrap();
        assert_eq!(
            written["source-directories"],
            serde_json::json!(["elm-lsp-entry", "src", "src/vendored", "elm-lsp-outside-2"])
        );

        let report = |path: &str| ElmMakeOutput::GeneralError {
            path: Some(path.to_string()),
            title: "T".to_string(),
            message: Vec::new(),
        };
        let uri_of = |path: &str| {
            problems_in(report(path), &directory, &places)[0]
                .uri
                .clone()
        };
        let file = |path: PathBuf| Url::from_file_path(path).ok();
        assert_eq!(
            uri_of("src/vendored/Lib.elm"),
            file(root.join("src/vendored/Lib.elm"))
        );
        let absolute = directory.join("elm-lsp-outside-2/Common.elm");
        assert_eq!(
            uri_of(absolute.to_str().unwrap()),
            file(base.path().join("shared/Common.elm"))
        );
        assert_eq!(uri_of("elm-lsp-entry/ElmLspDraft.elm"), None);
    }
}
