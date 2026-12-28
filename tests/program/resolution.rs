//! A rename resolves each name to its declaration as the compiler does, so a namesake keeps its
//! name: another module's function, a parameter, another type's variant, a type that is called
//! like the variant

use regex::Regex;
use serde_json::json;
use std::collections::BTreeMap;

use crate::support::{assert_holds, place_of, Answer, Client, Dir};

/// The Elm files of a project with their texts, by their paths below its root
pub type Files<'f> = [(&'f str, &'f str)];

/// A project with a server, and the texts that a test expects its files to have
pub struct Renaming {
    pub project: Dir,
    pub client: Client,
    /// Those that they had at first, until the test says otherwise
    pub expected: BTreeMap<String, String>,
}

impl Renaming {
    pub fn of(files: &Files) -> Self {
        let project = Dir::with(files);
        let texts = files
            .iter()
            .map(|(path, text)| (path.to_string(), text.to_string()));
        Self {
            client: Client::of(project.root()),
            expected: texts.collect(),
            project,
        }
    }

    /// Rename the function, the type, the variant or the field that stands at a line and a
    /// character of a file, both counted from 0
    pub fn rename(&self, kind: &str, path: &str, place: [u32; 2], names: [&str; 2]) -> Answer {
        let ([line, character], [old_name, new_name]) = (place, names);
        let arguments = json!({
            "file_path": self.project.path(path),
            "line": line,
            "character": character,
            "old_name": old_name,
            "newName": new_name,
        });
        self.client.call(&format!("elm_rename_{kind}"), arguments)
    }

    /// The places that a name is used at, as the answer lists them
    #[track_caller]
    fn references(&self, path: &str, [line, character]: [u32; 2]) -> Vec<String> {
        let path = self.project.path(path);
        let place = json!({ "file_path": path, "line": line, "character": character });
        let found = self.client.call("elm_references", place).done();
        found.split('\n').skip(1).map(String::from).collect()
    }

    /// Expect other code in a file, each time in the place of what is there first
    #[track_caller]
    pub fn expect(&mut self, path: &str, changes: &[(&str, &str)]) {
        let text = self.expected.get_mut(path).unwrap();
        for (code, by) in changes {
            assert_holds(text, code);
            *text = text.replacen(code, by, 1);
        }
    }

    /// Expect other code wherever some stands in a file
    #[track_caller]
    pub fn expect_all(&mut self, path: &str, code: &str, by: &str) {
        let text = self.expected.get_mut(path).unwrap();
        assert_holds(text, code);
        *text = text.replace(code, by);
    }

    #[track_caller]
    pub fn assert_expected(&self) {
        for (path, text) in &self.expected {
            assert_eq!(&self.project.read(path), text, "{path}");
        }
    }

    #[track_caller]
    pub fn assert_compiles(&self, path: &str) {
        self.client.assert_compiles(&self.project.path(path));
    }
}

/// How a rename is refused that would make a name mean something else
fn refusal([old_name, new_name]: [&str; 2], reason: &str) -> String {
    format!("Error: Cannot rename {old_name} to {new_name}: {reason}. No file was changed")
}

const SHELF: [(&str, &str); 4] = [
    (
        "src/Main.elm",
        r#"module Main exposing (main)

import Bag
import Html exposing (Html, text)
import Shelf
import Tray as B


main : Html msg
main =
    if Shelf.isEmpty { bag = [] } && Bag.isEmpty [] && B.isEmpty 0 then
        text "empty"

    else
        text "full"
"#,
    ),
    (
        "src/Bag.elm",
        "\
module Bag exposing (Bag, isEmpty)


type alias Bag =
    List String


isEmpty : Bag -> Bool
isEmpty bag =
    List.isEmpty bag
",
    ),
    (
        "src/Shelf.elm",
        "\
module Shelf exposing (Shelf, isEmpty)

import Bag exposing (Bag)


type alias Shelf =
    { bag : Bag
    }


isEmpty : Shelf -> Bool
isEmpty shelf =
    Bag.isEmpty shelf.bag
",
    ),
    // Its alias B is no module's name, and Main names the module through it alone
    (
        "src/Tray.elm",
        "\
module Tray exposing (isEmpty)


isEmpty : Int -> Bool
isEmpty count =
    count == 0
",
    ),
];

