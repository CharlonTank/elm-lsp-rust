//! What a name stands for where it is used, and what is offered for one that is not known

use serde_json::json;

use crate::asking::Asking;
use crate::support::{assert_builds, assert_has, assert_holds, assert_lines, Client, Dir};

#[test]
fn a_local_binding_has_a_definition_and_references_and_a_rename_that_is_guarded() {
    let project = Dir::fixture();
    let text = "\
module Locals exposing (compute)

import Utils exposing (helper)

compute : { by : Int } -> Int -> Int
compute { by } helper =
    let
        step : Int -> Int
        step n =
            n + helper + by
    in
    step helper
";
    project.write("src/Locals.elm", text);
    let client = Client::of(project.root());
    let file = project.path("src/Locals.elm");

    // The local helper on line 9 is the parameter on line 5, the 6th, and not Utils.helper
    let helper = json!({ "file_path": file, "line": 9, "character": 16 });
    let definition = client.call("elm_definition", helper.clone());
    assert_has(&definition.done(), r"Locals\.elm:6:");
    // The parameter and its two uses
    let references = client.call("elm_references", helper);
    assert_has(&references.done(), "Found 3 references");

    let rename = |line: u32, char: u32, old: &str, new: &str| {
        let name = json!({
            "file": file,
            "line": line,
            "char": char,
            "old_name": old,
            "new_name": new,
        });
        client.call("elm_rename", name)
    };
    // By a use of step, which has a type annotation too
    rename(11, 5, "step", "advance").done();
    let after = project.read("src/Locals.elm");
    assert_has(&after, "advance : Int -> Int");
    assert_has(&after, "advance n =");
    assert_has(&after, "advance helper");
    let field = rename(5, 10, "by", "factor").refused();
    assert_has(&field, "field of a record pattern");
    let taken = rename(11, 5, "advance", "helper").refused();
    assert_has(&taken, "bound already");
}

#[test]
fn only_an_import_that_is_missing_is_offered_and_what_a_module_can_expose() {
    let project = Dir::fixture();
    let text = "\
module Actions exposing (main)

import Types exposing (User)

main : User -> String
main user =
    greet user ++ String.fromInt (identity 1)

hidden : Int
hidden =
    1
";
    project.write("src/Actions.elm", text);
    let client = Client::of(project.root());
    let actions_at = |line: u32, character: u32| {
        let place = json!({
            "file_path": project.path("src/Actions.elm"),
            "start_line": line,
            "start_char": character,
            "end_line": line,
            "end_char": character,
        });
        client.call("elm_code_actions", place)
    };

    // Utils has the greet that is missing
    assert_has(&actions_at(6, 5).done(), "Import greet from Utils");
    // Every module has identity, and user is a parameter
    for character in [35, 11] {
        let none = actions_at(6, character).text;
        assert_has(&none, "No code actions available");
    }

    // The module does not expose hidden
    let expose = json!({
        "file_path": project.path("src/Actions.elm"),
        "start_line": 9,
        "start_char": 1,
        "end_line": 9,
        "end_char": 1,
        "action_title": "Expose hidden",
    });
    client.call("elm_apply_code_action", expose).done();
    let head = "module Actions exposing (hidden, main)";
    assert_lines(&project.read("src/Actions.elm"), head);
}

const PORTS: &str = "\
port module Ports exposing (save, store)


port store : String -> Cmd msg


save : Int -> Cmd msg
save count =
    store (String.fromInt count)
";
const SHELF: &str = "\
module Shelf exposing (put)

import Ports


put : Cmd msg
put =
    Ports.store \"a book\"
";
const IN_JAVASCRIPT: &str = "JavaScript that uses `ports.store` has to say `ports.keep` now";

fn rename_port(project: &Dir) -> serde_json::Value {
    project.write("src/Ports.elm", PORTS);
    project.write("src/Shelf.elm", SHELF);
    json!({ "file": project.path("src/Ports.elm"), "old_name": "store", "new_name": "keep" })
}

fn assert_port_is_renamed(project: &Dir) {
    let renamed = |text: &str| text.replace("store", "keep");
    // The list stays in the order of elm-format
    let ports = renamed(PORTS).replace("(save, keep)", "(keep, save)");
    assert_eq!(project.read("src/Ports.elm"), ports);
    assert_eq!(project.read("src/Shelf.elm"), renamed(SHELF));
    assert_builds(project.root(), "src/Shelf.elm");
}

#[test]
fn a_port_is_renamed_wherever_elm_names_it_and_stays_in_its_module() {
    let project = Dir::fixture();
    let to_keep = rename_port(&project);
    let client = Client::of(project.root());
    let of_ports = json!({ "file_path": project.path("src/Ports.elm") });
    let symbols = client.call("elm_symbols", of_ports).done();
    let expected = "Found 2 symbols:\nstore (port) at line 4\nsave (function) at line 7";
    assert_eq!(symbols, expected);

    let away = json!({ "file": "src/Ports.elm", "name": "store", "target": "src/Shelf.elm" });
    let refused = client.call("elm_move_function", away).refused();
    assert_holds(&refused, "store is a port, and a port stays in its module");

    let renamed = client.call("elm_rename", to_keep).done();
    assert_holds(&renamed, "Renamed port \"store\" to \"keep\"");
    assert_holds(&renamed, IN_JAVASCRIPT);
    assert_port_is_renamed(&project);
}

#[test]
fn a_rename_of_a_port_in_a_draft_tells_of_javascript_too() {
    let of = Asking::new();
    let renamed = of.call("elm_rename", rename_port(&of.project));
    assert_has(&renamed, r"^Written: rename store to keep, in 2 file\(s\)");
    assert_holds(&renamed, IN_JAVASCRIPT);
    assert_port_is_renamed(&of.project);
}
