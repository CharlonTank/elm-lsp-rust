//! Functions and types that move to another module: what they take along, and the imports
//! that every module has after it

use serde_json::{json, Value};
use std::process::Command;

use crate::support::{assert_has, assert_holds, assert_lines, run, Answer, Client, Dir};

/// The text of an Elm file: its head and its declarations, with two blank lines between them
fn module(parts: &[&str]) -> String {
    parts.join("\n\n\n") + "\n"
}

/// A module whose one declaration uses something that it imports
fn user(name: &str, imports: &str, of_type: &str, body: &str) -> String {
    let head = format!("module {name} exposing (use)\n\n{imports}");
    module(&[&head, &format!("use : {of_type}\nuse =\n    {body}")])
}

/// The fixture with some modules more, and a server for it
struct Moving {
    project: Dir,
    client: Client,
}

impl Moving {
    /// The modules by their files below src/. Main.elm imports them, so that a build compiles
    /// them.
    fn with(modules: &[(&str, &str)]) -> Self {
        let project = Dir::fixture();
        for (file, text) in modules {
            project.write(&format!("src/{file}"), text);
        }
        let names = modules.iter().map(|(file, _)| file.strip_suffix(".elm"));
        project.import_in_main(&names.collect::<Option<Vec<_>>>().unwrap());
        let client = Client::of(project.root());
        Self { project, client }
    }

    fn at(&self, file: &str) -> String {
        self.project.path(&format!("src/{file}"))
    }

    #[track_caller]
    fn text(&self, file: &str) -> String {
        self.project.read(&format!("src/{file}"))
    }

    #[track_caller]
    fn to_move(&self, arguments: Value) -> Answer {
        self.client.call("elm_move_function", arguments)
    }

    /// Move the declaration with a name from one file to another one, and some others with it
    #[track_caller]
    fn named(&self, name: &str, also: &[&str], from: &str, to: &str) -> Answer {
        let (file, target) = (self.at(from), self.at(to));
        self.to_move(match also {
            [] => json!({ "file": file, "name": name, "target": target }),
            _ => json!({ "file": file, "name": name, "target": target, "also": also }),
        })
    }

    #[track_caller]
    fn assert_compiles(&self) {
        self.client.assert_compiles(&self.at("Main.elm"));
    }
}

#[test]
fn a_moved_function_takes_along_the_imports_that_it_needs() {
    let of = Moving::with(&[("Target.elm", "module Target exposing (..)\n")]);
    // greet : User -> String. User comes from an import of Utils, and helper is a function of
    // Utils. The target imports both by name, and the function keeps its text.
    let moved = of.to_move(json!({
        "file_path": of.at("Utils.elm"),
        "line": 11,
        "character": 0,
        "function_name": "greet",
        "target_module": of.at("Target.elm"),
    }));
    let imported = "- Imported in target module: Types exposing (User); Utils exposing (helper)";
    assert_lines(&moved.done(), imported);
    let expected = r#"module Target exposing (..)

import Types exposing (User)
import Utils exposing (helper)


greet : User -> String
greet user =
    "Hello, " ++ helper user.name ++ "!"
"#;
    assert_eq!(of.text("Target.elm"), expected);
    of.assert_compiles();
}

