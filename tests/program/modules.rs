//! A module that gets another name or another place: its file, its module line and every use of
//! its name go along, and neither a copy of it nor a module below it does

use serde_json::json;
use std::fs;

use crate::support::{assert_has, assert_holds, assert_lacks, assert_lines, elm_make, place_of};
use crate::support::{Client, Dir};

const MAIN: &str = "src/Main.elm";
const TYPES: &str = "src/Types.elm";
const UTILS: &str = "src/Utils.elm";

#[test]
fn a_module_is_renamed_on_lines_that_hold_letters_outside_ascii() {
    let project = Dir::fixture();
    // A use of the module behind such a letter, and then a module whose own name holds two
    project.replace(
        MAIN,
        "text (greet model.user)",
        r#"text ("café " ++ Utils.helper (greet model.user))"#,
    );
    let client = Client::of(project.root());

    let there = client.rename_file(&project.path(UTILS), "Été.elm");
    there.done();
    let main = project.read(MAIN);
    assert_lines(&main, "import Été exposing (formatName, greet)");
    assert_holds(&main, r#"text ("café " ++ Été.helper (greet model.user))"#);

    let back = client.rename_file(&project.path("src/Été.elm"), "Helpers.elm");
    back.done();
    assert_lines(
        &project.read("src/Helpers.elm"),
        "module Helpers exposing (formatName, greet, helper)",
    );
    let main = project.read(MAIN);
    assert_lines(&main, "import Helpers exposing (formatName, greet)");
    assert_holds(
        &main,
        r#"text ("café " ++ Helpers.helper (greet model.user))"#,
    );
    client.assert_compiles(&project.path(MAIN));
}

#[test]
fn a_module_is_renamed_and_moved_however_its_name_is_laid_out() {
    let project = Dir::fixture();
    // Two spaces, and the word "exposing" on a line of its own, as an old elm-format wrote it.
    // The compiler takes both. The comment above holds a line that reads like a declaration and
    // is none.
    let laid_out = "\
{- Once this was
module Notes exposing (..)
-}
module  Utils
    exposing
        (";
    project.replace(UTILS, "module Utils exposing (", laid_out);
    project.replace(TYPES, "module Types exposing", "module   Types   exposing");
    project.replace(MAIN, "import Utils exposing", "import  Utils\n    exposing");
    let client = Client::of(project.root());

    let renamed = client.rename_file(&project.path(UTILS), "Helpers.elm");
    renamed.done();
    let helpers = project.read("src/Helpers.elm");
    let head = "\
{- Once this was
module Notes exposing (..)
-}
module  Helpers
    exposing
        (formatName, greet, helper)
";
    assert!(helpers.starts_with(head), "{helpers}");
    let moved = client.move_file(&project.path(TYPES), "src/Data/Types.elm");
    moved.done();
    let types = project.read("src/Data/Types.elm");
    assert!(
        types.starts_with("module   Data.Types   exposing "),
        "{types}"
    );
    let imports = "\
import Data.Types exposing (User, defaultUser)
import  Helpers
    exposing (formatName, greet)";
    assert_lines(&project.read(MAIN), imports);
    client.assert_compiles(&project.path(MAIN));
}

#[test]
fn a_port_module_is_renamed_and_moved_like_any_other() {
    let project = Dir::fixture();
    // Ports has a port module below it. Main.elm imports both.
    project.write(
        "src/Ports.elm",
        "\
port module Ports exposing (send)


port send : String -> Cmd msg
",
    );
    project.write(
        "src/Ports/Log.elm",
        "\
port module Ports.Log exposing (log)


port log : String -> Cmd msg
",
    );
    project.import_in_main(&["Ports", "Ports.Log"]);
    let client = Client::of(project.root());

    let renamed = client.rename_file(&project.path("src/Ports.elm"), "Outbox.elm");
    renamed.done();
    assert_lines(
        &project.read("src/Outbox.elm"),
        "port module Outbox exposing (send)",
    );
    assert_lines(&project.read(MAIN), "import Outbox\nimport Ports.Log");
    // The module line of the port module below is no use of the renamed module
    assert_lines(
        &project.read("src/Ports/Log.elm"),
        "port module Ports.Log exposing (log)",
    );

    let target = project.path("src/Js/Outbox.elm");
    let moved = client.move_file(&project.path("src/Outbox.elm"), &target);
    moved.done();
    assert_lines(
        &project.read("src/Js/Outbox.elm"),
        "port module Js.Outbox exposing (send)",
    );
    assert_lines(&project.read(MAIN), "import Js.Outbox\nimport Ports.Log");
}

