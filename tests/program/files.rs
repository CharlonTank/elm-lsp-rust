//! A new name and a new place for a file, which its module goes by

use std::fs;
use std::os::unix::fs::symlink;

use crate::support::{assert_has, assert_lines, Client, Dir};

#[test]
fn a_file_is_never_renamed_or_moved_onto_an_existing_one() {
    let project = Dir::fixture();
    let client = Client::of(project.root());
    let before = project.sources();
    let taken = |change: &str, path: &str| format!("Cannot {change} file: {path} already exists");

    let [utils, types] = ["src/Utils.elm", "src/Types.elm"].map(|file| project.path(file));
    let renamed = client.rename_file(&utils, "Types.elm").refused();
    assert_eq!(renamed, taken("rename", &types));
    let moved = client.move_file(&utils, "src/Types.elm").refused();
    assert_eq!(moved, taken("move", &types));
    // No file was touched, not even by the import edits that precede the move
    assert_eq!(project.sources(), before);

    // Two links to one file are two files of the project, and neither replaces the other
    let text = "module First exposing (one)\n\n\none =\n    1\n";
    project.write("shared.elm", text);
    let [first, second] = ["src/First.elm", "src/Second.elm"].map(|file| project.path(file));
    for link in [&first, &second] {
        symlink(project.path("shared.elm"), link).unwrap();
    }
    let renamed = client.rename_file(&first, "Second.elm").refused();
    assert_eq!(renamed, taken("rename", &second));
    assert!(project.has("src/First.elm") && project.has("src/Second.elm"));

    // Two names of one file are two entries as well. To rename one to the other would change
    // nothing and report success.
    let text = "module Third exposing (one)\n\n\none =\n    1\n";
    project.write("src/Third.elm", text);
    let [third, fourth] = ["src/Third.elm", "src/Fourth.elm"].map(|file| project.path(file));
    fs::hard_link(&third, &fourth).unwrap();
    let renamed = client.rename_file(&third, "Fourth.elm").refused();
    assert_eq!(renamed, taken("rename", &fourth));
    assert_eq!(project.read("src/Third.elm"), text);
    assert_eq!(project.read("src/Fourth.elm"), text);
}

#[test]
fn a_file_is_never_renamed_or_moved_out_of_its_project() {
    let project = Dir::fixture();
    let client = Client::of(project.root());
    let utils = project.path("src/Utils.elm");
    let no_directory = "New name must be a file name without a directory. \
                        move_file moves a file to another directory.";
    for name in ["../../Outside.elm", "Helpers/Utils.elm"] {
        assert_eq!(client.rename_file(&utils, name).refused(), no_directory);
    }

    let outside = project.root().with_file_name("Outside.elm");
    let whole = outside.to_str().unwrap();
    let root = project.root().display();
    for target in ["../Outside.elm", "src/../../Outside.elm", whole] {
        let moved = client.move_file(&utils, target).refused();
        assert_eq!(moved, format!("Path {whole} is outside workspace {root}"));
    }
    assert!(!outside.exists());
    assert!(project.has("src/Utils.elm"));

    // A roundabout spelling of a place inside the project is taken for the place it names
    let inside = "./src/Helpers/../Helpers/Text.elm";
    client.move_file(&utils, inside).done();
    let text = project.read("src/Helpers/Text.elm");
    assert_has(&text, r"^module Helpers\.Text exposing");
    let import = r"(?m)^import Helpers\.Text exposing";
    assert_has(&project.read("src/Main.elm"), import);
}

#[test]
fn a_file_is_not_moved_out_of_its_project_through_a_linked_directory() {
    let (project, elsewhere) = (Dir::fixture(), Dir::new());
    symlink(elsewhere.root(), project.path("src/External")).unwrap();
    let client = Client::of(project.root());
    let before = project.sources();

    let target = "src/External/Utils.elm";
    let moved = client.move_file(&project.path("src/Utils.elm"), target);
    let expected = format!(
        "Path {} leads out of workspace {}, through a link to {}",
        project.path(target),
        project.root().display(),
        elsewhere.path("Utils.elm")
    );
    assert_eq!(moved.refused(), expected);
    assert_eq!(fs::read_dir(elsewhere.root()).unwrap().count(), 0);
    assert_eq!(project.sources(), before);
}