#[test]
fn a_move_that_would_close_an_import_cycle_is_refused_and_changes_no_file() {
    let status = "type Status\n    = Active\n    | Gone";
    let shown = "shown : Status -> String\nshown status =\n    yesNo (status == Active)";
    let yes_no = r#"yesNo : Bool -> String
yesNo answer =
    if answer then
        "yes"

    else
        "no""#;
    let head = "module Session exposing (Status(..), yesNo)";
    // Session calls yesNo, so it would import it from Model, which imports Session
    let session = module(&[head, status, shown, yes_no]);
    let model = "\
module Model exposing (Model)

import Session


type alias Model =
    { status : Session.Status
    }
";
    let of = Moving::with(&[("Session.elm", &session), ("Model.elm", model)]);
    let before = of.project.sources();
    let line = session.lines().position(|line| line == "yesNo answer =");
    let mut arguments = json!({
        "file_path": of.at("Session.elm"),
        "line": line.unwrap(),
        "function_name": "yesNo",
        "target_module": of.at("Model.elm"),
    });
    assert_eq!(
        of.to_move(arguments.clone()).refused(),
        "Cannot move \"yesNo\": it would close an import cycle: Session would import Model, \
         which imports Session. Name in also what uses it in Session (shown), to move that \
         too. No file was changed"
    );
    assert_eq!(of.project.sources(), before);

    // With what it says to move along there is no cycle
    arguments["also"] = json!(["shown"]);
    of.to_move(arguments).done();
    let left = module(&["module Session exposing (Status(..))", status]);
    assert_eq!(of.text("Session.elm"), left);
    of.assert_compiles();
}

#[test]
fn a_move_takes_the_imports_of_the_function_along_and_leaves_none_that_only_it_used() {
    let title = "title : Html msg\ntitle =\n    text (shade ++ \"!\")";
    let button = r#"button : msg -> Tint -> Html msg
button message tint =
    div
        [ onClick message
        , Attr.class
            (case tint of
                Dark ->
                    shade

                Light ->
                    ""
            )
        ]
        [ text "Go" ]"#;
    let page = "\
module Page exposing (button, title)

import Html exposing (Html, div, text)
import Html.Attributes as Attr
import Html.Events exposing (onClick)
import Tint exposing (Tint(..), shade)";
    let tint = r#"module Tint exposing (Tint(..), shade)


type Tint
    = Dark
    | Light


shade : String
shade =
    "dark"
"#;
    // It calls the function that moves, so its import would close a cycle if it stayed
    let parts = "\
module Parts exposing (all)

import Page
import Tint


all =
    Page.button () Tint.Dark
";
    let of = Moving::with(&[
        ("Page.elm", &module(&[page, title, button])),
        ("Tint.elm", tint),
        ("Parts.elm", parts),
    ]);
    let moved = of.named("button", &[], "Page.elm", "Parts.elm").done();
    let imported = "- Imported in target module: Html exposing (Html, div, text); \
                    Html.Attributes as Attr; Html.Events exposing (onClick)";
    assert_lines(&moved, imported);
    let removed = "- Removed the imports of source module that only the function needed";
    assert_lines(&moved, removed);
    // The function keeps its text, and the import that its new module has already lists what
    // it names bare
    let parts = "\
module Parts exposing (all, button)

import Html exposing (Html, div, text)
import Html.Attributes as Attr
import Html.Events exposing (onClick)
import Tint exposing (Tint(..), shade)";
    let all = "all =\n    button () Tint.Dark";
    assert_eq!(of.text("Parts.elm"), module(&[parts, all, button]));
    let page = "\
module Page exposing (title)

import Html exposing (Html, text)
import Tint exposing (shade)";
    assert_eq!(of.text("Page.elm"), module(&[page, title]));
    of.assert_compiles();
}

#[test]
fn functions_move_together_with_what_only_they_use_of_what_their_module_keeps_to_itself() {
    let line = "\
{-| A line of a bill
-}
type alias Line =
    { price : Price }";
    let price = "type Price\n    = Price Int";
    let total = "\
{-| All of it -}
total : List Int -> Html msg
total prices =
    lines (List.map (Price >> Line) prices)";
    let unused = "unused : Int\nunused =\n    step 1";
    let lines = "\
lines : List Line -> Html msg
lines all =
    Html.text (joined (List.map shown all))
    -- without a title";
    let shown = "\
shown : Line -> String
shown line =
    case line.price of
        Price cents ->
            String.fromInt cents";
    let joined = "joined : List String -> String\njoined =\n    String.join \", \"";
    let step = "step : Int -> Int\nstep n =\n    n + 1";
    let shout = "shout : String -> String\nshout words =\n    String.toUpper words";
    let bill = "module Bill exposing (lines, total, unused)\n\nimport Html exposing (Html)";
    let bill = module(&[bill, line, price, total, unused, lines, shown, joined, step]);
    let shop = "\
module Shop exposing (a, b)