#[test]
fn a_renamed_module_leaves_the_modules_below_it_their_names() {
    let project = Dir::fixture();
    // Utils has a module below it, as Page has Page.Home. Main.elm names both by their full
    // names.
    project.write(
        "src/Utils/Extra.elm",
        r#"module Utils.Extra exposing (pad)


pad : String -> String
pad text =
    " " ++ text
"#,
    );
    let import = "import Utils exposing (formatName, greet)";
    project.replace(MAIN, import, &format!("{import}\nimport Utils.Extra"));
    project.replace(
        MAIN,
        "text (greet model.user)",
        "text (Utils.Extra.pad (Utils.helper (greet model.user)))",
    );
    let client = Client::of(project.root());

    let renamed = client.rename_file(&project.path(UTILS), "Helpers.elm");
    renamed.done();
    let main = project.read(MAIN);
    let imports = "\
import Browser
import Helpers exposing (formatName, greet)
import Html exposing (Html, div, text)
import Types exposing (User, defaultUser)
import Utils.Extra";
    assert_lines(&main, imports);
    assert_holds(
        &main,
        "text (Utils.Extra.pad (Helpers.helper (greet model.user)))",
    );
}

#[test]
fn a_copy_that_is_renamed_takes_no_importer_of_the_module_it_was_made_from() {
    let project = Dir::fixture();
    project.write("src/UtilsBackup.elm", project.read(UTILS));
    let client = Client::of(project.root());
    let importer = project.read(MAIN);

    // The copy declares Utils, and Main.elm imports Utils: the one in Utils.elm
    let renamed = client.rename_file(&project.path("src/UtilsBackup.elm"), "Spare.elm");
    renamed.done();
    let spare = project.read("src/Spare.elm");
    assert!(spare.starts_with("module Spare exposing "), "{spare}");
    assert_eq!(project.read(MAIN), importer);
    // From here on it is a module of the project
    client.assert_symbols(&project.path("src/Spare.elm"), 3);
}

