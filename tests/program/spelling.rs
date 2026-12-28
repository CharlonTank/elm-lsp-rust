//! A file or a directory is the same one however a call or elm.json spells its path: in upper or
//! lower case and with an accent in either of its forms, where the file system takes the two for
//! one, and by the name of a link

use serde_json::json;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use crate::support::{assert_holds, assert_lines, elm_json, Client, Dir};

const MAIN: &str = "src/Main.elm";
const UTILS: &str = "src/Utils.elm";

/// A module of another directory, which uses a function of Utils
const CONSUMER: &str = r#"module Consumer exposing (shown)

import Utils exposing (formatName)


shown : String
shown =
    formatName "x"
"#;

/// Whether the file system finds nothing by another spelling of something that is there. Most of
/// Linux does so, and macOS usually takes one spelling for the other.
fn tells_apart(spelled: impl AsRef<Path>) -> bool {
    let is_apart = !spelled.as_ref().exists();
    if is_apart {
        eprintln!("not tried: this file system tells the two spellings apart");
    }
    is_apart
}

/// Rename Utils.elm by some spelling of its path, and check that Main.elm imports it by its new
/// name. Taken for another file that declares Utils, it would count as a copy of the module.
#[track_caller]
fn assert_renamed(client: &Client, utils: &str, main: &str) {
    client.assert_symbols(utils, 3);
    let renamed = client.rename_file(utils, "Helpers.elm").done();
    assert_holds(&renamed, "Updated 1 import(s) in 2 file(s)");
    let importer = fs::read_to_string(main).unwrap();
    assert_lines(&importer, "import Helpers exposing (formatName, greet)");
}

#[test]
fn a_file_is_the_same_file_in_upper_and_lower_case() {
    let project = Dir::fixture();
    let spelled = project.path("src/utils.elm");
    if tells_apart(&spelled) {
        return;
    }
    let client = Client::of(project.root());
    assert_renamed(&client, &spelled, &project.path(MAIN));
    assert!(!project.has(UTILS));

    // Through a linked directory, where the real path differs from the given one in more than
    // its case, with the link and a directory behind it spelled wrongly as well
    let (home, behind) = (Dir::new(), Dir::fixture());
    symlink(behind.root(), home.root().join("linked")).unwrap();
    let misspelled = home.path("LINKED/SRC/utils.elm");
    assert_renamed(&client, &misspelled, &home.path("linked/src/Main.elm"));

    // The module a function moves to is named by a path as well, here with the project's own
    // directory in another case
    let other = Dir::fixture();
    let shouted = other.root().with_file_name("FIXTURE");
    let into_types = json!({
        "file_path": other.path(UTILS),
        "line": 6,
        "character": 0,
        "function_name": "formatName",
        "target_module": shouted.join("src/Types.elm"),
    });
    client.call("elm_move_function", into_types).done();
    assert_lines(&other.read("src/Types.elm"), "formatName name =");
}

#[test]
fn a_link_to_a_file_keeps_its_own_name() {
    let project = Dir::fixture();
    // Utils.elm is a link to a file whose name differs from its own in letter case alone
    let (utils, real) = (project.path(UTILS), project.path("vendor/utils.elm"));
    fs::create_dir(project.root().join("vendor")).unwrap();
    fs::rename(&utils, &real).unwrap();
    symlink(&real, &utils).unwrap();
    let client = Client::of(project.root());

    assert_renamed(&client, &utils, &project.path(MAIN));
    client.assert_compiles(&project.path(MAIN));
}