import Bill exposing (lines)
import Html exposing (Html)


a : Html msg
a =
    Bill.total [ 1 ]


b : Html msg
b =
    lines []
";
    let of = Moving::with(&[
        ("Bill.elm", &bill),
        (
            "Text.elm",
            &module(&["module Text exposing (shout)", shout]),
        ),
        ("Shop.elm", shop),
    ]);
    let before = of.project.sources();

    // One of the two alone would leave the other without the types
    let alone = of.named("lines", &[], "Bill.elm", "Text.elm").refused();
    assert_eq!(
        alone,
        "Cannot move \"lines\": at src/Bill.elm:27 lines uses Line, which Bill does not \
         expose, so Text cannot reach it. Name Line, Price in also to move them too. No file \
         was changed"
    );
    let unknown = of.named("lines", &["totals"], "Bill.elm", "Text.elm");
    assert_has(
        &unknown.text,
        r#"^No declaration "totals" at the top level of .*Bill\.elm\. No file was changed$"#,
    );
    assert_eq!(of.project.sources(), before);

    // A harness can send the list as text
    let (from, to) = (of.at("Bill.elm"), of.at("Text.elm"));
    let as_text = json!({ "file": from, "target": to, "name": "lines", "also": "[\"total\"]" });
    let moved = of.to_move(as_text).done();
    let named = r#"Successfully moved "lines", "total" from Bill to Text."#;
    assert_lines(&moved, named);
    let along = r#"- Moved along what only the functions used: "Line", "Price", "shown", "joined""#;
    assert_lines(&moved, along);
    let bill = module(&["module Bill exposing (unused)", unused, step]);
    assert_eq!(of.text("Bill.elm"), bill);
    let text = "module Text exposing (lines, shout, total)\n\nimport Html exposing (Html)";
    let text = module(&[text, shout, line, price, total, lines, shown, joined]);
    assert_eq!(of.text("Text.elm"), text);
    let imports = "import Html exposing (Html)\nimport Text exposing (lines)";
    let shop = shop.replace(
        "import Bill exposing (lines)\nimport Html exposing (Html)",
        imports,
    );
    let shop = shop.replace("Bill.total", "Text.total");
    assert_eq!(of.text("Shop.elm"), shop);
    of.assert_compiles();
}

#[test]
fn a_module_that_imports_a_namesake_of_the_function_calls_the_moved_one_with_a_qualifier() {
    // Its own header and label hid those of Html and of Other
    let header = "header : String\nheader =\n    \"1\"";
    let label = "label : String\nlabel =\n    \"2\"";
    let tag = "\
module Tag exposing (header, page)

import Html exposing (..)
import Other exposing (label)";
    let page = "page : Html msg\npage =\n    text (header ++ label)";
    let of = Moving::with(&[
        ("Tag.elm", &module(&[tag, header, label, page])),
        (
            "Other.elm",
            "module Other exposing (label)\n\n\nlabel : Int\nlabel =\n    3\n",
        ),
    ]);
    of.named("header", &["label"], "Tag.elm", "Words.elm")
        .done();
    let words = module(&["module Words exposing (header, label)", header, label]);
    assert_eq!(of.text("Words.elm"), words);
    let tag = "\
module Tag exposing (page)

import Html exposing (..)
import Other exposing (label)
import Words


page : Html msg
page =
    text (Words.header ++ Words.label)
";
    assert_eq!(of.text("Tag.elm"), tag);
    of.assert_compiles();
}

