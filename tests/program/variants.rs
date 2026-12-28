//! The variants of a type: a rename and an added one reach the uses of that type, by its module
//! and not by the bare name

use serde_json::json;

use crate::support::{assert_lacks, assert_lines, Client, Dir};

/// The module of a page. An application has one for each page, and each of them has a Model with
/// a title and a Msg with a NoOp.
pub const HOME: &str = "\
module Page.Home exposing (Model, Msg(..), update)


type alias Model =
    { title : String
    , count : Int
    }


type Msg
    = NoOp
    | Bump


update : Msg -> Model -> Model
update msg model =
    case msg of
        NoOp ->
            { model | title = model.title }

        Bump ->
            model
";

/// Wraps the messages of Home, and has a NoOp of its own
const SHELL: &str = "\
module Shell exposing (Msg(..), step)

import Page.Home


type Msg
    = NoOp
    | Home Page.Home.Msg


step : Msg -> Int -> Int
step msg count =
    case msg of
        NoOp ->
            count

        Home Page.Home.NoOp ->
            count

        Home Page.Home.Bump ->
            count + 1
";

/// The module of another page
pub fn settings() -> String {
    let settings = HOME.replace("Page.Home", "Page.Settings");
    let settings = settings.replace("count : Int", "dark : Bool");
    settings.replace("Bump", "Toggle")
}

/// A project with two pages and the module that wraps the messages of one of them
pub fn project_with_pages() -> Dir {
    let project = Dir::fixture();
    project.write("src/Page/Home.elm", HOME);
    project.write("src/Page/Settings.elm", settings());
    project.write("src/Shell.elm", SHELL);
    project
}

#[test]
fn a_renamed_variant_leaves_the_variant_of_that_name_in_another_module_alone() {
    let project = project_with_pages();
    let client = Client::of(project.root());

    let no_op = json!({
        "file_path": project.path("src/Page/Home.elm"),
        "line": 10,
        "character": 6,
        "old_name": "NoOp",
        "newName": "Idle",
    });
    client.call("elm_rename_variant", no_op).done();
    assert_lines(&project.read("src/Page/Home.elm"), "        Idle ->");
    assert_eq!(project.read("src/Page/Settings.elm"), settings());
    let shell = SHELL.replace("Page.Home.NoOp", "Page.Home.Idle");
    assert_eq!(project.read("src/Shell.elm"), shell);
}

#[test]
fn an_added_variant_is_no_branch_by_its_bare_name_in_a_case_over_another_type() {
    let project = project_with_pages();
    let client = Client::of(project.root());

    let reset = json!({
        "file_path": project.path("src/Page/Home.elm"),
        "type_name": "Msg",
        "new_variant_name": "Reset",
    });
    client.call("elm_add_variant", reset).done();
    assert_lines(&project.read("src/Page/Home.elm"), "        Reset ->");
    // Shell.step matches on the Msg of Shell, which has no Reset. What it lacks is a branch for
    // Home Page.Home.Reset.
    assert_lacks(&project.read("src/Shell.elm"), "(?m)^        Reset ->$");
}

#[test]
fn an_added_variant_comes_with_the_places_that_the_compiler_takes_as_they_are() {
    let project = Dir::fixture();
    let mood = r#"module Mood exposing (..)


type Mood
    = Good
    | Fine
    | Bad


all : List Mood
all =
    [ Good, Fine, Bad ]


isBad : Mood -> Bool
isBad mood =
    mood == Bad


word : Mood -> String
word mood =
    case mood of
        Good ->
            "good"

        Fine ->
            "fine"

        Bad ->
            "bad"


points : Mood -> Int -> Int
points mood n =
    case ( mood, n ) of
        ( Good, _ ) ->
            2

        ( _, 0 ) ->
            1

        _ ->
            0
"#;
    project.write("src/Mood.elm", mood);
    let client = Client::of(project.root());

    let awful = json!({
        "file": project.path("src/Mood.elm"),
        "type": "Mood",
        "variant": "Awful",
    });
    let added = client.call("elm_add_variant", awful).done();
    let mood = project.read("src/Mood.elm");
    let line_of = |code: &str| 1 + mood.lines().position(|line| line == code).unwrap();
    let (list, branch) = (
        line_of("    [ Good, Fine, Bad ]"),
        line_of("        ( _, 0 ) ->"),
    );
    let places = format!(
        "\
The compiler takes these as they are, so see whether each is right for Awful:
  src/Mood.elm:{list} lists Good, Fine, Bad
  src/Mood.elm:{branch} `( _, 0 )`, `_` takes it
Skip git diff/grep; run the compiler once and stop if it passes."
    );
    assert!(added.ends_with(&format!("\n{places}")), "{added}");
}