#[test]
fn a_moved_module_is_named_by_its_path_below_its_source_directory_or_not_moved() {
    let (project, elsewhere) = (Dir::fixture(), Dir::new());
    project.add_source_directory("lib");
    fs::create_dir(project.path("lib")).unwrap();
    // The server runs somewhere else. A relative target still starts at the project root.
    let client = Client::of(elsewhere.root());
    let utils = project.path("src/Utils.elm");
    let before = project.sources();

    let nowhere = project.path("tests/Utils.elm");
    let nowhere = format!("Error: {nowhere} is in no source directory of elm.json (src, lib)");
    let moved = client.move_file(&utils, "tests/Utils.elm").refused();
    assert_eq!(moved, nowhere);
    for (target, part) in [
        ("src/helpers/Utils.elm", "helpers"),
        // A file where a directory would have to be
        ("src/Main.elm/Sub/Utils.elm", "Main.elm"),
        ("src/Helpers/utils.elm", "utils"),
    ] {
        let no_name = format!(
            "Error: \"{part}\" cannot be part of a module name. Below the source directory, \
             every directory and the file need a name that starts with an upper-case letter \
             and holds only letters, digits and underscores"
        );
        assert_eq!(client.move_file(&utils, target).refused(), no_name);
    }
    // A name in lower case is none, and neither is one with what only looks like a letter: a
    // mark that joins the letter before it, a letter in a square
    for name in ["utils", "A\u{345}", "A\u{5b0}", "\u{1F130}x"] {
        let no_name = format!(
            "Error: \"{name}\" is no module name. It has to start with an upper-case letter \
             and hold only letters, digits and underscores"
        );
        let renamed = client.rename_file(&utils, &format!("{name}.elm"));
        assert_eq!(renamed.refused(), no_name);
    }
    assert_eq!(project.sources(), before);

    // Into another source directory, the module keeps the name it had: "lib" is no part of it
    client.move_file(&utils, "lib/Utils.elm").done();
    let text = project.read("lib/Utils.elm");
    assert_has(&text, "^module Utils exposing");
    let import = "(?m)^import Utils exposing";
    assert_has(&project.read("src/Main.elm"), import);
    assert!(!project.has("src/Utils.elm"));

    // A letter of any script is a letter, as for the compiler, in the name of a file and of
    // a directory
    let utils = project.path("lib/Utils.elm");
    client.rename_file(&utils, "Été.elm").done();
    assert_has(&project.read("lib/Été.elm"), "^module Été exposing");
    let types = project.path("src/Types.elm");
    client.move_file(&types, "src/Modèles/Types.elm").done();
    let text = project.read("src/Modèles/Types.elm");
    assert_has(&text, r"^module Modèles\.Types exposing");
    assert_lines(
        &project.read("src/Main.elm"),
        "import Modèles.Types exposing (User, defaultUser)\n\
         import Été exposing (formatName, greet)",
    );
    client.assert_compiles(&project.path("src/Main.elm"));
}

#[test]
fn a_new_name_in_other_letter_case_goes_through() {
    let project = Dir::fixture();
    let client = Client::of(project.root());
    // On a file system that ignores case, UTILS.elm already "exists" as Utils.elm
    let utils = project.path("src/Utils.elm");
    client.rename_file(&utils, "UTILS.elm").done();
    let sources = project.sources();
    let renamed = sources.get("src/UTILS.elm").expect("no UTILS.elm in src");
    assert_has(renamed, "^module UTILS exposing");
    assert_has(&sources["src/Main.elm"], "(?m)^import UTILS exposing");
}