#[test]
fn a_source_directory_is_the_same_directory_however_elm_json_spells_it() {
    let project = Dir::fixture();
    // Where the file system tells the two apart, elm.json would name a directory that is not
    // there
    if tells_apart(project.path("SRC")) {
        return;
    }
    project.replace("elm.json", r#""src""#, r#""SRC""#);
    let client = Client::of(project.root());

    // Taken for a file outside the source directory SRC, it would be no module of the project
    assert_renamed(&client, &project.path(UTILS), &project.path(MAIN));
    // A move names the module by its path below the source directory, which has to be the one
    // the file lies in
    let helpers = project.path("src/Helpers.elm");
    let moved = client.move_file(&helpers, "src/Lib/Helpers.elm").done();
    assert_lines(&moved, "Moved Helpers to Lib.Helpers");
    client.assert_compiles(&project.path(MAIN));
}

#[test]
fn a_project_behind_a_link_is_reached_by_the_links_own_name() {
    // Projects is a link to a directory called projects, in another place: the two names differ
    // in letter case alone
    let (home, data) = (Dir::new(), Dir::copy_of("fixture", "projects/fixture"));
    let projects = data.root().parent().unwrap();
    symlink(projects, home.root().join("Projects")).unwrap();
    // Where the file system tells the two names apart, a directory of the target's name can lie
    // beside the link
    let is_apart = !home.has("projects");
    if is_apart {
        home.write("projects/fixture/elm.json", elm_json());
        for (path, text) in data.sources() {
            home.write(&format!("projects/fixture/{path}"), text);
        }
    }
    let project = home.root().join("Projects/fixture");
    let utils = home.path("Projects/fixture/src/Utils.elm");
    let elsewhere = Dir::new();
    let client = Client::of(elsewhere.root());

    client.assert_symbols(&utils, 3);
    let place = json!({ "file_path": utils, "line": 6, "character": 0 });
    let references = client.call("elm_references", place).done();
    assert_holds(&references, &format!("{utils}:"));
    let renamed = client.rename_format_name(&project, "formatName", "shout");
    assert_holds(&renamed.done(), "src/Utils.elm: 4 edits");
    let renamed = home.read("Projects/fixture/src/Utils.elm");
    assert_lines(&renamed, "shout name =");
    if is_apart {
        let beside = home.read("projects/fixture/src/Utils.elm");
        assert_lines(&beside, "formatName name =");
    }
}

#[test]
fn a_file_moved_into_a_directory_is_named_by_the_directory_as_the_disk_spells_it() {
    let project = Dir::fixture();
    fs::create_dir(project.root().join("src/Api")).unwrap();
    if tells_apart(project.path("src/API")) {
        return;
    }
    let client = Client::of(project.root());

    // Taken as it is written, the target would make a module API.Utils of a file that lies in
    // src/Api
    let moved = client.move_file(&project.path(UTILS), "src/API/Utils.elm");
    assert_lines(&moved.done(), "Moved Utils to Api.Utils");
    let utils = project.read("src/Api/Utils.elm");
    assert!(utils.starts_with("module Api.Utils exposing "), "{utils}");
    assert_lines(
        &project.read(MAIN),
        "import Api.Utils exposing (formatName, greet)",
    );
    // And it is that module from here on, under either spelling
    client.assert_symbols(&project.path("src/API/Utils.elm"), 3);
    client.assert_compiles(&project.path(MAIN));
}

#[test]
fn a_source_directory_is_found_in_the_form_the_disk_keeps_its_accent_in() {
    let project = Dir::fixture();
    // The disk keeps the accent as a letter and a mark. elm.json and a caller write it as one
    // letter.
    let (on_disk, as_written) = ("co\u{301}digo", "c\u{f3}digo");
    fs::rename(project.path("src"), project.path(on_disk)).unwrap();
    if tells_apart(project.path(as_written)) {
        return;
    }
    project.replace("elm.json", r#""src""#, &format!(r#""{as_written}""#));
    let client = Client::of(project.root());

    client.assert_symbols(&project.path(&format!("{on_disk}/Utils.elm")), 3);
    let utils = project.path(&format!("{as_written}/Utils.elm"));
    assert_renamed(
        &client,
        &utils,
        &project.path(&format!("{on_disk}/Main.elm")),
    );
}

#[test]
fn a_source_directory_beside_a_project_behind_a_link_is_the_one_the_compiler_reads() {
    // home/app is a link to data/app, and elm.json lists "../shared". Read from the real place
    // of the project, that is data/shared. Read from the text of the path, it would be
    // home/shared.
    for has_sibling in [false, true] {
        let (home, data) = (Dir::new(), Dir::copy_of("fixture", "app"));
        symlink(data.root(), home.root().join("app")).unwrap();
        data.add_source_directory("../shared");
        data.write("../shared/Consumer.elm", CONSUMER);
        data.import_in_main(&["Consumer"]);
        // A directory of the same name beside the link belongs to something else
        if has_sibling {
            home.write("shared/Consumer.elm", CONSUMER);
        }
        let elsewhere = Dir::new();
        let client = Client::of(elsewhere.root());

        let project = home.root().join("app");
        let renamed = client.rename_format_name(&project, "formatName", "shout");
        renamed.done();
        let consumer = data.read("../shared/Consumer.elm");
        assert_lines(&consumer, "import Utils exposing (shout)");
        if has_sibling {
            assert_eq!(home.read("shared/Consumer.elm"), CONSUMER);
        }
        client.assert_compiles(&home.path("app/src/Main.elm"));
    }
}

#[test]
fn a_source_directory_listed_through_a_link_to_nothing_is_read_from_the_text() {
    // "gone" leads nowhere, so the file system has no place for "gone/../../shared". The index
    // reads ".." from the text there, and a change is let in at the same directory.
    let project = Dir::copy_of("fixture", "app");
    symlink("nowhere", project.root().join("gone")).unwrap();
    project.add_source_directory("gone/../../shared");
    project.write("../shared/Consumer.elm", CONSUMER);
    let client = Client::of(project.root());

    let renamed = client.rename_format_name(project.root(), "formatName", "shout");
    renamed.done();
    let consumer = project.read("../shared/Consumer.elm");
    assert_lines(&consumer, "import Utils exposing (shout)");
}

#[test]
fn a_source_directory_outside_the_project_is_the_same_however_elm_json_spells_it() {
    let project = Dir::copy_of("fixture", "app");
    project.write("../shared/Consumer.elm", CONSUMER);
    if tells_apart(project.root().with_file_name("SHARED")) {
        return;
    }
    project.add_source_directory("../SHARED");
    let client = Client::of(project.root());

    // The index and the check of what lies in the project have to agree on the directory, or
    // the change to it is refused
    let renamed = client.rename_format_name(project.root(), "formatName", "shout");
    renamed.done();
    let consumer = project.read("../shared/Consumer.elm");
    assert_lines(&consumer, "import Utils exposing (shout)");
}

#[test]
fn a_module_below_a_decomposed_accent_has_its_name_with_one_letter() {
    let project = Dir::fixture();
    // Foo/Élan on disk with the accent as a letter and a mark, and in the module line as the
    // compiler wants it
    let (on_disk, composed) = ("src/Foo/E\u{301}lan", "src/Foo/\u{c9}lan");
    let cafe = "module Foo.\u{c9}lan.Cafe exposing (open)\n\n\nopen : Bool\nopen =\n    True\n";
    project.write(&format!("{on_disk}/Cafe.elm"), cafe);
    if tells_apart(project.path(composed)) {
        return;
    }
    project.import_in_main(&["Foo.\u{c9}lan.Cafe"]);
    let client = Client::of(project.root());

    let cafe = project.path(&format!("{composed}/Cafe.elm"));
    client.assert_symbols(&cafe, 1);
    client.rename_file(&cafe, "Summer.elm").done();
    assert_lines(
        &project.read(&format!("{on_disk}/Summer.elm")),
        "module Foo.\u{c9}lan.Summer exposing (open)",
    );
    assert_lines(&project.read(MAIN), "import Foo.\u{c9}lan.Summer");
    client.assert_compiles(&project.path(MAIN));
}