/// Rename the function of Bag, and expect it wherever it is called
#[track_caller]
fn rename_in_bag(of: &mut Renaming) {
    let names = ["isEmpty", "hasNothing"];
    of.rename("function", "src/Bag.elm", [7, 0], names).done();
    of.expect(
        "src/Bag.elm",
        &[
            ("(Bag, isEmpty)", "(Bag, hasNothing)"),
            ("isEmpty : Bag", "hasNothing : Bag"),
            // The function of a package module keeps its name too
            ("isEmpty bag =", "hasNothing bag ="),
        ],
    );
    of.expect("src/Shelf.elm", &[("Bag.isEmpty", "Bag.hasNothing")]);
    of.expect("src/Main.elm", &[("Bag.isEmpty []", "Bag.hasNothing []")]);
    of.assert_expected();
}

#[test]
fn a_function_rename_leaves_another_modules_function_of_that_name_alone() {
    let mut of = Renaming::of(&SHELF);
    let names = ["isEmpty", "hasNothing"];
    of.rename("function", "src/Shelf.elm", [10, 0], names)
        .done();
    of.expect(
        "src/Shelf.elm",
        &[
            ("(Shelf, isEmpty)", "(Shelf, hasNothing)"),
            ("isEmpty : Shelf", "hasNothing : Shelf"),
            ("isEmpty shelf =", "hasNothing shelf ="),
        ],
    );
    of.expect("src/Main.elm", &[("Shelf.isEmpty", "Shelf.hasNothing")]);
    of.assert_expected();
    of.assert_compiles("src/Main.elm");

    rename_in_bag(&mut of);
    of.assert_compiles("src/Main.elm");
}

#[test]
fn a_function_rename_follows_an_alias_even_one_that_is_another_modules_name() {
    // Here Bag is the alias of Shelf, and Bag.isEmpty is Shelf's function
    let window = "\
module Window exposing (view)

import Shelf as Bag


view : Bag.Shelf -> Bool
view shelf =
    Bag.isEmpty shelf
";
    let files = [&SHELF[..], &[("src/Window.elm", window)]].concat();
    let mut of = Renaming::of(&files);
    let names = ["isEmpty", "isZero"];
    of.rename("function", "src/Tray.elm", [3, 0], names).done();
    of.expect_all("src/Tray.elm", "isEmpty", "isZero");
    of.expect("src/Main.elm", &[("B.isEmpty", "B.isZero")]);
    of.assert_expected();

    rename_in_bag(&mut of);
    of.assert_compiles("src/Main.elm");
    of.assert_compiles("src/Window.elm");
}

const GREETING: [(&str, &str); 2] = [
    // A port module, whose port has a name of its own
    (
        "src/Greeting.elm",
        r#"port module Greeting exposing (greeting, sent)


port sent : String -> Cmd msg


greeting : String -> String
greeting name =
    "Hello, " ++ name
"#,
    ),
    (
        "src/Main.elm",
        r#"module Main exposing (main)

import Greeting exposing (greeting)
import Html exposing (Html, text)


isGreeting : String -> String -> Bool
isGreeting text greeting =
    String.startsWith greeting text


viaLet : String -> String
viaLet name =
    let
        greeting : String
        greeting =
            "Hi, "
    in
    greeting ++ name


viaLambda : List String -> List String
viaLambda =
    List.map (\greeting -> greeting ++ "!")


viaCase : Maybe String -> String
viaCase maybe =
    case maybe of
        Just greeting ->
            greeting

        Nothing ->
            greeting "nobody"


viaRecord : { greeting : String } -> String
viaRecord { greeting } =
    greeting


viaUpdate : { name : String } -> { name : String }
viaUpdate greeting =
    { greeting | name = "x" }


nested : { inner : { label : String -> String } }
nested =
    { inner = { label = greeting } }


viaAlias : ( String, String ) -> String
viaAlias (( first, _ ) as greeting) =
    first ++ Tuple.second greeting


main : Html msg
main =
    text (greeting (viaLet (viaCase Nothing ++ viaRecord { greeting = "x" } ++ viaAlias ( "a", "b" ))))
"#,
    ),
];

