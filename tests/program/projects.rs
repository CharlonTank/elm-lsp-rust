//! The project that a call is for, and its files while these come, go and change

use serde_json::{json, Value};
use std::fs::{self, Permissions};
use std::os::unix::fs::{symlink, PermissionsExt};

use crate::support::{
    as_root, assert_has, assert_holds, assert_lacks, assert_lines, place_of, Answer, Client, Dir,
};

/// A module that lists formatName among its imports from Utils
fn user_of_format_name(module: &str) -> String {
    let rest = "import Utils exposing (formatName)\n\n\nloud =\n    formatName\n";
    format!("module {module} exposing (loud)\n\n{rest}")
}

/// One that names it with a qualifier
const EXTRA: &str = "\
module Extra exposing (loud)

import Utils


loud =
    Utils.formatName
";

fn symbols_of(client: &Client, file: &str) -> Answer {
    client.call("elm_symbols", json!({ "file_path": file }))
}

/// Where that is declared which some place in a file names
fn definition(client: &Client, file: &str, (line, character): (usize, usize)) -> Answer {
    let place = json!({ "file_path": file, "line": line, "character": character });
    client.call("elm_definition", place)
}

/// The place of defaultUser in Main.elm, which Types.elm declares
const DEFAULT_USER: (usize, usize) = (30, 13);

#[test]
fn a_relative_path_is_taken_from_the_working_directory_of_the_server() {
    let (project, elsewhere) = (Dir::fixture(), Dir::new());
    let symbols_from = |directory: &Dir| {
        let client = Client::of(directory.root());
        symbols_of(&client, "src/Types.elm")
    };
    assert_has(&symbols_from(&project).done(), "Found 4 symbols");
    // From another directory the same path points nowhere, and the error shows where it pointed
    let lost = symbols_from(&elsewhere).refused();
    assert_holds(&lost, &elsewhere.path("src/Types.elm"));
}

#[test]
fn a_file_is_named_from_the_root_of_the_project_once_that_is_known() {
    let first = Dir::copy_of("fixture", "first");
    let second = Dir::copy_of("fixture", "second");
    let outside = first.root().parent().unwrap();
    let client = Client::of(outside);
    let default_user = |file: &str| definition(&client, file, DEFAULT_USER);
    default_user("src/Main.elm").refused();

    let beside = second.root().parent().unwrap().file_name().unwrap();
    let beside = format!("../{}/second/src/Main.elm", beside.to_str().unwrap());
    for (project, relative) in [(&first, "first/src/Main.elm"), (&second, &beside)] {
        let expected = format!("Definition at {}:12:0", project.path("src/Types.elm"));
        // In full, from the root, from a source directory and from the working directory
        let whole = project.path("src/Main.elm");
        for file in [&whole, "src/Main.elm", "Main.elm", relative] {
            assert_eq!(default_user(file).text, expected, "{file}");
        }
    }
    // So is one that is not there yet
    let names = json!({ "file": "src/Utils.elm", "name": "formatName", "target": "src/Names.elm" });
    client.call("elm_move_function", names).done();
    assert_lines(&second.read("src/Names.elm"), "formatName name =");
}

#[test]
fn one_server_serves_several_projects_in_turn() {
    let first = Dir::copy_of("fixture", "first");
    let second = Dir::copy_of("fixture", "second");
    let elsewhere = Dir::new();
    let client = Client::of(elsewhere.root());
    let expected = "\
Found 4 symbols:
User (type alias) at line 4
defaultUser (function) at line 11
Guest (type alias) at line 19
createGuest (function) at line 24";
    for project in [&first, &second, &first, &second] {
        let symbols = symbols_of(&client, &project.path("src/Types.elm"));
        assert_eq!(symbols.done(), expected);
    }
}

