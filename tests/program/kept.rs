//! Values that Lamdera keeps or sends, whose types a refactoring does not change without a
//! word, and the snapshots of them that it never changes

use serde_json::json;

use crate::support::{assert_has, assert_lacks, lamdera_elm_json, server, Client, Dir};

const SNAPSHOT: &str = "\
module Evergreen.V1.Types exposing (..)


type ToBackend
    = Draw
    | Erase


type alias Pen =
    { width : Int, colour : Int }


thick : Int
thick =
    3
";

#[test]
fn no_refactoring_writes_in_the_evergreen_snapshots_of_a_lamdera_project() {
    let project = Dir::fixture();
    let types = "src/Evergreen/V1/Types.elm";
    project.write(types, SNAPSHOT);
    let client = Client::of(project.root());

    let file = project.path(types);
    let utils = project.path("src/Utils.elm");
    let kinds = json!({ "file": file, "target": "Kinds.elm" });
    let calls = [
        (
            "elm_add_variant",
            json!({ "file": file, "type": "ToBackend", "variant": "Fill" }),
        ),
        (
            "elm_remove_variant",
            json!({ "file": file, "type": "ToBackend", "name": "Erase" }),
        ),
        (
            "elm_remove_field",
            json!({ "file": file, "type": "Pen", "name": "colour" }),
        ),
        (
            "elm_rename",
            json!({ "file": file, "type": "ToBackend", "name": "Draw", "new_name": "Paint" }),
        ),
        (
            "elm_rename",
            json!({ "file": file, "name": "thick", "new_name": "bold" }),
        ),
        (
            "elm_move_function",
            json!({ "file": file, "name": "thick", "target": utils }),
        ),
        (
            "elm_edit",
            json!({ "action": "rename_file", "params": kinds }),
        ),
    ];
    for (tool, arguments) in calls {
        client.call(tool, arguments).refused();
        assert_eq!(project.read(types), SNAPSHOT, "{tool}");
    }
}

const TYPES: &str = "\
module Types exposing (..)

import Shape


type alias BackendModel =
    { shapes : List Shape.Shape }
";

const SHAPES: &str = "\
module Shape exposing (..)


type Shape
    = Circle
    | Square


type Tool
    = Pen
    | Brush
";

/// A Lamdera project whose BackendModel holds shapes, and no tools
fn lamdera_project() -> Dir {
    let project = Dir::new();
    project.write("elm.json", lamdera_elm_json());
    project.write("src/Types.elm", TYPES);
    project.write("src/Shape.elm", SHAPES);
    project
}

#[test]
fn a_stored_variant_that_gets_another_place_among_the_names_comes_with_a_warning() {
    let project = lamdera_project();
    let client = Client::of(project.root());
    let rename = |of: &str, name: &str, new_name: &str| {
        let shapes = project.path("src/Shape.elm");
        let name = json!({ "file": shapes, "type": of, "name": name, "new_name": new_name });
        client.call("elm_rename", name).done()
    };

    assert_has(
        &rename("Shape", "Circle", "Triangle"),
        r"WARNING, stored data: in Shape\.Shape \(from BackendModel\), Circle was number 1 in the order of the names and Triangle is number 2\. .*lamdera check can miss",
    );
    // One that keeps its place, and a type that Lamdera does not keep
    assert_lacks(&rename("Shape", "Triangle", "Tile"), "WARNING");
    assert_lacks(&rename("Tool", "Pen", "Airbrush"), "WARNING");
    let renamed = SHAPES.replace("Circle", "Tile").replace("Pen", "Airbrush");
    assert_eq!(project.read("src/Shape.elm"), renamed);
}

#[test]
fn a_change_that_affects_stored_values_is_refused_where_there_may_be_no_migrations() {
    let project = lamdera_project();
    let guarded = format!("/nowhere:{}", project.root().display());
    let mut careful = server(&["--no-migrations", &guarded]);
    let client = Client::start(careful.current_dir(project.root()));
    let [shapes, types, target] =
        ["src/Shape.elm", "src/Types.elm", "src/Figure.elm"].map(|file| project.path(file));

    let line = json!({ "file": shapes, "type": "Shape", "variant": "Line" });
    let triangle =
        json!({ "file": shapes, "type": "Shape", "name": "Circle", "new_name": "Triangle" });
    let square = json!({ "file": shapes, "type": "Shape", "name": "Square" });
    let needs = r": Shape\.Shape \(from BackendModel\) needs a migration\. Once this is decided";
    let place = r"Circle was number 1 .* A name that keeps the place is safe\. Once this is decided, make the change with \S*elm_lsp$";
    for (tool, arguments, reason) in [
        ("elm_rename", triangle, place),
        ("elm_add_variant", line, needs),
        ("elm_remove_variant", square, needs),
    ] {
        let refused = client.call(tool, arguments).refused();
        assert_has(
            &refused,
            r"^No file was changed\. Lamdera keeps or sends the values of what this changes",
        );
        assert_has(&refused, reason);
    }
    assert_eq!(project.read("src/Shape.elm"), SHAPES);

    for (of, name, new_name) in [("Shape", "Circle", "Disc"), ("Tool", "Pen", "Airbrush")] {
        let name = json!({ "file": shapes, "type": of, "name": name, "new_name": new_name });
        client.call("elm_rename", name).done();
    }
    let renamed = SHAPES.replace("Circle", "Disc").replace("Pen", "Airbrush");
    assert_eq!(project.read("src/Shape.elm"), renamed);

    // The six types that Lamdera looks for stay in their module
    let move_type = |name: &str, file: &str| {
        let from = json!({ "file": file, "name": name, "target": target });
        client.call("elm_move_function", from)
    };
    assert_eq!(
        move_type("BackendModel", &types).refused(),
        "Cannot move \"BackendModel\": Lamdera needs BackendModel in Types. No file was changed"
    );
    let stored = json!({ "file": types, "name": "BackendModel", "new_name": "Stored" });
    assert_has(
        &client.call("elm_rename", stored).text,
        r"Cannot rename BackendModel: Lamdera needs it in Types\. No file was changed$",
    );

    // A type that moves takes another full name, which counts only for one that holds values
    // of its own type
    project.write(
        "src/Shape.elm",
        renamed.replace("Disc", "Disc (List Shape)"),
    );
    assert_has(
        &move_type("Shape", &shapes).refused(),
        r"^No file was changed\. [^\n]*: Shape\.Shape \(from BackendModel\) needs a migration\. Once this is decided",
    );
    assert!(!project.has("src/Figure.elm"));
    project.write("src/Shape.elm", renamed);
    move_type("Shape", &shapes).done();
    assert_has(
        &project.read("src/Types.elm"),
        r"shapes : List Figure\.Shape",
    );

    // In any other project the server makes such a change
    let mut careful = server(&["--no-migrations", "/nowhere"]);
    let client = Client::start(careful.current_dir(project.root()));
    let line = json!({ "file": target, "type": "Shape", "variant": "Line" });
    client.call("elm_add_variant", line).done();
}
