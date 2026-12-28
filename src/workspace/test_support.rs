//! Projects on disk for the tests of the refactorings, the text that their
//! edits leave, and the Elm sources of the test fixtures.

use lsp_types::{TextEdit, Url};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

use super::Workspace;
use crate::text::changes::with_edits;

/// A project with these files below src, read into a workspace
pub(super) fn project(files: &[(&str, &str)]) -> (TempDir, Workspace) {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("elm.json"),
        r#"{ "source-directories": ["src"] }"#,
    )
    .unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    for (path, content) in files {
        let path = dir.path().join("src").join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    let mut workspace = Workspace::new(dir.path().to_path_buf());
    workspace.initialize().unwrap();
    (dir, workspace)
}

/// The URI of a file below src
pub(super) fn uri_of(dir: &TempDir, path: &str) -> Url {
    Url::from_file_path(dir.path().join("src").join(path)).unwrap()
}

/// The text of a file below src with the edits applied
pub(super) fn edited(dir: &TempDir, changes: &HashMap<Url, Vec<TextEdit>>, path: &str) -> String {
    let source = fs::read_to_string(dir.path().join("src").join(path)).unwrap();
    let edits = changes.get(&uri_of(dir, path));
    with_edits(&source, edits.map_or(&[], Vec::as_slice))
}

/// Write a source file and date it far enough back for its stamp to count.
pub(super) fn write_settled(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
    let a_minute_ago = SystemTime::now() - Duration::from_secs(60);
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(a_minute_ago)
        .unwrap();
}

/// The fields of a record such as the translations of an app, each with its type and its value
pub(super) type Fields = Vec<(String, &'static str, &'static str)>;

pub(super) fn thousands_of_fields() -> Fields {
    let field = |n| (format!("word{n}"), "String", "\"un, « été » }\"");
    (0..9_000).map(field).collect()
}

/// A module that is too long to be parsed whole: the record type `Words`, with
/// its first field on line 4, two values of it, and one of another type
pub(super) fn long_module(fields: &Fields) -> String {
    let of_type = fields.iter().map(|(name, of, _)| format!("{name} : {of}"));
    let given = fields
        .iter()
        .map(|(name, _, value)| format!("{name} = {value}"));
    let record = |lines: Vec<String>| format!("    {{ {}\n    }}\n", lines.join("\n    , "));
    let (of_type, given) = (record(of_type.collect()), record(given.collect()));
    let source = format!(
        "module Words exposing (..)\n\n\ntype alias Words =\n{of_type}\n\nenglish : Words\nenglish =\n{given}\n\nfrench : Words\nfrench =\n{given}\n\nother =\n    {{ word1 = 1 }}\n"
    );
    assert!(source.len() > crate::parser::LONG_SOURCE);
    source
}

/// A declaration that does not parse, with a pattern of a constructor in it
const BROKEN: &str = "\n\nbroken x =\n    (case x of\n        Just _ -> identity)\n        (\n";

/// The Elm files of the tests' fixtures, and of meetdown where it is there, each
/// whole and with `BROKEN` appended, as (where it comes from, text). Meetdown's
/// `Evergreen` snapshots repeat its types, so they are left out
pub(crate) fn fixture_sources() -> Vec<(String, String)> {
    let tests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut sources = Vec::new();
    for dir in ["fixture", "fixture-fields", "meetdown/src"] {
        let walk = walkdir::WalkDir::new(tests.join(dir)).into_iter();
        for entry in walk
            .filter_entry(|e| e.file_name() != "Evergreen")
            .flatten()
        {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "elm") {
                let text = fs::read_to_string(path).unwrap();
                let place = path.display().to_string();
                sources.push((format!("{place} and BROKEN"), format!("{text}{BROKEN}")));
                sources.push((place, text));
            }
        }
    }
    sources
}