#[test]
fn a_function_rename_leaves_a_local_variable_of_that_name_alone() {
    let mut of = Renaming::of(&GREETING);
    of.assert_compiles("src/Main.elm");

    let names = ["greeting", "welcome"];
    of.rename("function", "src/Greeting.elm", [6, 0], names)
        .done();
    of.expect_all("src/Greeting.elm", "greeting", "welcome");
    // The new name takes the place in the list that elm-format gives it
    of.expect(
        "src/Greeting.elm",
        &[("(welcome, sent)", "(sent, welcome)")],
    );
    of.expect(
        "src/Main.elm",
        &[
            ("exposing (greeting)", "exposing (welcome)"),
            (r#"greeting "nobody""#, r#"welcome "nobody""#),
            ("label = greeting", "label = welcome"),
            ("text (greeting (", "text (welcome ("),
        ],
    );
    of.assert_expected();
    of.assert_compiles("src/Main.elm");
}

#[test]
fn a_function_rename_that_would_make_a_name_mean_something_else_says_where() {
    let other = r#"module Other exposing (hello)


hello : String
hello =
    "hello"
"#;
    let uses = r#"module Uses exposing (local, shout, viaOther)

import Greeting exposing (greeting)
import Other exposing (hello)


shout : String -> String
shout loud =
    greeting loud


local : String
local =
    greeting "local"


viaOther : String
viaOther =
    hello
"#;
    let more = [("src/Other.elm", other), ("src/Uses.elm", uses)];
    let of = Renaming::of(&[&GREETING[..], &more].concat());
    of.assert_compiles("src/Uses.elm");

    for (new_name, reason) in [
        // The parameter loud would take the renamed call
        (
            "loud",
            "at src/Uses.elm:9 a local loud would hide the renamed function",
        ),
        // Uses declares local itself, and its own declaration would win
        (
            "local",
            "at src/Uses.elm:9 local would name the local that Uses declares",
        ),
        // Uses takes hello from Other already
        (
            "hello",
            "at src/Uses.elm:9 hello would also be the hello that the import of Other exposes",
        ),
    ] {
        let names = ["greeting", new_name];
        let renamed = of.rename("function", "src/Greeting.elm", [6, 0], names);
        assert_eq!(renamed.refused(), refusal(names, reason));
    }
    of.assert_expected();
}

const LABEL: [(&str, &str); 2] = [
    (
        "src/Label.elm",
        r#"module Label exposing (Kind(..), Label, describe, render, size)

-- A tag, a count and a Text are words of this comment


type Kind
    = Plain
    | Text


type alias Label =
    { tag : String
    , kind : Kind
    }


describe : Label -> String
describe label =
    "tag: " ++ label.tag


render : List tag -> Label -> String
render items label =
    String.fromInt (List.length items) ++ describe label


size : List a -> Int
size items =
    let
        count =
            List.length items
    in
    count
"#,
    ),
    (
        "src/Main.elm",
        r#"module Main exposing (main)

import Html exposing (Html, text)
import Label exposing (Kind(..), Label)


main : Html msg
main =
    text (Label.render [] { tag = "x", kind = Text } ++ String.fromInt (Label.size []))
"#,
    ),
];

#[test]
fn a_rename_takes_a_name_that_its_module_spells_unless_it_names_something_there() {
    let mut of = Renaming::of(&LABEL);
    of.assert_compiles("src/Main.elm");

    for (kind, place, names, reason) in [
        // Elm does not let a local variable take the name of a top-level value of its module,
        // wherever it stands
        (
            "function",
            [17, 0],
            ["describe", "count"],
            "at src/Label.elm:30 a local count would shadow the renamed function, which Elm does not allow",
        ),
        // The constructor of the record alias would be the variant's namesake
        (
            "type",
            [10, 11],
            ["Label", "Plain"],
            "Label already declares a variant Plain",
        ),
    ] {
        let renamed = of.rename(kind, "src/Label.elm", place, names);
        assert_eq!(renamed.refused(), refusal(names, reason));
    }
    of.assert_expected();

    // The name of a field and of a type variable, and a word of a comment and of a string
    let names = ["describe", "tag"];
    of.rename("function", "src/Label.elm", [17, 0], names)
        .done();
    of.expect(
        "src/Label.elm",
        &[
            (
                "Label, describe, render, size)",
                "Label, render, size, tag)",
            ),
            ("describe : Label", "tag : Label"),
            ("describe label =", "tag label ="),
            ("++ describe label", "++ tag label"),
        ],
    );
    of.assert_expected();
    of.assert_compiles("src/Main.elm");

    // A custom type can take the name of a variant, which is a name of another kind
    let names = ["Kind", "Text"];
    of.rename("type", "src/Label.elm", [5, 5], names).done();
    of.expect(
        "src/Label.elm",
        &[
            ("exposing (Kind(..), Label,", "exposing (Label, Text(..),"),
            ("type Kind", "type Text"),
            ("kind : Kind", "kind : Text"),
        ],
    );
    of.expect(
        "src/Main.elm",
        &[("exposing (Kind(..), Label)", "exposing (Label, Text(..))")],
    );
    of.assert_expected();
    of.assert_compiles("src/Main.elm");
}

const COUNTER: [(&str, &str); 4] = [
    (
        "src/Main.elm",
        "\
module Main exposing (main)

import Counter
import Html exposing (Html, text)
import Timer


main : Html msg
main =
    text (String.fromInt (Counter.update Counter.Reset 3 + Timer.update Timer.Reset 4))
",
    ),
    (
        "src/Counter.elm",
        "\
module Counter exposing (Msg(..), update)


type Msg
    = Reset
    | Increment


update : Msg -> Int -> Int
update msg count =
    case msg of
        Reset ->
            0

        Increment ->
            count + 1
",
    ),
    (
        "src/Timer.elm",
        "\
module Timer exposing (Msg(..), update)


type Msg
    = Reset
    | Tick


update : Msg -> Int -> Int
update msg seconds =
    case msg of
        Reset ->
            0

        Tick ->
            seconds + 1
",
    ),
    // Takes Counter's variants along unqualified, names Timer's through an alias
    (
        "src/Panel.elm",
        "\
module Panel exposing (Reset(..), both, first)

import Counter exposing (Msg(..))
import Timer as T


type Reset
    = Soft


both : List Msg
both =
    [ Reset, Increment ]


first : Maybe Msg -> Maybe T.Msg -> Reset -> Int
first counter timer reset =
    case ( counter, timer, reset ) of
        ( Just Reset, Just T.Reset, Soft ) ->
            0

        _ ->
            Counter.update Increment (T.update T.Reset 1)
",
    ),
];

#[test]
fn a_variant_rename_leaves_the_variants_of_that_name_of_other_types_alone() {
    let mut of = Renaming::of(&COUNTER);
    of.assert_compiles("src/Panel.elm");

    let names = ["Reset", "Clear"];
    of.rename("variant", "src/Counter.elm", [4, 6], names)
        .done();
    of.expect_all("src/Counter.elm", "Reset", "Clear");
    of.expect("src/Main.elm", &[("Counter.Reset", "Counter.Clear")]);
    of.expect(
        "src/Panel.elm",
        &[
            ("[ Reset, Increment ]", "[ Clear, Increment ]"),
            ("( Just Reset,", "( Just Clear,"),
        ],
    );
    of.assert_expected();
    of.assert_compiles("src/Main.elm");
    of.assert_compiles("src/Panel.elm");
}

#[test]
fn a_variant_rename_that_would_make_a_name_mean_something_else_says_where() {
    let of = Renaming::of(&COUNTER);
    for (new_name, reason) in [
        ("Increment", "Counter already declares a variant Increment"),
        // Panel declares a variant Soft of its own type Reset
        (
            "Soft",
            "at src/Panel.elm:13 Soft would name the Soft that Panel declares",
        ),
    ] {
        let names = ["Reset", new_name];
        let renamed = of.rename("variant", "src/Counter.elm", [4, 6], names);
        assert_eq!(renamed.refused(), refusal(names, reason));
    }
    of.assert_expected();
}

const MODE: [(&str, &str); 3] = [
    (
        "src/Catalog.elm",
        r#"module Catalog exposing (Lookup, empty)


type Lookup
    = Entry String


empty : Lookup
empty =
    Entry ""
"#,
    ),
    (
        "src/Main.elm",
        "\
module Main exposing (main)

import Catalog exposing (Lookup)
import Html exposing (Html, text)
import Mode exposing (Mode(..))


current : Catalog.Lookup
current =
    Catalog.empty


other : Lookup
other =
    current


main : Html msg
main =
    text (Mode.label Mode.Lookup ++ Mode.label Lookup)
",
    ),
    (
        "src/Mode.elm",
        r#"module Mode exposing (Mode(..), label)


type Mode
    = Browse
    | Lookup


label : Mode -> String
label mode =
    case mode of
        Browse ->
            "browse"

        Lookup ->
            "lookup"
"#,
    ),
];

#[test]
fn a_variant_rename_leaves_a_type_of_that_name_alone() {
    let mut of = Renaming::of(&MODE);
    of.assert_compiles("src/Main.elm");

    let names = ["Lookup", "Find"];
    of.rename("variant", "src/Mode.elm", [5, 6], names).done();
    of.expect_all("src/Mode.elm", "Lookup", "Find");
    of.expect(
        "src/Main.elm",
        &[(
            "Mode.label Mode.Lookup ++ Mode.label Lookup",
            "Mode.label Mode.Find ++ Mode.label Find",
        )],
    );
    of.assert_expected();
    of.assert_compiles("src/Main.elm");
}

#[test]
fn a_type_rename_leaves_a_variant_of_that_name_alone() {
    let mut of = Renaming::of(&MODE);
    let names = ["Lookup", "Index"];
    of.rename("type", "src/Catalog.elm", [3, 5], names).done();
    of.expect_all("src/Catalog.elm", "Lookup", "Index");
    of.expect(
        "src/Main.elm",
        &[
            ("exposing (Lookup)", "exposing (Index)"),
            ("Catalog.Lookup", "Catalog.Index"),
            ("other : Lookup", "other : Index"),
        ],
    );
    of.assert_expected();
    of.assert_compiles("src/Main.elm");
}

#[test]
fn the_references_of_a_name_are_the_places_that_its_rename_changes() {
    // The parameters, the variables of a let, a lambda and a case, a record pattern and a field
    // keep out
    let of_greeting = [
        "src/Greeting.elm:1:31",
        "src/Greeting.elm:7:0",
        "src/Greeting.elm:8:0",
        "src/Main.elm:3:26",
        "src/Main.elm:34:12",
        "src/Main.elm:49:24",
        "src/Main.elm:59:10",
    ];
    // The type Lookup and the variant Lookup are two names
    let of_type = [
        "src/Catalog.elm:1:25",
        "src/Catalog.elm:4:5",
        "src/Catalog.elm:8:8",
        "src/Main.elm:3:25",
        "src/Main.elm:8:18",
        "src/Main.elm:13:8",
    ];
    let of_variant = [
        "src/Main.elm:20:26",
        "src/Main.elm:20:47",
        "src/Mode.elm:6:6",
        "src/Mode.elm:15:8",
    ];
    let cases: [(&Files, &str, [u32; 2], &[&str]); 5] = [
        (&GREETING, "src/Main.elm", [33, 12], &of_greeting),
        (&GREETING, "src/Greeting.elm", [7, 0], &of_greeting),
        (&MODE, "src/Main.elm", [12, 8], &of_type),
        (&MODE, "src/Main.elm", [19, 26], &of_variant),
        (&MODE, "src/Mode.elm", [5, 6], &of_variant),
    ];
    for (files, path, place, expected) in cases {
        let of = Renaming::of(files);
        let expected = expected.iter().map(|place| of.project.path(place));
        let expected: Vec<String> = expected.collect();
        assert_eq!(of.references(path, place), expected, "{path} {place:?}");
    }

    // A variant of another type with the name, and a qualifier that is another module's alias,
    // keep out too. The places that the rename changes are read from the texts before and after
    // it.
    let of = Renaming::of(&COUNTER);
    let (path, place) = ("src/Counter.elm", [4, 6]);
    let mut found = of.references(path, place);
    of.rename("variant", path, place, ["Reset", "Clear"]).done();
    let name = Regex::new(r"\bReset\b").unwrap();
    let mut changed = Vec::new();
    for (path, text) in COUNTER {
        let (after, path) = (of.project.read(path), of.project.path(path));
        for (above, (line, now)) in text.lines().zip(after.lines()).enumerate() {
            let there = name.find_iter(line).map(|it| it.range());
            let renamed = there.filter(|there| now.get(there.clone()) == Some("Clear"));
            changed.extend(renamed.map(|it| format!("{path}:{}:{}", above + 1, it.start)));
        }
    }
    found.sort();
    changed.sort();
    assert_eq!(found, changed);
    assert_eq!(found.len(), 5, "{found:?}");
}

const MONEY: [(&str, &str); 3] = [
    (
        "src/Money.elm",
        "\
module Money exposing (Cents(..), Price, add, price)


type Cents
    = Cents Int


type alias Price =
    { amount : Cents
    }


add : Cents -> Cents -> Cents
add (Cents a) (Cents b) =
    Cents (a + b)


price : Int -> Price
price n =
    Price (Cents n)
",
    ),
    (
        "src/Main.elm",
        "\
module Main exposing (main)

import Html exposing (Html, text)
import Money exposing (Cents(..), Price)
import Till


total : Cents
total =
    Money.add (Cents 1) (Money.Cents 2)


main : Html msg
main =
    case total of
        Cents n ->
            text (Till.show (Money.price n))
",
    ),
    // A port module that names both through an alias, in a let and in a lambda
    (
        "src/Till.elm",
        r#"port module Till exposing (sent, show)

import Money as M


port sent : String -> Cmd msg


show : M.Price -> String
show p =
    let
        unwrap : M.Cents -> Int
        unwrap (M.Cents n) =
            n
    in
    String.fromInt (unwrap p.amount) ++ String.concat (List.map (\(M.Cents n) -> String.fromInt n) [ .amount (M.Price (M.Cents 0)) ])
"#,
    ),
];

#[test]
fn a_type_rename_leaves_its_variant_of_that_name_alone_and_takes_a_record_constructor_along() {
    let mut of = Renaming::of(&MONEY);
    of.assert_compiles("src/Main.elm");

    // The variant Cents is a name of its own, which elm_rename_variant renames
    let names = ["Cents", "Amount"];
    of.rename("type", "src/Money.elm", [3, 5], names).done();
    of.expect(
        "src/Money.elm",
        &[
            ("(Cents(..), Price", "(Amount(..), Price"),
            ("type Cents", "type Amount"),
            ("amount : Cents", "amount : Amount"),
            (
                "add : Cents -> Cents -> Cents",
                "add : Amount -> Amount -> Amount",
            ),
        ],
    );
    of.expect(
        "src/Main.elm",
        &[
            (
                "exposing (Cents(..), Price)",
                "exposing (Amount(..), Price)",
            ),
            ("total : Cents", "total : Amount"),
        ],
    );
    of.expect("src/Till.elm", &[("unwrap : M.Cents", "unwrap : M.Amount")]);
    of.assert_expected();
    of.assert_compiles("src/Main.elm");

    // The constructor of a record alias is the alias itself
    let names = ["Price", "Cost"];
    of.rename("type", "src/Money.elm", [7, 11], names).done();
    of.expect(
        "src/Money.elm",
        &[
            ("(Amount(..), Price,", "(Amount(..), Cost,"),
            ("type alias Price", "type alias Cost"),
            ("price : Int -> Price", "price : Int -> Cost"),
            ("    Price (Cents n)", "    Cost (Cents n)"),
        ],
    );
    of.expect(
        "src/Main.elm",
        &[(
            "exposing (Amount(..), Price)",
            "exposing (Amount(..), Cost)",
        )],
    );
    of.expect(
        "src/Till.elm",
        &[
            ("show : M.Price", "show : M.Cost"),
            ("(M.Price (M.Cents 0))", "(M.Cost (M.Cents 0))"),
        ],
    );
    of.assert_expected();
    of.assert_compiles("src/Main.elm");
}

const CART: [(&str, &str); 4] = [
    (
        "src/Stock.elm",
        "\
module Stock exposing (Item, label)


type alias Item =
    { name : String
    }


label : Item -> String
label item =
    item.name
",
    ),
    (
        "src/Cart.elm",
        r#"module Cart exposing (Item, describe)

import Stock


type alias Item =
    { stock : Stock.Item
    , count : Int
    }


describe : Item -> String
describe item =
    String.fromInt item.count ++ " " ++ Stock.label item.stock
"#,
    ),
    (
        "src/Main.elm",
        r#"module Main exposing (main)

import Cart exposing (Item)
import Html exposing (Html, text)
import Stock


apple : Stock.Item
apple =
    { name = "apple" }


line : Item
line =
    Item apple 2


main : Html msg
main =
    text (Cart.describe line)
"#,
    ),
    (
        "tests/CartCheck.elm",
        r#"module CartCheck exposing (two)

import Cart exposing (Item)
import Stock as S


pear : S.Item
pear =
    S.Item "pear"


two : Item -> Bool
two item =
    item.count == 2 && (Cart.Item pear 2).count == 2
"#,
    ),
];

#[test]
fn a_type_rename_leaves_another_modules_type_of_that_name_alone_and_reaches_the_test_modules() {
    let mut of = Renaming::of(&CART);
    of.assert_compiles("tests/CartCheck.elm");

    of.rename("type", "src/Cart.elm", [5, 11], ["Item", "Line"])
        .done();
    of.expect(
        "src/Cart.elm",
        &[
            ("(Item, describe)", "(Line, describe)"),
            ("type alias Item", "type alias Line"),
            ("describe : Item", "describe : Line"),
        ],
    );
    of.expect(
        "src/Main.elm",
        &[
            ("exposing (Item)", "exposing (Line)"),
            ("line : Item", "line : Line"),
            ("Item apple 2", "Line apple 2"),
        ],
    );
    of.expect(
        "tests/CartCheck.elm",
        &[
            ("exposing (Item)", "exposing (Line)"),
            ("two : Item", "two : Line"),
            ("Cart.Item pear", "Cart.Line pear"),
        ],
    );
    of.assert_expected();
    of.assert_compiles("src/Main.elm");
    of.assert_compiles("tests/CartCheck.elm");

    let names = ["Item", "Thing"];
    of.rename("type", "src/Stock.elm", [3, 11], names).done();
    of.expect_all("src/Stock.elm", "Item", "Thing");
    of.expect("src/Cart.elm", &[("Stock.Item", "Stock.Thing")]);
    of.expect("src/Main.elm", &[("Stock.Item", "Stock.Thing")]);
    of.expect_all("tests/CartCheck.elm", "S.Item", "S.Thing");
    of.assert_expected();
    of.assert_compiles("src/Main.elm");
    of.assert_compiles("tests/CartCheck.elm");
}

const TEAM: [(&str, &str); 3] = [
    (
        "src/Account.elm",
        "\
module Account exposing (Account, UserId, owner)


type alias UserId =
    String


type alias Account =
    { owner : UserId
    }


owner : Account -> UserId
owner account =
    account.owner
",
    ),
    (
        "src/Team.elm",
        "\
module Team exposing (UserId, lead)


type alias UserId =
    Int


lead : UserId
lead =
    1
",
    ),
    (
        "src/Main.elm",
        r#"module Main exposing (main)

import Account exposing (Account, UserId)
import Html exposing (Html, text)
import Team exposing (UserId)


who : Account -> String
who account =
    Account.owner account


number : Team.UserId
number =
    Team.lead


main : Html msg
main =
    text (who { owner = "ada" } ++ String.fromInt number)
"#,
    ),
];

#[test]
fn a_type_rename_takes_an_entry_of_an_exposing_list_for_the_type_of_that_import() {
    let of_team = [
        ("src/Team.elm", "UserId", "PersonId"),
        (
            "src/Main.elm",
            "Team exposing (UserId)",
            "Team exposing (PersonId)",
        ),
        ("src/Main.elm", "Team.UserId", "Team.PersonId"),
    ];
    let of_account = [
        ("src/Account.elm", "UserId", "PersonId"),
        ("src/Main.elm", "(Account, UserId)", "(Account, PersonId)"),
    ];
    for (path, changes) in [
        ("src/Team.elm", &of_team[..]),
        ("src/Account.elm", &of_account[..]),
    ] {
        let mut of = Renaming::of(&TEAM);
        of.rename("type", path, [3, 11], ["UserId", "PersonId"])
            .done();
        for (file, code, by) in changes {
            of.expect_all(file, code, by);
        }
        of.assert_expected();
        of.assert_compiles("src/Main.elm");
    }
}

#[test]
fn a_definition_is_found_in_the_module_that_a_name_is_qualified_with() {
    let project = Dir::fixture();
    // Three modules with a function called helper, and Main.elm calls the one of Other
    for name in ["Aaa", "Other"] {
        let text = format!(
            "\
module {name} exposing (helper)


helper : String -> String
helper text =
    text
"
        );
        project.write(&format!("src/{name}.elm"), text);
    }
    let main = "src/Main.elm";
    project.import_in_main(&["Other"]);
    project.replace(
        main,
        "text (greet model.user)",
        "text (Other.helper (greet model.user))",
    );
    let (line, character) = place_of(&project.read(main), "Other.helper");
    let client = Client::of(project.root());

    let place = json!({
        "file_path": project.path(main),
        "line": line,
        "character": character + "Other.".len(),
    });
    let found = client.call("elm_definition", place).done();
    assert_holds(&found, &format!("{}:5:0", project.path("src/Other.elm")));
}