#[test]
fn a_type_moves_with_its_variants_and_every_module_takes_it_from_there() {
    let status = "{-| Where somebody is -}\ntype Status\n    = Active\n    | Gone Reason";
    let reason = "type Reason\n    = Left\n    | Fired";
    let label = r#"label : Status -> String
label status =
    case status of
        Gone Fired ->
            "fired"

        _ ->
            "well""#;
    let kind = "type Kind\n    = Kind";
    let session = "module Session exposing (Status(..), label)";
    // One lists the type, one names it with a qualifier alone, and one has it from an import
    // of everything
    let listing = "import Session exposing (Status(..), label)";
    let shop = user("Shop", listing, "String", "label Active");
    let far = user("Far", "import Session", "Session.Status", "Session.Active");
    let open = user("Open", "import Session exposing (..)", "Status", "Active");
    let of = Moving::with(&[
        ("Session.elm", &module(&[session, status, reason, label])),
        (
            "Kinds.elm",
            &module(&["module Kinds exposing (Kind)", kind]),
        ),
        ("Shop.elm", &shop),
        ("Far.elm", &far),
        ("Open.elm", &open),
    ]);
    let before = of.project.sources();
    let alone = of.named("Status", &[], "Session.elm", "Kinds.elm");
    assert_eq!(
        alone.refused(),
        "Cannot move \"Status\": at src/Session.elm:7 Status uses Reason, which Session does \
         not expose, so Kinds cannot reach it. Name Reason in also to move it too. No file was \
         changed"
    );
    assert_eq!(of.project.sources(), before);

    let moved = of.named("Status", &["Reason"], "Session.elm", "Kinds.elm");
    let removed = "Successfully moved \"Status\", \"Reason\" from Session to Kinds.\n\
                   - Removed types from source file";
    assert_lines(&moved.done(), removed);
    let kinds = "module Kinds exposing (Kind, Reason(..), Status(..))";
    let session = "\
module Session exposing (label)

import Kinds exposing (Reason(..), Status(..))";
    let listing = "import Kinds exposing (Status(..))\nimport Session exposing (label)";
    let shop = user("Shop", listing, "String", "label Active");
    let far = user("Far", "import Kinds", "Kinds.Status", "Kinds.Active");
    let open = user(
        "Open",
        "import Kinds exposing (Status(..))",
        "Status",
        "Active",
    );
    for (file, text) in [
        ("Kinds.elm", module(&[kinds, kind, status, reason])),
        ("Session.elm", module(&[session, label])),
        ("Shop.elm", shop),
        ("Far.elm", far),
        ("Open.elm", open),
    ] {
        assert_eq!(of.text(file), text, "{file}");
    }
    of.assert_compiles();

    // A file that is made for it exposes it in the same way
    of.named("Kind", &[], "Kinds.elm", "New/Kind.elm").done();
    let new = module(&["module New.Kind exposing (Kind)", kind]);
    assert_eq!(of.text("New/Kind.elm"), new);
}