#[test]
fn a_project_works_from_end_to_end_whatever_its_directory_is_called() {
    // The second name holds characters that programs disagree about escaping in a URL
    for name in ["my élm project", "a~b [1] ^c|d #2 50%"] {
        let (project, elsewhere) = (Dir::copy_of("fixture", name), Dir::new());
        let client = Client::of(elsewhere.root());
        let original = project.read("src/Utils.elm");
        let found = definition(&client, &project.path("src/Main.elm"), DEFAULT_USER);
        let types = project.path("src/Types.elm");
        assert_eq!(found.text, format!("Definition at {types}:12:0"));

        // formatName is defined in Utils.elm and used in Main.elm
        let renamed = client.rename_format_name(project.root(), "formatName", "shout");
        assert_has(&renamed.done(), r"Applied 6 edit\(s\) in 2 file\(s\)");
        assert_lines(&project.read("src/Utils.elm"), "shout name =");
        assert_holds(&project.read("src/Main.elm"), "shout model.user.name");
        // A second refactoring works on what the first one wrote
        let back = client.rename_format_name(project.root(), "shout", "formatName");
        assert_has(&back.done(), r"Applied 6 edit\(s\) in 2 file\(s\)");
        assert_eq!(project.read("src/Utils.elm"), original);
    }
}

/// The fixture as a package. Its elm.json lists no source directories, and its modules are
/// in src.
fn package_elm_json() -> Value {
    json!({
        "type": "package",
        "name": "author/fixture",
        "summary": "The fixture as a package",
        "license": "BSD-3-Clause",
        "version": "1.0.0",
        "exposed-modules": ["Utils"],
        "elm-version": "0.19.0 <= v < 0.20.0",
        "dependencies": {
            "elm/browser": "1.0.0 <= v < 2.0.0",
            "elm/core": "1.0.0 <= v < 2.0.0",
            "elm/html": "1.0.0 <= v < 2.0.0",
        },
        "test-dependencies": {},
    })
}

/// Change files between two calls, as an agent does with its own tools
fn assert_changes_are_seen(project: &Dir) {
    let client = Client::of(project.root());
    // With the first call the server reads every file once
    symbols_of(&client, &project.path("src/Utils.elm"));

    // Two lines added to one file, one file created, one deleted
    let two_more = "import Browser\n-- added\n-- by hand\n";
    project.replace("src/Main.elm", "import Browser\n", two_more);
    let shifted = project.read("src/Main.elm");
    project.write("src/Extra.elm", EXTRA);
    fs::remove_file(project.path("src/FieldRename.elm")).unwrap();

    let renamed = client.rename_format_name(project.root(), "formatName", "shout");
    let renamed = renamed.done();
    // Edits computed from the old text of Main.elm would land two lines too high
    let expected = shifted.replace("(formatName, greet)", "(greet, shout)");
    let expected = expected.replace("formatName", "shout");
    assert_eq!(project.read("src/Main.elm"), expected);
    assert_holds(&project.read("src/Extra.elm"), "Utils.shout");
    assert_has(&renamed, r"Applied 7 edit\(s\) in 3 file\(s\)");
}

#[test]
fn files_of_an_application_that_change_between_two_calls_are_seen_by_the_next_one() {
    assert_changes_are_seen(&Dir::fixture());
}

#[test]
fn files_of_a_package_that_change_between_two_calls_are_seen_by_the_next_one() {
    let project = Dir::fixture();
    project.write("elm.json", package_elm_json().to_string());
    assert_changes_are_seen(&project);
}

#[test]
fn a_module_that_moves_to_another_source_directory_is_found_in_its_new_place() {
    let project = Dir::fixture();
    project.add_source_directory("lib");
    fs::create_dir(project.path("lib")).unwrap();
    let client = Client::of(project.root());
    // Main.elm calls greet, which Utils.elm defines
    let greet = || definition(&client, &project.path("src/Main.elm"), (48, 16)).text;
    let [before, after] = ["src/Utils.elm", "lib/Utils.elm"].map(|file| project.path(file));
    assert_eq!(greet(), format!("Definition at {before}:12:0"));

    fs::rename(&before, &after).unwrap();
    assert_eq!(greet(), format!("Definition at {after}:12:0"));
}

