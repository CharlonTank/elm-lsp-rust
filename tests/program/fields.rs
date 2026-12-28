//! The fields of a record: a rename and a removal go by the type of the record, and take the
//! field and nothing else

use serde_json::json;

use crate::asking::with;
use crate::support::{assert_holds, assert_lines, place_of, Client, Dir};
use crate::variants::{project_with_pages, settings};

#[test]
fn a_renamed_field_leaves_the_field_of_that_name_in_another_modules_record_alone() {
    let project = project_with_pages();
    let client = Client::of(project.root());

    let title = json!({
        "file_path": project.path("src/Page/Home.elm"),
        "line": 4,
        "character": 6,
        "old_name": "title",
        "newName": "heading",
    });
    client.call("elm_rename_field", title).done();
    assert_lines(
        &project.read("src/Page/Home.elm"),
        "            { model | heading = model.heading }",
    );
    assert_eq!(project.read("src/Page/Settings.elm"), settings());
}

#[test]
fn a_refusal_names_the_packages_that_the_compiler_has_yet_to_fetch() {
    let items = "module Items exposing (..)\n\nimport Shelf\n\n\ntype alias Item =\n    { name : String }\n\n\nfirst items =\n    (Shelf.pick items).name\n";
    let project = Dir::with(&[("src/Items.elm", items)]);
    let client = Client::of(project.root());
    let path = project.path("src/Items.elm");
    let (line, character) = place_of(items, "name :");
    let place = json!({ "file_path": path, "line": line, "character": character });
    let refused = || {
        let names = json!({ "old_name": "name", "newName": "title" });
        let refused = client
            .call("elm_rename_field", with(place.clone(), names))
            .refused();
        assert_eq!(project.read("src/Items.elm"), items);
        refused
    };
    let unknown = format!(
        "the server could not tell the type of the record at {path}:11:24, so it cannot say whether that use belongs to the same record"
    );
    let known = refused();
    assert_holds(&known, &unknown);
    assert!(known.ends_with("Nothing was changed."), "{known}");

    // One that no build has fetched
    project.replace(
        "elm.json",
        r#""elm/core""#,
        r#""author/shelf": "1.0.0", "elm/core""#,
    );
    let missing = "The compiler has not fetched these packages of elm.json yet, so nothing is known of their types: author/shelf. Build the project once, and call again.";
    assert_eq!(refused(), format!("{known} {missing}"));
    let found = client.call("elm_references", place.clone()).refused();
    assert_holds(&found, &unknown);
    assert!(found.ends_with(missing), "{found}");
}

#[test]
fn a_field_is_renamed_wherever_its_record_is_taken_apart() {
    let project = Dir::fixture();
    // The type of the record has to be worked out in a chain, in a pattern that is no argument
    // of a function, and on what such a pattern binds
    let sizes = r"module Sizes exposing (Box, Shape(..), Size, area, double, inside, twice, wide, wider)


type alias Size =
    { width : Float
    , height : Float
    }


type alias Box =
    { size : Size
    }


type Shape
    = Square Size
    | Dot


area : Size -> Float
area size =
    size.width * size.height


inside : Box -> Float
inside box =
    box.size.width


wide : Shape -> Float
wide shape =
    case shape of
        Square { width } ->
            width * 2

        Dot ->
            0


wider : Shape -> Float
wider shape =
    case shape of
        Square size ->
            size.width

        Dot ->
            0


double : Size -> Float
double size =
    let
        { width } =
            size
    in
    width * 2


twice : List Size -> List Float
twice sizes =
    List.map (\{ width } -> width * 2) sizes
";
    project.write("src/Sizes.elm", sizes);
    let client = Client::of(project.root());

    let width = json!({
        "file_path": project.path("src/Sizes.elm"),
        "line": 4,
        "character": 6,
        "old_name": "width",
        "newName": "breadth",
    });
    client.call("elm_rename_field", width).done();
    let renamed = sizes.replace("width", "breadth");
    assert_eq!(project.read("src/Sizes.elm"), renamed);
}

#[test]
fn a_removed_field_takes_nothing_else_along() {
    let project = Dir::fixture();
    // An alias on one line stays with the field that is left, and so does the brace of a
    // literal on several lines whose first field goes
    let pets = r#"module Pets exposing (Person, Pet, rex)


type alias Person = { name : String, age : Int }


type alias Pet =
    { kind : String
    , legs : Int
    }


rex : Pet
rex =
    { kind = "dog"
    , legs = 4
    }
"#;
    project.write("src/Pets.elm", pets);
    let client = Client::of(project.root());

    // The lower one first, so that the line of the other stays where it is
    for field in ["kind", "age"] {
        let (line, character) = place_of(pets, field);
        let place = json!({
            "file_path": project.path("src/Pets.elm"),
            "line": line,
            "character": character,
            "field_name": field,
        });
        client.call("elm_remove_field", place).done();
    }
    let left = r#"module Pets exposing (Person, Pet, rex)


type alias Person = { name : String }


type alias Pet =
    { legs : Int
    }


rex : Pet
rex =
    { legs = 4
    }
"#;
    assert_eq!(project.read("src/Pets.elm"), left);
}