#[test]
fn a_tool_called_on_a_copy_is_refused_and_says_what_to_do() {
    const OF_UTILS: &str = "src/UtilsBackup.elm";
    const OF_TYPES: &str = "src/TypesBackup.elm";
    let project = Dir::fixture();
    // A function that only the copy has. Main.elm has a `view` of its own, which a search by
    // name alone finds.
    let view = "\n\nview : String\nview =\n    \"\"\n";
    project.write(OF_UTILS, project.read(UTILS) + view);
    project.write(OF_TYPES, project.read(TYPES));
    let client = Client::of(project.root());
    let before = project.sources();
    let main = project.path(MAIN);

    // The index holds nothing of the copies, so each of these would be answered from other
    // files. With each tool stand the copy, the code in it that the call points at, and what
    // else the call says.
    type Call<'c> = (&'c str, &'c str, Option<&'c str>, &'c [(&'c str, &'c str)]);
    let calls: [Call; 9] = [
        (
            "elm_rename_function",
            OF_UTILS,
            Some("view :"),
            &[("old_name", "view"), ("newName", "show")],
        ),
        (
            "elm_rename_function",
            OF_UTILS,
            Some("helper :"),
            &[("old_name", "helper"), ("newName", "assist")],
        ),
        ("elm_references", OF_UTILS, Some("helper :"), &[]),
        ("elm_definition", OF_UTILS, Some("formatName name"), &[]),
        ("elm_symbols", OF_UTILS, None, &[]),
        (
            "elm_move_function",
            OF_UTILS,
            Some("helper :"),
            &[("function_name", "helper"), ("target_module", &main)],
        ),
        (
            "elm_rename_type",
            OF_TYPES,
            Some("Guest ="),
            &[("old_name", "Guest"), ("newName", "Visitor")],
        ),
        (
            "elm_remove_field",
            OF_TYPES,
            Some("email :"),
            &[("field_name", "email")],
        ),
        (
            "elm_prepare_add_variant",
            OF_TYPES,
            None,
            &[("type_name", "Guest"), ("new_variant_name", "Other")],
        ),
    ];
    for (tool, copy, code, more) in calls {
        let mut arguments = json!({ "file_path": project.path(copy) });
        if let Some(code) = code {
            let (line, character) = place_of(&project.read(copy), code);
            arguments["line"] = json!(line);
            arguments["character"] = json!(character);
        }
        for (name, value) in more {
            arguments[*name] = json!(value);
        }
        let (original, module) = match copy {
            OF_UTILS => (UTILS, "Utils"),
            _ => (TYPES, "Types"),
        };
        let refusal = format!(
            "{} declares module {module}, which is the module of {}. Give it a name of its own with elm_rename_file, or edit its module line, and repeat the call.",
            project.path(copy),
            project.path(original)
        );
        assert_eq!(client.call(tool, arguments).refused(), refusal, "{tool}");
    }
    assert_eq!(project.sources(), before);

    // A file in no source directory can be a program of its own, which the compiler builds when
    // it is given the path. The index has room for one Main all the same, and says so in other
    // words.
    project.write(
        "examples/Demo/Main.elm",
        r#"module Main exposing (main)

import Html


main =
    Html.text "demo"
"#,
    );
    let demo = project.path("examples/Demo/Main.elm");
    let outside = client.call("elm_symbols", json!({ "file_path": demo }));
    assert_eq!(
        outside.refused(),
        format!(
            "{demo} declares module Main, and so does {main}, which lies where a source directory spells that name. The index keeps one file for each module name, so it keeps nothing of this file, which is in no source directory, and no tool can start from it. If it is a copy, give it a name of its own with elm_rename_file and repeat the call."
        )
    );

    // The build takes any file, and has the compiler's own words for a module at the wrong place
    let of_utils = json!({ "file_path": project.path(OF_UTILS) });
    let built = client.call("elm_diagnostics", of_utils);
    assert_lacks(&built.text, "which is the module of");
    // The way out that the refusal names. Below a directory, the name is the one the new path
    // spells.
    let below = project.root().join("src/Backup");
    fs::create_dir(&below).unwrap();
    fs::rename(project.path(OF_TYPES), below.join("Types.elm")).unwrap();
    let renamed = client.rename_file(&project.path("src/Backup/Types.elm"), "Models.elm");
    renamed.done();
    let models = project.read("src/Backup/Models.elm");
    assert!(
        models.starts_with("module Backup.Models exposing "),
        "{models}"
    );
    client.assert_symbols(&project.path("src/Backup/Models.elm"), 4);
    // Moving the other copy leaves the importers of Utils with the module they import
    let target = project.path("src/Backup/Helpers.elm");
    let moved = client.move_file(&project.path(OF_UTILS), &target);
    moved.done();
    let helpers = project.read("src/Backup/Helpers.elm");
    assert!(
        helpers.starts_with("module Backup.Helpers exposing "),
        "{helpers}"
    );
    assert_eq!(project.read(MAIN), before[MAIN]);

    // Below a source directory a path that spells no module name is refused, as a move there
    // is. In no source directory the file keeps the first parts of the name it declares.
    project.write(
        "src/pages/Home.elm",
        "module Home exposing (home)\n\n\nhome =\n    1\n",
    );
    let misplaced = client.rename_file(&project.path("src/pages/Home.elm"), "Start.elm");
    assert_has(
        &misplaced.refused(),
        r#""pages" cannot be part of a module name"#,
    );
    assert!(project.has("src/pages/Home.elm"));
    project.write(
        "examples/Support/Fake.elm",
        "module Support.Fake exposing (fake)\n\n\nfake =\n    1\n",
    );
    let supported = client.rename_file(&project.path("examples/Support/Fake.elm"), "Stub.elm");
    supported.done();
    let stub = project.read("examples/Support/Stub.elm");
    assert!(stub.starts_with("module Support.Stub exposing "), "{stub}");
}