#[test]
fn a_source_directory_that_appears_after_the_server_started_is_indexed() {
    let project = Dir::fixture();
    project.add_source_directory("generated");
    let client = Client::of(project.root());
    symbols_of(&client, &project.path("src/Utils.elm"));

    // A code generator writes its directory later. elm.json listed it all along.
    let text = user_of_format_name("Consumer");
    project.write("generated/Consumer.elm", &text);
    let renamed = client.rename_format_name(project.root(), "formatName", "shout");
    renamed.done();
    let expected = text.replace("formatName", "shout");
    assert_eq!(project.read("generated/Consumer.elm"), expected);
}

#[test]
fn a_source_directory_that_is_added_to_elm_json_is_indexed() {
    let project = Dir::fixture();
    let client = Client::of(project.root());
    let uses = || {
        let utils = project.path("src/Utils.elm");
        let format_name = json!({ "file_path": utils, "line": 6, "character": 0 });
        client.call("elm_references", format_name).done()
    };
    project.write("lib/Extra.elm", EXTRA);
    // lib is no source directory yet, so the new module is not part of the project
    assert_lacks(&uses(), r"Extra\.elm");

    project.add_source_directory("lib");
    assert_holds(&uses(), &format!("{}:7:", project.path("lib/Extra.elm")));
}

#[test]
fn a_file_outside_the_source_directories_is_followed_once_a_tool_was_called_on_it() {
    let project = Dir::fixture();
    let client = Client::of(project.root());
    let example = "examples/UtilsTest.elm";
    project.write(example, user_of_format_name("UtilsTest"));
    // An example is no source file. The server learns of it here.
    symbols_of(&client, &project.path(example));

    let two_more = "-- added\n-- by hand\nimport Utils";
    project.replace(example, "import Utils", two_more);
    let shifted = project.read(example);
    let renamed = client.rename_format_name(project.root(), "formatName", "shout");
    renamed.done();
    // Edits computed from the text that the server has read would land two lines too high
    assert_eq!(
        project.read(example),
        shifted.replace("formatName", "shout")
    );

    fs::remove_file(project.path(example)).unwrap();
    let back = client.rename_format_name(project.root(), "shout", "formatName");
    assert_has(&back.done(), r"Applied 6 edit\(s\) in 2 file\(s\)");
}

#[test]
fn a_file_out_of_reach_is_not_taken_for_a_deleted_one() {
    if as_root() {
        return;
    }
    let (project, elsewhere) = (Dir::fixture(), Dir::new());
    // An example, which the index knows from a call on it
    let example = project.path("examples/UtilsTest.elm");
    project.write("examples/UtilsTest.elm", user_of_format_name("UtilsTest"));
    // A module that is a link to a file kept somewhere else
    let linked = project.path("src/Linked.elm");
    elsewhere.write("vault/Linked.elm", user_of_format_name("Linked"));
    symlink(elsewhere.path("vault/Linked.elm"), &linked).unwrap();
    let client = Client::of(project.root());
    symbols_of(&client, &example);
    let rename = || client.rename_format_name(project.root(), "formatName", "shout");

    let places = [
        (project.path("examples"), &example),
        (elsewhere.path("vault"), &linked),
    ];
    for (directory, file) in places {
        let allow = |mode: u32| fs::set_permissions(&directory, Permissions::from_mode(mode));
        allow(0o000).unwrap();
        let renamed = rename();
        // In reach again, also for whoever removes the directory
        allow(0o755).unwrap();
        let reason = format!("Cannot read {file}: Permission denied (os error 13).");
        assert_eq!(renamed.refused(), reason);
    }

    // Both in reach again, and neither was dropped from the index meanwhile
    assert_has(&rename().done(), r"Applied 10 edit\(s\) in 4 file\(s\)");
    for (file, module) in [(&example, "UtilsTest"), (&linked, "Linked")] {
        let renamed = user_of_format_name(module).replace("formatName", "shout");
        assert_eq!(fs::read_to_string(file).unwrap(), renamed);
    }
}