#[test]
fn a_moved_function_keeps_its_text_and_names_and_imports_keep_the_order_of_elm_format() {
    let label = "\
label : Kind -> Html msg
label kind =
    b [ A.title (name kind) ] [ text (name kind) ]";
    let page = "\
page : Html msg
page =
    Html.div [] [ Html.text (Kind.name Kind.Small) ]";
    let zoom = "zoom : Int\nzoom =\n    2";
    let imports_of_label = "\
import Html exposing (Html, b, text)
import Html.Attributes as A
import Kind exposing (Kind, name)";
    let label_head = format!("module Label exposing (label, zoom)\n\n{imports_of_label}");
    let view_head = "\
module View exposing (page, zoom)

import Html exposing (Html)
import Kind";
    let kind = r#"module Kind exposing (Kind(..), name)


type Kind
    = Small


name : Kind -> String
name _ =
    "small"
"#;
    let shop = "\
module Shop exposing (all)

import Html exposing (Html)
import Label exposing (label)
import Kind exposing (Kind(..))
import View exposing (page, zoom)


all : ( List (Html msg), Int )
all =
    ( [ label Small, page ], zoom )
";
    let of = Moving::with(&[
        ("Label.elm", &module(&[&label_head, label, zoom])),
        ("Kind.elm", kind),
        ("View.elm", &module(&[view_head, page, zoom])),
        ("Shop.elm", shop),
    ]);
    of.named("label", &[], "Label.elm", "View.elm").done();
    let view_head = format!("module View exposing (label, page, zoom)\n\n{imports_of_label}");
    let view = module(&[&view_head, page, zoom, label]);
    assert_eq!(of.text("View.elm"), view);
    // The imports of Shop were in no order, so they and what they list stay as they are
    let shop = "\
module Shop exposing (all)

import Html exposing (Html)
import Kind exposing (Kind(..))
import View exposing (page, zoom, label)

";
    let after = of.text("Shop.elm");
    assert!(after.starts_with(shop), "{after}");

    // A new name of a function and of a module
    let factor = json!({ "file": of.at("View.elm"), "old": "zoom", "new": "factor" });
    of.client.call("elm_rename", factor).done();
    let zebra = json!({ "file_path": of.at("Kind.elm"), "new_name": "Zebra.elm" });
    let zebra = json!({ "action": "rename_file", "params": zebra });
    of.client.call("elm_edit", zebra).done();
    let view = "\
module View exposing (factor, label, page)

import Html exposing (Html, b, text)
import Html.Attributes as A
import Zebra exposing (Kind, name)
";
    let after = of.text("View.elm");
    assert!(after.starts_with(view), "{after}");
    let imports = "import Zebra exposing (Kind(..))\nimport View exposing (page, factor, label)";
    assert_lines(&of.text("Shop.elm"), imports);
    of.assert_compiles();
    let mut validate = Command::new("elm-format");
    let validate = validate.args(["--validate", "--elm-version=0.19"]);
    assert_eq!(run(validate.arg(of.at("View.elm"))).code, 0);
}

#[test]
fn a_function_is_not_moved_to_a_module_that_has_its_name_nor_to_a_copy_of_another_module() {
    let named = "module Named exposing (..)\n\n\nformatName =\n    1\n";
    let local = "\
module Local exposing (..)


one =
    let
        formatName =
            1
    in
    formatName
";
    let of = Moving::with(&[("Named.elm", named), ("Local.elm", local)]);
    of.project.write("src/Copy.elm", local);
    let before = of.project.sources();
    let root = of.project.root();
    let to = |file: &str| of.client.move_format_name(root, file).refused();
    for (file, reason) in [
        ("Named.elm", "Named already declares a formatName"),
        (
            "Local.elm",
            "at src/Local.elm:6 Local binds a local formatName, which the moved function would \
             be hidden by",
        ),
    ] {
        let expected = format!("Cannot move \"formatName\": {reason}. No file was changed");
        assert_eq!(to(file), expected);
    }
    assert_has(
        &to("Copy.elm"),
        r"Copy\.elm declares module Local, .* Give it a name of its own with elm_rename_file",
    );
    assert_eq!(of.project.sources(), before);
}

/// The head of a module and what its two declarations are, of which `format` moves
const PRICE: [&str; 3] = [
    "module Price exposing (Price, format)",
    "type alias Price =\n    Int",
    "\
format : Int -> String
format cents =
    String.fromInt cents ++ \" cents\"",
];

/// Move `format` away from that module, by its place
#[track_caller]
fn move_format(of: &Moving, target: &str) -> Answer {
    of.to_move(json!({
        "file_path": of.at("Price.elm"),
        "line": 8,
        "function_name": "format",
        "target_module": of.at(target),
    }))
}

/// Check that nothing is left of `format` in the module that it moved away from
#[track_caller]
fn assert_format_is_gone(of: &Moving) {
    let rest = module(&["module Price exposing (Price)", PRICE[1]]);
    assert_eq!(of.text("Price.elm"), rest);
}