#[test]
fn a_module_below_two_source_directories_is_itself_when_a_copy_of_it_is_made() {
    // "src" and "src/Sub" are both source directories, and Sub/Utils.elm is the module Sub.Utils
    // of the first
    let project = Dir::fixture();
    project.add_source_directory("src/Sub");
    let utils = project.read(UTILS);
    let below = utils.replace("module Utils exposing", "module Sub.Utils exposing");
    project.write("src/Sub/Utils.elm", below);
    fs::remove_file(project.path(UTILS)).unwrap();
    project.replace(MAIN, "import Utils exposing", "import Sub.Utils exposing");
    let client = Client::of(project.root());
    client.assert_symbols(&project.path("src/Sub/Utils.elm"), 3);

    // A backup of it, made while the server runs, still says "module Sub.Utils"
    let backup = project.read("src/Sub/Utils.elm");
    project.write("src/ZZBackup.elm", &backup);
    let renamed = client.rename_file(&project.path(TYPES), "Models.elm");
    renamed.done();
    assert_lines(
        &project.read("src/Sub/Utils.elm"),
        "import Models exposing (User)",
    );
    assert_eq!(project.read("src/ZZBackup.elm"), backup);
    fs::remove_file(project.path("src/ZZBackup.elm")).unwrap();
    client.assert_compiles(&project.path(MAIN));
}

#[test]
fn a_copy_that_is_there_when_the_server_starts_takes_no_modules_name_either() {
    let project = Dir::fixture();
    let text = project.read(UTILS);
    // One before Utils.elm in any order of names and one after it. The order of the walk is the
    // file system's.
    let copies = ["src/Aaa.elm", "src/Zzz.elm"];
    for copy in copies {
        project.write(copy, &text);
    }
    let client = Client::of(project.root());

    let renamed = client.rename_file(&project.path(TYPES), "Models.elm");
    renamed.done();
    assert_lines(&project.read(UTILS), "import Models exposing (User)");
    for copy in copies {
        assert_eq!(project.read(copy), text);
    }
}

/// The elm.json of a package that exposes some modules
fn package_that_exposes(modules: &str) -> String {
    // The summary has words that spell a module's name and are no entry of the list
    format!(
        r#"{{
    "type": "package",
    "name": "author/shop",
    "summary": "Shop.Units in grams",
    "license": "BSD-3-Clause",
    "version": "1.0.0",
    "exposed-modules": {modules},
    "elm-version": "0.19.0 <= v < 0.20.0",
    "dependencies": {{
        "elm/core": "1.0.0 <= v < 2.0.0"
    }},
    "test-dependencies": {{}}
}}
"#
    )
}

#[test]
fn a_package_lists_the_modules_that_it_exposes_by_their_new_names() {
    let listed = |[units, extra]: [&str; 2]| {
        format!(
            r#"[
        "{units}",
        "{extra}"
    ]"#
        )
    };
    // Lists under titles. A title that spells a module's name is no module.
    let under_titles = |[units, extra]: [&str; 2]| {
        format!(
            r#"{{
        "Shop.Units": [
            "{units}"
        ],
        "Tools": [
            "{extra}"
        ]
    }}"#
        )
    };
    type Layout<'l> = &'l dyn Fn([&str; 2]) -> String;
    for layout in [&listed as Layout, &under_titles] {
        let elm_json = |names| package_that_exposes(&layout(names));
        let project = Dir::new();
        project.write("elm.json", elm_json(["Shop.Units", "Shop.Units.Extra"]));
        project.write(
            "src/Shop/Units.elm",
            "\
module Shop.Units exposing (grams)

import Shop.Units.Extra


grams : Int -> Int
grams n =
    Shop.Units.Extra.pad n
",
        );
        project.write(
            "src/Shop/Units/Extra.elm",
            "\
module Shop.Units.Extra exposing (pad)


pad : Int -> Int
pad n =
    n
",
        );
        // As the compiler builds it for its users, with every module that it exposes
        let assert_package_builds = || {
            let ran = elm_make(project.root(), &[]);
            assert_eq!(ran.code, 0, "{}{}", ran.stdout, ran.stderr);
        };
        let client = Client::of(project.root());
        assert_package_builds();

        // Nothing else of the file changes, and neither does its layout
        let units = project.path("src/Shop/Units.elm");
        client.rename_file(&units, "Measures.elm").done();
        let renamed = elm_json(["Shop.Measures", "Shop.Units.Extra"]);
        assert_eq!(project.read("elm.json"), renamed);
        assert_package_builds();

        let extra = project.path("src/Shop/Units/Extra.elm");
        client.move_file(&extra, "src/Tools/Pad.elm").done();
        let moved = elm_json(["Shop.Measures", "Tools.Pad"]);
        assert_eq!(project.read("elm.json"), moved);
        assert_lines(&project.read("src/Shop/Measures.elm"), "import Tools.Pad");
        assert_package_builds();
    }
}