const COPY: &str = "src/UtilsBackup.elm";

/// Copy a module, as an agent does for a backup before a risky change or to start a new
/// module from it, and refactor once something became of the copy. Until that has a name of
/// its own, two files declare one module. The compiler reads the one whose path spells the
/// name, and so does a refactoring. Returns the project with the text of the copy.
fn refactored_beside_a_copy(settle: impl FnOnce(&Dir)) -> (Dir, String) {
    let project = Dir::fixture();
    let client = Client::of(project.root());
    symbols_of(&client, &project.path("src/Utils.elm"));
    let text = project.read("src/Utils.elm");
    project.write(COPY, &text);
    let main = project.path("src/Main.elm");
    symbols_of(&client, &main);
    settle(&project);

    // Utils.elm imports Types, and did not change on disk in all this
    let types = project.path("src/Types.elm");
    client.rename_file(&types, "Models.elm").done();
    let utils = project.read("src/Utils.elm");
    assert_lines(&utils, "import Models exposing (User)");
    // "greet" in Main.elm is the one of Utils.elm
    let (line, bracket) = place_of(&project.read("src/Main.elm"), "(greet model.user)");
    let greet = definition(&client, &main, (line, bracket + 1));
    assert_holds(&greet.text, "src/Utils.elm:12:");
    (project, text)
}

#[test]
fn a_module_is_refactored_as_itself_beside_a_copy_of_it() {
    let (project, text) = refactored_beside_a_copy(|_| ());
    // A copy that still declares Utils is no module of the project, and nothing in it is
    // rewritten
    assert_eq!(project.read(COPY), text);
}

#[test]
fn a_module_is_refactored_as_itself_once_a_copy_of_it_is_deleted() {
    refactored_beside_a_copy(|project| fs::remove_file(project.path(COPY)).unwrap());
}

#[test]
fn a_module_is_refactored_as_itself_once_a_copy_of_it_has_a_name_of_its_own() {
    refactored_beside_a_copy(|project| {
        project.replace(COPY, "module Utils ", "module UtilsBackup ");
    });
}

#[test]
fn a_refactoring_reaches_a_source_directory_outside_the_project_root() {
    // A repository of several applications, which share a directory of modules
    let project = Dir::copy_of("fixture", "app");
    project.add_source_directory("../shared");
    let (shared, text) = ("../shared/Consumer.elm", user_of_format_name("Consumer"));
    project.write(shared, &text);
    let client = Client::of(project.root());

    let renamed = client.rename_format_name(project.root(), "formatName", "shout");
    assert_has(&renamed.done(), r"Applied 8 edit\(s\) in 3 file\(s\)");
    assert_eq!(project.read(shared), text.replace("formatName", "shout"));
    // The file has one name in the index, so a second rename finds each use once
    let back = client.rename_format_name(project.root(), "shout", "formatName");
    assert_has(&back.done(), r"Applied 8 edit\(s\) in 3 file\(s\)");
    assert_eq!(project.read(shared), text);

    // A function that moves to another module is imported from there in the shared directory
    // too
    let moved = client.move_format_name(project.root(), "Types.elm");
    assert_has(&moved.done(), r"Updated imports in 2 other file\(s\)\.");
    assert_lines(&project.read(shared), "import Types exposing (formatName)");
}