#[test]
fn every_call_of_a_moved_function_names_its_new_module() {
    let shout = "\
module Text exposing (shout)


shout : String -> String
shout words =
    String.toUpper words
";
    let using = |name: &str, imports: &str, body: &str| user(name, imports, "String", body);
    // A qualified call in a module that imports Text and in one that does not, one through an
    // alias of Price and of Text, and a call without a qualifier in a module that imports Text
    // without an exposing list. The imports of Price go with their only use.
    let both = "import Price\nimport Text";
    let aliases = "import Price as P\nimport Text as T";
    let bare = "import Price exposing (format)\nimport Text";
    let users = [
        (
            "Shop.elm",
            using("Shop", both, "Text.shout (Price.format 250)"),
            using("Shop", "import Text", "Text.shout (Text.format 250)"),
        ),
        (
            "Till.elm",
            using("Till", "import Price", "Price.format 250"),
            using("Till", "import Text", "Text.format 250"),
        ),
        (
            "Desk.elm",
            using("Desk", aliases, "T.shout (P.format 250)"),
            using("Desk", "import Text as T", "T.shout (T.format 250)"),
        ),
        (
            "Stand.elm",
            using("Stand", bare, "Text.shout (format 250)"),
            using(
                "Stand",
                "import Text exposing (format)",
                "Text.shout (format 250)",
            ),
        ),
    ];
    let price = module(&PRICE);
    let mut modules = vec![("Price.elm", price.as_str()), ("Text.elm", shout)];
    modules.extend(
        users
            .iter()
            .map(|(file, before, _)| (*file, before.as_str())),
    );
    let of = Moving::with(&modules);
    let moved = move_format(&of, "Text.elm").done();
    assert_has(&moved, r"(?m)- Updated imports in 4 other file\(s\)\.$");
    assert_format_is_gone(&of);
    for (file, _, after) in users {
        assert_eq!(of.text(file), after, "{file}");
    }
    of.assert_compiles();
}

#[test]
fn a_function_moves_to_a_module_that_has_no_file_yet() {
    let using = |name: &str, import: &str, function: &str| {
        let body = format!("{function} 250");
        user(name, &format!("import {import}"), "String", &body)
    };
    let of = Moving::with(&[
        ("Price.elm", &module(&PRICE)),
        ("Till.elm", &using("Till", "Price", "Price.format")),
        ("Desk.elm", &using("Desk", "Price as P", "P.format")),
    ]);
    let before = of.project.sources();
    assert_has(
        &move_format(&of, "money/Format.elm").refused(),
        r#"^Cannot move "format": "money" cannot be part of a module name\. "#,
    );
    let no_elm_file = move_format(&of, "Money/Format").refused();
    assert_eq!(no_elm_file, "Target must be the path of an .elm file");
    assert_eq!(of.project.sources(), before);

    let moved = move_format(&of, "Money/Format.elm").done();
    let made = format!("- Made {} for the function", of.at("Money/Format.elm"));
    assert_holds(&moved, &made);
    let new = module(&["module Money.Format exposing (format)", PRICE[2]]);
    assert_eq!(of.text("Money/Format.elm"), new);
    assert_format_is_gone(&of);
    // It goes by its name, or by a short one where the old module did
    let till = using("Till", "Money.Format", "Money.Format.format");
    assert_eq!(of.text("Till.elm"), till);
    let desk = using("Desk", "Money.Format as Format", "Format.format");
    assert_eq!(of.text("Desk.elm"), desk);
    of.assert_compiles();
}

#[test]
fn the_new_module_of_a_function_calls_it_bare_and_no_longer_imports_it_from_the_old_one() {
    let shout = |body: &str| format!("shout : String -> String\nshout words =\n    {body}");
    let head = "module Text exposing (shout)\n\nimport Price exposing (format)";
    let twice = shout("String.toUpper (words ++ format 1 ++ Price.format 2)");
    let of = Moving::with(&[
        ("Price.elm", &module(&PRICE)),
        ("Text.elm", &module(&[head, &twice])),
    ]);
    move_format(&of, "Text.elm").done();
    let bare = shout("String.toUpper (words ++ format 1 ++ format 2)");
    let head = "module Text exposing (format, shout)";
    assert_eq!(of.text("Text.elm"), module(&[head, &bare, PRICE[2]]));
    of.assert_compiles();
}
