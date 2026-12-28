//! The test modules of a project, which elm-test compiles beside the source directories: they are
//! below tests/, which elm.json does not say, and a refactoring reaches them all the same

use serde_json::json;

use crate::resolution::Renaming;
use crate::support::{assert_has, assert_holds, assert_lines, Client, Dir};

const CHECK: &str = "tests/PriceCheck.elm";

const PRICE: [(&str, &str); 4] = [
    (
        "src/Main.elm",
        "\
module Main exposing (main)

import Html exposing (Html, text)
import Price


main : Html msg
main =
    text (Price.format Price.Free)
",
    ),
    (
        "src/Price.elm",
        r#"module Price exposing (Price(..), Tag, format, label)


type Price
    = Free
    | Cents Int


type alias Tag =
    { amount : Price
    , note : String
    }


format : Price -> String
format price =
    case price of
        Free ->
            "free"

        Cents cents ->
            String.fromInt cents ++ " ct"


label : Tag -> String
label tag =
    format tag.amount ++ " " ++ tag.note
"#,
    ),
    (
        "tests/PriceCheck.elm",
        r#"module PriceCheck exposing (formatsFree, notes)

import Price exposing (Tag)
import Support


formatsFree : Bool
formatsFree =
    Support.same (Price.format Price.Free) "free"


notes : Tag -> String
notes tag =
    tag.note
"#,
    ),
    // A module of the tests that the others import
    (
        "tests/Support.elm",
        "\
module Support exposing (same)


same : String -> String -> Bool
same one other =
    one == other
",
    ),
];

#[test]
fn a_rename_reaches_the_test_modules() {
    type Case<'c> = (
        &'c str,
        &'c str,
        [u32; 2],
        [&'c str; 2],
        &'c [(&'c str, &'c str, &'c str)],
    );
    let cases: [Case; 4] = [
        (
            "function",
            "src/Price.elm",
            [14, 0],
            ["format", "toText"],
            &[
                ("src/Price.elm", "format, label", "label, format"),
                ("src/Price.elm", "format", "toText"),
                ("src/Main.elm", "Price.format", "Price.toText"),
                (CHECK, "Price.format", "Price.toText"),
            ],
        ),
        (
            "variant",
            "src/Price.elm",
            [4, 6],
            ["Free", "Gratis"],
            &[
                ("src/Price.elm", "Free", "Gratis"),
                ("src/Main.elm", "Price.Free", "Price.Gratis"),
                (CHECK, "Price.Free", "Price.Gratis"),
            ],
        ),
        (
            "field",
            "src/Price.elm",
            [10, 6],
            ["note", "remark"],
            &[
                ("src/Price.elm", "note", "remark"),
                (CHECK, "tag.note", "tag.remark"),
            ],
        ),
        (
            "function",
            "tests/Support.elm",
            [3, 0],
            ["same", "equal"],
            &[
                ("tests/Support.elm", "same", "equal"),
                (CHECK, "Support.same", "Support.equal"),
            ],
        ),
    ];
    for (kind, path, place, names, changes) in cases {
        let mut of = Renaming::of(&PRICE);
        of.rename(kind, path, place, names).done();
        for (file, code, by) in changes {
            of.expect_all(file, code, by);
        }
        of.assert_expected();
        of.assert_compiles(CHECK);
    }
}

#[test]
fn a_module_rename_reaches_the_test_modules_and_a_test_module_can_be_renamed() {
    let mut of = Renaming::of(&PRICE);
    let price = of.project.path("src/Price.elm");
    of.client.rename_file(&price, "Cost.elm").done();
    of.expect_all(CHECK, "Price", "Cost");
    of.expect(CHECK, &[("module CostCheck", "module PriceCheck")]);
    assert_eq!(of.project.read(CHECK), of.expected[CHECK]);
    of.assert_compiles(CHECK);

    // A test module is named by its path below tests/
    let support = of.project.path("tests/Support.elm");
    of.client.rename_file(&support, "Helpers.elm").done();
    of.expect("tests/Support.elm", &[("module Support", "module Helpers")]);
    let helpers = of.project.read("tests/Helpers.elm");
    assert_eq!(helpers, of.expected["tests/Support.elm"]);
    let check = of.project.read(CHECK);
    assert_lines(&check, "import Helpers");
    assert_holds(&check, "Helpers.same");
    of.assert_compiles(CHECK);
}

#[test]
fn the_uses_in_test_modules_are_references_and_their_symbols_are_found() {
    let of = Renaming::of(&PRICE);
    let price = of.project.path("src/Price.elm");
    let place = json!({ "file_path": price, "line": 14, "character": 0 });
    let references = of.client.call("elm_references", place).done();
    assert_holds(&references, CHECK);
    let check = json!({ "file_path": of.project.path(CHECK) });
    let symbols = of.client.call("elm_symbols", check).done();
    assert_holds(&symbols, "formatsFree");
}

#[test]
fn a_test_module_is_built_as_elm_test_builds_it() {
    let decode_check = r#"module DecodeCheck exposing (decoded)

import Json.Decode
import Price
import Support


decoded : Bool
decoded =
    Support.same (Price.format Price.Free) (Result.withDefault "" (Json.Decode.decodeString Json.Decode.string "\"free\""))
"#;
    let broken = "\
module Broken exposing (wrong)

import Price


wrong : Int
wrong =
    Price.format Price.Free
";
    let more = [
        ("tests/DecodeCheck.elm", decode_check),
        ("tests/Broken.elm", broken),
    ];
    let files = [&PRICE[..], &more].concat();
    let project = Dir::with(&files);
    // elm/json is a test-dependency, and only an indirect dependency of the application
    project.replace(
        "elm.json",
        r#""direct": {}"#,
        r#""direct": { "elm/json": "1.1.3" }"#,
    );
    let client = Client::of(project.root());

    client.assert_compiles(&project.path("tests/DecodeCheck.elm"));
    let broken = json!({ "file_path": project.path("tests/Broken.elm") });
    let problems = client.call("elm_diagnostics", broken).done();
    assert_has(&problems, "^Line 8:5 - TYPE MISMATCH");
    // The source modules are built in the project itself, which elm-test leaves alone
    client.assert_compiles(&project.path("src/Main.elm"));
    for (path, text) in files {
        assert_eq!(project.read(path), text);
    }
}