#[test]
fn a_refactoring_reaches_the_modules_in_a_directory_that_a_link_leads_to() {
    let (project, elsewhere) = (Dir::fixture(), Dir::new());
    elsewhere.write("Shared/Loud.elm", user_of_format_name("Shared.Loud"));
    symlink(elsewhere.path("Shared"), project.path("src/Shared")).unwrap();
    // It leads back, as the link of an agent that takes a copy of its project along can
    symlink("..", elsewhere.path("Shared/Above")).unwrap();
    // One beside the sources leads to no module of the project
    let other = user_of_format_name("Other");
    elsewhere.write("Else/Other.elm", &other);
    symlink(elsewhere.path("Else"), project.path("Else")).unwrap();
    let client = Client::of(project.root());

    let moved = client.move_format_name(project.root(), "Types.elm");
    assert_has(&moved.done(), r"Updated imports in 2 other file\(s\)\.");
    let format_name = json!({
        "file": project.path("src/Types.elm"),
        "old_name": "formatName",
        "new_name": "shout",
    });
    let renamed = client.call("elm_rename", format_name).done();
    assert_has(&renamed, r"Applied \d+ edit\(s\) in 4 file\(s\)");
    assert_holds(&renamed, "  src/Shared/Loud.elm: 2 edits");
    let loud = "import Types exposing (shout)\n\n\nloud =\n    shout\n";
    assert_holds(&elsewhere.read("Shared/Loud.elm"), loud);
    assert_eq!(elsewhere.read("Else/Other.elm"), other);
    client.assert_compiles(&project.path("src/Shared/Loud.elm"));
}

#[test]
fn a_link_to_nothing_and_a_dot_file_among_the_source_files_are_passed_over() {
    let project = Dir::fixture();
    let types = project.path("src/Types.elm");
    let client = Client::of(project.root());
    client.assert_symbols(&types, 4);

    // Emacs keeps such a link beside every buffer with unsaved changes
    symlink("someone@host.1234", project.path("src/.#Types.elm")).unwrap();
    // A link to a module that is still to be generated
    symlink("../generated/Later.elm", project.path("src/Later.elm")).unwrap();
    // macOS keeps such a file beside Types.elm on a volume without extended attributes. It is
    // no text, and no module either: a module's name starts with a letter.
    let attributes = [0x00, 0x05, 0x16, 0x07, 0xff, 0xfe];
    project.write("src/._Types.elm", attributes);
    // The same goes for what lies in a directory of such a name
    project.write("src/.cache/Old.elm", [0xff, 0xfe]);

    client.assert_symbols(&types, 4);
    // A server that starts with the link in place gets by as well
    Client::of(project.root()).assert_symbols(&types, 4);
}

#[test]
fn a_module_stays_in_the_index_while_its_file_is_there_whatever_is_said_of_a_move() {
    let project = Dir::fixture();
    let client = Client::of(project.root());
    let [main, copy] = ["src/Main.elm", "src/Copy.elm"].map(|file| project.path(file));
    let tell = |from: &str, to: &str| {
        let moved = json!({ "old_path": from, "new_path": to });
        client.call("elm_notify_file_changed", moved)
    };
    symbols_of(&client, &main);

    // A copy under another module name, announced as a move. Main.elm is where it was, and as
    // old as it was, so nothing but the index itself can tell that it still counts.
    let text = project.read("src/Main.elm");
    let text = text.replace("module Main exposing", "module Copy exposing");
    project.write("src/Copy.elm", text);
    tell(&main, &copy).done();
    let renamed = client.rename_format_name(project.root(), "formatName", "shout");
    assert_has(&renamed.done(), r"Applied 8 edit\(s\) in 3 file\(s\)");
    let import = "import Utils exposing (greet, shout)";
    assert_lines(&project.read("src/Main.elm"), import);
    assert_lines(&project.read("src/Copy.elm"), import);

    // A move that did not happen is an error, and takes nothing out of the index either
    let types = project.path("src/Types.elm");
    tell(&types, &project.path("src/Nowhere.elm")).refused();
    let user = json!({ "file_path": types, "line": 3, "character": 11 });
    let users = client.call("elm_references", user);
    assert_holds(&users.done(), "src/Types.elm");
}
