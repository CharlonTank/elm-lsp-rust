//! A function that moves to another module: its doc comment goes with it, every import and every
//! call follows it, and no other line of the modules changes

use serde_json::{json, Value};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::{fs, io};

use crate::support::{assert_has, assert_holds, assert_lacks, assert_lines, Answer, Client, Dir};

/// The import of Types in Main.elm once formatName is there
const TYPES_IMPORT: &str = "import Types exposing (User, defaultUser, formatName)";

/// A project with more modules, and a server that moves functions between them. Each module is a
/// file below src/, and goes by its name.
struct Moving {
    project: Dir,
    client: Client,
}

impl Moving {
    /// The project that most tests work on with some modules more. Main imports a part of them,
    /// and a build of it compiles those.
    fn between(modules: &[(&str, String)], imported: &[&str]) -> Self {
        let project = Dir::fixture();
        for (module, text) in modules {
            project.write(&format!("src/{module}.elm"), text);
        }
        project.import_in_main(imported);
        let client = Client::of(project.root());
        Self { project, client }
    }

    fn path(&self, module: &str) -> String {
        self.project.path(&format!("src/{module}.elm"))
    }

    fn text(&self, module: &str) -> String {
        self.project.read(&format!("src/{module}.elm"))
    }

    /// The arguments of a call that moves a function, by a line of the module that it is in
    #[track_caller]
    fn arguments(&self, name: &str, line: &str, [from, to]: [&str; 2]) -> Value {
        let text = self.text(from);
        let place = text.split('\n').position(|it| it == line);
        json!({
            "file_path": self.path(from),
            "line": place.unwrap_or_else(|| panic!("no line {line} in\n{text}")),
            "function_name": name,
            "target_module": self.path(to),
        })
    }

    #[track_caller]
    fn shift(&self, name: &str, line: &str, places: [&str; 2]) -> Answer {
        let mut arguments = self.arguments(name, line, places);
        arguments["character"] = json!(0);
        self.client.call("elm_move_function", arguments)
    }

    /// The same without a column, which says nothing about the function that is meant
    #[track_caller]
    fn shift_by_line(&self, name: &str, line: &str, places: [&str; 2]) -> Answer {
        let arguments = self.arguments(name, line, places);
        self.client.call("elm_move_function", arguments)
    }

    /// Check the first lines of a module
    #[track_caller]
    fn assert_begins(&self, module: &str, lines: &str) {
        let text = self.text(module);
        let first = text.split_inclusive('\n').take(lines.lines().count());
        assert_eq!(first.collect::<String>(), lines, "{module}");
    }

    #[track_caller]
    fn assert_ends(&self, module: &str, code: &str) {
        let text = self.text(module);
        assert!(text.ends_with(code), "no\n{code}\nat the end of\n{text}");
    }

    #[track_caller]
    fn assert_main_compiles(&self) {
        self.client.assert_compiles(&self.path("Main"));
    }
}

/// A function that makes a string of a string, below two blank lines
fn word_with(name: &str, body: &str) -> String {
    format!("\n\n{name} : String -> String\n{name} text =\n    {body}\n")
}

/// Such functions, which give back what they get
fn words(names: &[&str]) -> String {
    names.iter().map(|name| word_with(name, "text")).collect()
}

/// A type with one variant of its name, below two blank lines
fn kind(name: &str) -> String {
    format!("\n\ntype {name}\n    = {name}\n")
}

/// The module that several tests move functions to
fn told() -> String {
    "module Told exposing (told)\n\n\ntold : Int\ntold =\n    0\n".to_string()
}

#[test]
fn a_function_is_moved_into_a_port_module_whose_name_holds_a_digit() {
    let project = Dir::fixture();
    project.write(
        "src/Step2.elm",
        "port module Step2 exposing (send)\n\n\nport send : String -> Cmd msg\n",
    );
    project.write("src/Bare.elm", "one =\n    1\n");
    let client = Client::of(project.root());
    let before = project.sources();

    // A file without a module line has no name to import the function from
    let refused = client.move_format_name(project.root(), "Bare.elm");
    assert_eq!(
        refused.refused(),
        format!(
            "{} declares no module. No file was changed",
            project.path("src/Bare.elm")
        )
    );
    assert_eq!(project.sources(), before);

    let moved = client.move_format_name(project.root(), "Step2.elm");
    moved.done();
    assert_lines(
        &project.read("src/Step2.elm"),
        "port module Step2 exposing (formatName, send)",
    );
    // Utils.elm still calls the function, and Main.elm listed it in its import of Utils
    let import = "import Step2 exposing (formatName)";
    assert_lines(&project.read("src/Utils.elm"), import);
    assert_lines(&project.read("src/Main.elm"), import);
}

#[test]
fn a_module_without_an_import_gets_its_first_one_above_its_declarations() {
    // A template in a string, with a line that reads like an import in the first column and one
    // that is indented
    let page = r#"page : String
page =
    """
import Html exposing (text)
    import Html.Attributes
"""
"#;
    // heading calls title, so Templates imports title from where it goes
    let heading = "\n\nheading : String\nheading =\n    title\n";
    let title = "\n\ntitle : String\ntitle =\n    \"Title\"\n";
    let templates = [
        "module Templates exposing (page, title)\n\n\n",
        page,
        title,
        heading,
    ];
    let modules = [("Templates", templates.concat()), ("Told", told())];
    let of = Moving::between(&modules, &["Templates", "Told"]);

    of.shift("title", "title =", ["Templates", "Told"]).done();
    let head = "\
module Templates exposing (page)

import Told exposing (title)


";
    assert_eq!(of.text("Templates"), [head, page, heading].concat());
    of.assert_main_compiles();
}

/// A comment that reads like a module line and is none
const ONCE: &str = "\
{- Once this was
module Notes exposing (shout)
-}
";

/// Below a module line: the doc comment of the module under two other comments, each of which
/// holds what opens one
const LEGAL: &str = "
-- Licensed to no one {-| in particular
{- All rights
{-| reserved -}
-}

{-| The small print.
-}
";

/// Below the doc comment of a module: the one of its first declaration, under two other comments
const NOTED: &str = "\
-- A note.
{- And another. -}
{-| Documentation for kept. -}
kept : String -> String
";

/// A module that imports nothing, with a string that has a line that reads like an import
const GEN: &str = r#"module Gen exposing (page)


page : String
page =
    """module Page exposing (view)
import Words exposing (shout)
"""
"#;

/// Modules whose exposing lists and imports are laid out in ways of their own
fn modules_with_lists() -> Vec<(&'static str, String)> {
    let mut modules = Vec::new();
    let mut add = |module, pieces: &[&str]| modules.push((module, pieces.concat()));

    // A list that elm-format does not get on one line, with an item that has parentheses of its
    // own, and with comments that hold what a list is made of. Words imports nothing, so its
    // first import goes below the list, and not into the comment that reads like one.
    add(
        "Words",
        &[
            ONCE,
            "\
module Words exposing
    ( shout -- loud, (very)
    , Kind(..)
    , whisper {- , quiet ( -}
    )

{- The words.
import Later (one day)
-}
",
            &kind("Kind"),
            &words(&["shout"]),
            &word_with("whisper", "shout text"),
        ],
    );
    add(
        "Text",
        &[
            "\
module Text exposing
    ( Case(..) -- every case (for now), and more
    , lower {- ) -}
    )
",
            &kind("Case"),
            &words(&["lower"]),
        ],
    );
    let solo = "module Solo exposing (Flag(..), only {- ) -})\n";
    add("Solo", &[solo, &kind("Flag"), &words(&["only"])]);
    let note = "module Note exposing (keep {- ) -}) -- (\n";
    add("Note", &[note, &words(&["keep"])]);
    let one = "module One exposing (single)\n";
    add("One", &[one, &words(&["single", "unused"])]);
    let alone = "module Alone exposing (alone)\n";
    add("Alone", &[alone, &words(&["alone"])]);
    add(
        "Caller",
        &[r#"module Caller exposing (called)

import Alone


called : String
called =
    Alone.alone "x"
"#],
    );
    // No import, and a doc comment that belongs to the first declaration and not to the module.
    // Each module from here on calls the function that moves, and imports it from where it goes.
    add(
        "Doc",
        &[
            "\
module Doc exposing (said, told)


{-| What was said.
-}
said : String -> String
said text =
    told text
",
            &words(&["told"]),
        ],
    );
    add(
        "Legal",
        &[
            "module Legal exposing (fine, print)\n",
            LEGAL,
            "

{-| What is fine.
-}
fine : String -> String
fine text =
    print text
",
            &words(&["print"]),
        ],
    );
    // The module line opens a comment that goes on below it, and the first function is used by
    // the second
    add(
        "Stamp",
        &[
            "module Stamp exposing (ink, stamp) {- Licensed\nto no one\n-}\n",
            &words(&["ink"]),
            &word_with("stamp", "ink text"),
        ],
    );
    add(
        "Noted",
        &[
            "module Noted exposing (kept, sent)\n\n{-| Module documentation. -}\n",
            NOTED,
            "kept text =\n    sent text\n",
            &words(&["sent"]),
        ],
    );
    // A list in groups, as a package lays one out beside its docs: two names to a line
    add(
        "Grouped",
        &[
            "\
module Grouped exposing
    ( one, two
    , three, four
    )
",
            &words(&["one", "two", "three", "four"]),
        ],
    );
    // A list with comments on lines of their own, a name that is commented out and the title of
    // a group, and with comments behind three of its names, one of which closes on the line
    // below
    add(
        "Shelf",
        &[
            "\
module Shelf exposing
    ( top -- on top
    -- , gone
    , middle -- in the middle
    -- The rest
    , bottom {- at the
      bottom -}
    , under
    , floor
    )
",
            &words(&["top", "middle", "bottom", "under", "floor"]),
        ],
    );
    // A list with spaces inside its parentheses, one that closes on the line of its last name,
    // and one with a comment between a comma and the name behind it
    let wide = "module Wide exposing ( wide )\n";
    add("Wide", &[wide, &words(&["wide"])]);
    let closed = "module Closed exposing\n    ( near\n    , far )\n";
    add("Closed", &[closed, &words(&["near", "far"])]);
    let front = "module Front exposing (ahead, {- then -} behind)\n";
    add("Front", &[front, &words(&["ahead", "behind"])]);
    // A list with its commas at the ends of the lines, a comment behind one of them and two
    // names on one line
    add(
        "Ends",
        &[
            "\
module Ends exposing (alpha,
    beta, -- about beta
    gamma,
    delta, epsilon,
    omega
    )
",
            &words(&["alpha", "beta", "gamma", "delta", "epsilon", "omega"]),
        ],
    );
    // A list whose commas end some lines and begin others, with a comment between a comma and
    // the name behind it, and an import that lists two of its names in the same way
    add(
        "Seasons",
        &[
            "\
module Seasons exposing (spring,
    summer
    , -- the fall
      autumn
    , winter
    )
",
            &words(&["spring", "summer", "autumn", "winter"]),
        ],
    );
    add(
        "Calendar",
        &[r#"module Calendar exposing (year)

import Seasons exposing (spring,
    summer
    , winter
    )


year : String
year =
    summer (winter "x")
"#],
    );
    add("Gen", &[GEN]);
    // Four files that take shout from Words. The first has an item with parentheses of its own
    // in front of it, and in its import of Text. The second has all of Text already, and names
    // Words by itself as well. The third gives Words another name, and the fourth imports it
    // twice.
    add(
        "Reader",
        &[r#"module Reader exposing (read)

import Text exposing (Case(..), lower)
import Words exposing (Kind(..), shout)


read : String
read =
    shout (lower "x")
"#],
    );
    add(
        "Keeper",
        &[r#"module Keeper exposing (kept)

import Text exposing (..)
import Words exposing (shout)


kept : ( String, Words.Kind )
kept =
    ( shout (lower "x"), Words.Kind )
"#],
    );
    add(
        "Aliased",
        &[r#"module Aliased exposing (loud)

import Words as W exposing (shout)


loud : String
loud =
    shout "x"
"#],
    );
    add(
        "Twice",
        &[r#"module Twice exposing (twice)

import Words exposing (Kind(..))
import Words exposing (shout)


twice : ( String, Kind )
twice =
    ( shout "x", Kind )
"#],
    );
    modules
}

#[test]
fn a_function_moves_between_modules_whatever_their_exposing_lists_look_like() {
    let imported = [
        "Aliased", "Calendar", "Caller", "Closed", "Doc", "Ends", "Front", "Keeper", "Legal",
        "Note", "Noted", "Reader", "Seasons", "Shelf", "Solo", "Stamp", "Text", "Twice", "Wide",
        "Words",
    ];
    let of = Moving::between(&modules_with_lists(), &imported);
    let shift = |name: &str, from: &str, to: &str| {
        let line = format!("{name} text =");
        of.shift(name, &line, [from, to])
    };
    let into_text = |name: &str, from: &str| shift(name, from, "Text").done();

    // The first name of a list, then its last
    let first = into_text("shout", "Words");
    let lines: Vec<&str> = first.split('\n').collect();
    assert_eq!(
        lines[3..lines.len() - 1],
        [
            "- Updated source module's exposing list",
            "- Updated target module's exposing list",
            "- Updated imports in 4 other file(s).",
        ]
    );
    let words = "\
module Words exposing
    ( Kind(..)
    , whisper {- , quiet ( -}
    )

import Text exposing (shout)



{- The words.
";
    of.assert_begins("Words", &[ONCE, words].concat());
    of.assert_begins(
        "Text",
        "\
module Text exposing
    ( Case(..) -- every case (for now), and more
    , lower {- ) -}
    , shout
    )
",
    );
    // An import that exposed nothing else stays where its file names the module by itself, and
    // goes where not. Kind was of no use to Reader, and with it goes the import.
    of.assert_begins(
        "Reader",
        "\
module Reader exposing (read)

import Text exposing (Case(..), lower, shout)


",
    );
    of.assert_begins(
        "Keeper",
        "\
module Keeper exposing (kept)

import Text exposing (..)
import Words

",
    );
    of.assert_begins(
        "Aliased",
        "\
module Aliased exposing (loud)

import Text exposing (shout)


",
    );
    of.assert_begins(
        "Twice",
        "\
module Twice exposing (twice)

import Text exposing (shout)
import Words exposing (Kind(..))
import Words

",
    );
    assert_eq!(of.text("Gen"), GEN);
    // Of the names of Text, Words used shout in whisper alone, so its import of Text goes
    into_text("whisper", "Words");
    let words = "\
module Words exposing
    ( Kind(..)
    )

{- The words.
import Later (one day)
-}
";
    of.assert_begins("Words", &[ONCE, words].concat());
    of.assert_begins(
        "Text",
        "\
module Text exposing
    ( Case(..) -- every case (for now), and more
    , lower {- ) -}
    , shout
    , whisper
    )
",
    );

    // A list on one line, with the parentheses of another item in front of the name and one
    // more in a comment. The comment stays where it is in both lists: the name leaves the one
    // in front of it, and joins the other behind the last name.
    shift("only", "Solo", "Note").done();
    of.assert_begins(
        "Solo",
        "module Solo exposing (Flag(..) {- ) -})\n\n\ntype Flag\n",
    );
    of.assert_begins("Note", "module Note exposing (keep, only {- ) -}) -- (\n");
    of.assert_main_compiles();

    // A list cannot be empty, so the only name in one stays with what no other module could use
    let one = of.text("One");
    assert_eq!(
        shift("single", "One", "Text").refused(),
        "Cannot move \"single\": One would expose nothing, so that no module could use what stays. Name unused in also to move it too, or expose unused in One. No file was changed"
    );
    assert_eq!(of.text("One"), one);
    // Nor can a module, so the file of one that has nothing else stays, or moves itself
    let alone = of.text("Alone");
    assert_eq!(
        shift("alone", "Alone", "New").refused(),
        "Cannot move \"alone\": Alone would have nothing left. Move the file itself there, with move_file. No file was changed"
    );
    of.project.write(
        "src/Idle.elm",
        "module Idle exposing (idle)\n\nimport Alone\n\n\nidle : Int\nidle =\n    1\n",
    );
    let emptied = into_text("alone", "Alone");
    let lines: Vec<&str> = emptied.split('\n').collect();
    assert_eq!(
        lines[1..lines.len() - 1],
        [
            &format!(
                "- Left {} as it was, since a module cannot be empty. Nothing of it is used any more, so delete it, with the import of it that is left in src/Idle.elm",
                of.path("Alone")
            ),
            "- Added function to target file",
            "- Updated target module's exposing list",
            "- Updated imports in 1 other file(s).",
        ]
    );
    assert_eq!(of.text("Alone"), alone);
    of.assert_begins(
        "Caller",
        r#"module Caller exposing (called)

import Text


called : String
called =
    Text.alone "x"
"#,
    );

    // A name that leaves a group leaves the lines of the list as they were
    into_text("two", "Grouped");
    of.assert_begins(
        "Grouped",
        "\
module Grouped exposing
    ( one
    , three, four
    )
",
    );
    into_text("four", "Grouped");
    of.assert_begins(
        "Grouped",
        "\
module Grouped exposing
    ( one
    , three
    )
",
    );
    into_text("three", "Grouped");
    of.assert_begins("Grouped", "module Grouped exposing (one)\n");

    // A name that has a line to itself takes the comment behind it along, and leaves the lines
    // below as they were
    into_text("middle", "Shelf");
    of.assert_begins(
        "Shelf",
        "\
module Shelf exposing
    ( top -- on top
    -- , gone
    -- The rest
    , bottom {- at the
      bottom -}
    , under
    , floor
    )
",
    );
    // A comment that goes on below the name stays whole, and keeps the line
    into_text("bottom", "Shelf");
    of.assert_begins(
        "Shelf",
        "\
module Shelf exposing
    ( top -- on top
    -- , gone
    -- The rest
     {- at the
      bottom -}
    , under
    , floor
    )
",
    );
    // Behind the first name, the comments stay on their lines too, and the next name on its own
    into_text("top", "Shelf");
    of.assert_begins(
        "Shelf",
        "\
module Shelf exposing
    (
    -- , gone
    -- The rest
     {- at the
      bottom -}
      under
    , floor
    )
",
    );
    // A name joins a list without the space in front of the parenthesis, in the order that
    // elm-format gives it
    shift("under", "Shelf", "Wide").done();
    of.assert_begins(
        "Shelf",
        "\
module Shelf exposing
    (
    -- , gone
    -- The rest
     {- at the
      bottom -}
      floor
    )
",
    );
    of.assert_begins("Wide", "module Wide exposing ( under, wide )\n");
    // The last name of a list leaves the parenthesis that closes the list on its line
    into_text("far", "Closed");
    of.assert_begins(
        "Closed",
        "\
module Closed exposing
    ( near
     )


near : String -> String
",
    );
    // And the first name leaves the comment in front of the next one
    into_text("ahead", "Front");
    of.assert_begins(
        "Front",
        "module Front exposing ({- then -} behind)\n\n\nbehind : String -> String\n",
    );

    // Where the commas end the lines, a name takes the comma behind it along, and the comment
    // of the name above stays
    into_text("gamma", "Ends");
    of.assert_begins(
        "Ends",
        "\
module Ends exposing (alpha,
    beta, -- about beta
    delta, epsilon,
    omega
    )
",
    );
    // A name that shares its line leaves the other one on it
    into_text("delta", "Ends");
    of.assert_begins(
        "Ends",
        "\
module Ends exposing (alpha,
    beta, -- about beta
    epsilon,
    omega
    )
",
    );
    // The last name has no comma behind it, so the one in front goes, from in front of a
    // comment as well
    into_text("omega", "Ends");
    of.assert_begins(
        "Ends",
        "\
module Ends exposing (alpha,
    beta, -- about beta
    epsilon
    )
",
    );
    into_text("epsilon", "Ends");
    of.assert_begins(
        "Ends",
        "\
module Ends exposing (alpha,
    beta -- about beta
    )
",
    );
    into_text("beta", "Ends");
    of.assert_begins("Ends", "module Ends exposing (alpha\n    )\n");
    // Where the comma behind begins the line below, the comma in front goes, in the module line
    // and in an import
    into_text("summer", "Seasons");
    of.assert_begins(
        "Seasons",
        "\
module Seasons exposing (spring
    , -- the fall
      autumn
    , winter
    )
",
    );
    of.assert_begins(
        "Calendar",
        "\
module Calendar exposing (year)

import Seasons exposing (spring
    , winter
    )
import Text exposing (summer)

",
    );
    // A comment between a comma and the name behind it stays on its line, though the comma goes
    into_text("autumn", "Seasons");
    of.assert_begins(
        "Seasons",
        "\
module Seasons exposing (spring
     -- the fall
    , winter
    )
",
    );

    // The first import of a module goes above the doc comment of its first declaration
    into_text("told", "Doc");
    of.assert_begins(
        "Doc",
        "\
module Doc exposing (said)

import Text exposing (told)


{-| What was said.
-}
said : String -> String
",
    );
    // And below the doc comment of the module, which is the first one that is no part of
    // another comment
    into_text("print", "Legal");
    let below = "
import Text exposing (print)


{-| What is fine.
-}
fine : String -> String
";
    let legal = ["module Legal exposing (fine)\n", LEGAL, below].concat();
    of.assert_begins("Legal", &legal);
    // Of two doc comments the first is the module's, whatever stands between the two
    into_text("sent", "Noted");
    let head = "\
module Noted exposing (kept)

{-| Module documentation. -}

import Text exposing (sent)
";
    of.assert_begins("Noted", &[head, NOTED].concat());
    // And below the comment that the module line opens, which an import inside it would be a
    // part of
    into_text("ink", "Stamp");
    of.assert_begins(
        "Stamp",
        "\
module Stamp exposing (stamp) {- Licensed
to no one
-}

import Text exposing (ink)

",
    );
    of.assert_main_compiles();
}

#[test]
fn a_function_moves_out_of_every_import_that_lists_it() {
    let names = ["one", "two", "three", "other", "more"];
    let source = format!("module Src exposing ({})\n", names.join(", "));
    let user = |module: &'static str, imports: &str, body: &str| {
        let text = format!(
            "module {module} exposing (use)\n\n{imports}\n\n\nuse : String\nuse =\n    {body}\n"
        );
        (module, text)
    };
    // The same import twice, one of them under an alias, and two lists that hold other names as
    // well
    let modules = [
        ("Src", source + &words(&names)),
        (
            "Dest",
            "module Dest exposing (kept)\n".to_string() + &words(&["kept"]),
        ),
        user(
            "Same",
            "import Src exposing (one)\nimport Src exposing (one)",
            r#"one "x""#,
        ),
        user(
            "Alias",
            "import Src exposing (two)\nimport Src as S exposing (two)",
            r#"two (S.other "x")"#,
        ),
        user(
            "Mixed",
            "import Src exposing (three, other)\nimport Src exposing (more, three)",
            r#"three (other (more "x"))"#,
        ),
    ];
    let of = Moving::between(&modules, &["Same", "Alias", "Mixed"]);

    for (name, module, imports) in [
        ("one", "Same", "import Src\nimport Src"),
        ("two", "Alias", "import Src\nimport Src as S"),
        (
            "three",
            "Mixed",
            "import Src exposing (other)\nimport Src exposing (more)",
        ),
    ] {
        let moved = of.shift(name, &format!("{name} text ="), ["Src", "Dest"]);
        assert_lines(&moved.done(), "- Updated imports in 1 other file(s).");
        of.assert_main_compiles();
        let head = format!("module {module} exposing (use)\n\nimport Dest exposing ({name})\n");
        of.assert_begins(module, &format!("{head}{imports}\n"));
    }
}

/// A function as elm-format lays one out: a blank line between the bindings of a let, in front
/// of an else and between the branches of a case. The string in three quotes has a line that
/// starts in the first column, and so does a comment, which holds three quotes of its own. Two
/// comments close the body: a branch that is commented out, and a block whose second line starts
/// in the first column.
const DESCRIBE: &str = r#"{-| Says how many.
-}
describe : Int -> String
describe count =
    let
        one =
            "one"

        many =
            "many"
    in
    if count > 1 then
        many
-- a note in the first column, with """ in it

    else
        case count of
            1 ->
                one

            other ->
                """
none
"""

            -- 0 ->
            --     "nothing" {- for now

    {- Told apart from what follows
by its first line alone
    -}
"#;

/// Its signature takes two lines, so the definition stands two lines below the start of the
/// function. A block comment opens behind its last token, a string that holds what opens one and
/// a letter of two bytes. A blank line and a note part its doc comment from it, as they part the
/// one of apart.
const KEEP: &str = r#"{-| Docs for keep.
-}

-- a note
keep :
    Int
keep =
    String.length "{-né"{- four letters,
and a line in the first column
    -}
"#;

const APART: &str = "\
{-| Docs for apart.
-}

{- a note -}
apart : Int
apart =
    3
";

/// What follows a function is no part of it: a comment between sections, a function with a doc
/// comment of its own, one whose name starts with a letter outside ASCII. That one calls the
/// three functions that move, so its module imports them from where they go.
const ETES: &str = "\
étés : Int
étés =
    keep + apart + String.length (describe 2)
";

/// The only function that stays where another one moved, and calls it
fn second(calls: &str) -> String {
    format!("\n\nsecond : Int\nsecond =\n    {calls}\n")
}

#[test]
fn a_function_moves_whole_with_its_doc_comment_and_takes_nothing_else_along() {
    let section = ["\n\n-- SECTION\n\n\n", ETES].concat();
    let kinds = kind("Kind");
    let rest = format!("\n\n-- SECTION\n\n\n{KEEP}\n\n{ETES}\n\n{APART}{kinds}");
    // Shapes has a doc comment and no import
    let of_shapes =
        |exposed: &str| format!("module Shapes exposing ({exposed})\n\n{{-| Shapes.\n-}}\n");
    let shapes = of_shapes("describe, keep, étés, apart") + "\n\n" + DESCRIBE + &rest;
    let tail = "\
module Tail exposing (head, tail)


head : Int
head =
    tail


tail : Int
tail =
    2
";
    let one = |name: &str| format!("{name} : Int\n{name} =\n    1\n");
    // Neither has an import. The one doc comment of First stands right above its first function,
    // and the one of Lone apart from it, which makes it the module's. In each module second
    // calls the function that moves, which the module then imports from where it goes.
    let first = ["{-| The first.\n-}\n", &one("first")].concat();
    // What stands between the module line and the first function of a module, which stays with
    // the module
    let own_docs = [
        ("Lone", "\n{-| About Lone.\n-}\n"),
        // The one doc comment of Listed stands right above its first function as well, and lists
        // names with @docs
        (
            "Listed",
            "\n{-| What the module is for.\n\n@docs listed, second\n\n-}\n",
        ),
        // The compiler reads @docs anywhere in a comment: in the middle of a line in Spoken, on
        // the one line of Brief's, indented in Indented's
        (
            "Spoken",
            "\n\n{-| What Spoken is for. See @docs spoken, second\n-}\n",
        ),
        ("Brief", "\n{-| @docs brief, second -}\n"),
        (
            "Indented",
            "\n{-| What Indented is for.\n\n    @docs indented, second\n\n-}\n",
        ),
    ];
    // This one names @docstrings, a word of its own
    let worded = ["{-| Its @docstrings are elsewhere.\n-}\n", &one("worded")].concat();
    // The doc comment of beta stands apart from it, and alpha is the first thing in a module
    // without imports
    let beta = "\n\n{-| Doc of beta.\n-}\n\nbeta : Int\nbeta =\n    alpha\n";
    // A comment that the last import opens, and one that the last token of a function opens.
    // Each holds a line that reads like a doc comment, above a function that has none.
    let noted = "\
import Tail {- a note behind the last import
{-| that reads like a doc comment -}
-}
";
    let trail = "\
trail : Int
trail =
    5 {- and one behind the last token
{-| that reads like one too -}
    -}
";
    let plain = "plain : Int\nplain =\n    4\n";
    let kept = "\n\nkept : Int\nkept =\n    plain + trail\n";

    let mut modules = vec![
        ("Shapes", shapes),
        ("Told", told()),
        ("Tail", tail.to_string()),
        (
            "First",
            format!("module First exposing (first, second)\n\n\n{first}") + &second("first"),
        ),
        (
            "Worded",
            format!("module Worded exposing (worded, second)\n\n{worded}") + &second("worded"),
        ),
        (
            "Apart",
            format!(
                "module Apart exposing (alpha, beta)\n\n\n{}{beta}",
                one("alpha")
            ),
        ),
        (
            "Trail",
            format!(
                "module Trail exposing (kept, plain, trail)\n\n{noted}\n\n{trail}\n\n{plain}{kept}"
            ),
        ),
    ];
    for (module, docs) in own_docs {
        let name = module.to_lowercase();
        let apart = if module == "Lone" { "\n\n" } else { "" };
        let head = format!("module {module} exposing ({name}, second)\n{docs}{apart}");
        modules.push((module, head + &one(&name) + &second(&name)));
    }
    let imported = [
        "Apart", "Brief", "First", "Indented", "Listed", "Lone", "Shapes", "Spoken", "Tail",
        "Told", "Trail", "Worded",
    ];
    let of = Moving::between(&modules, &imported);
    let into_told = |name: &str, from: &str| of.shift(name, &format!("{name} ="), [from, "Told"]);

    // Only what stands at the file's top level moves: nothing of its head, and no binding of a
    // let
    let untouched = of.project.sources();
    let head = of.shift("Shapes", "{-| Shapes.", ["Shapes", "Told"]);
    assert_eq!(
        head.refused(),
        "No declaration found at line 3. Expected: Shapes"
    );
    let binding = of.shift("one", "        one =", ["Shapes", "Told"]);
    assert_has(
        &binding.refused(),
        r"^Safety check failed: Expected function 'one' but found 'describe' at line 12\.",
    );
    assert_eq!(of.project.sources(), untouched);

    // Each file is compared whole: two blank lines stand between what is declared, and one line
    // end closes a file
    let of_told = |exposed: &str| {
        format!("module Told exposing ({exposed})\n\n\ntold : Int\ntold =\n    0\n\n\n{DESCRIBE}")
    };
    let describe = of.shift("describe", "describe count =", ["Shapes", "Told"]);
    describe.done();
    assert_eq!(of.text("Told"), of_told("describe, told"));
    // The import stands below the doc comment of the module, which an import above it would
    // hand to keep
    let import = |names: &str| format!("\nimport Told exposing ({names})\n");
    let head = of_shapes("keep, étés, apart") + &import("describe");
    assert_eq!(of.text("Shapes"), head + &rest);

    // The doc comment of a function is the last one above it, also behind a blank line and a
    // note. With the imports above keep, and with a function above apart.
    into_told("keep", "Shapes").done();
    let told = of_told("describe, keep, told") + "\n\n" + KEEP;
    assert_eq!(of.text("Told"), told);
    let head = of_shapes("étés, apart") + &import("describe, keep");
    let left = format!("{head}{section}\n\n{APART}{kinds}");
    assert_eq!(of.text("Shapes"), left);
    into_told("apart", "Shapes").done();
    let told = of_told("apart, describe, keep, told");
    assert_eq!(of.text("Told"), format!("{told}\n\n{KEEP}\n\n{APART}"));
    let head = of_shapes("étés") + &import("apart, describe, keep");
    assert_eq!(of.text("Shapes"), head + &section + &kinds);

    // The last function of a file leaves the blank lines above it to no one
    into_told("tail", "Tail").done();
    assert_eq!(
        of.text("Tail"),
        "\
module Tail exposing (head)

import Told exposing (tail)


head : Int
head =
    tail
"
    );

    // The first function of a module takes the doc comment right above it along
    into_told("first", "First").done();
    let head = "module First exposing (second)\n".to_string() + &import("first");
    assert_eq!(of.text("First"), head + &second("first"));
    of.assert_ends("Told", &format!("\n\n\n{first}"));
    // And leaves the module its own. A doc comment with @docs is the module's, wherever the
    // first function starts. It lists what is still there.
    for (module, docs) in own_docs {
        let name = module.to_lowercase();
        into_told(&name, module).done();
        let docs = match module {
            "Listed" => docs.replace("listed, ", ""),
            _ => docs.to_string(),
        };
        let head = format!("module {module} exposing (second)\n{docs}") + &import(&name);
        assert_eq!(of.text(module), head + &second(&name));
        of.assert_ends("Told", &format!("\n    1\n\n\n{}", one(&name)));
    }
    // One without it is the function's where it stands right above it
    into_told("worded", "Worded").done();
    let head = "module Worded exposing (second)\n".to_string() + &import("worded");
    assert_eq!(of.text("Worded"), head + &second("worded"));
    of.assert_ends("Told", &format!("\n    1\n\n\n{worded}"));

    // Without its first function, the doc comment of the next one is the first thing below the
    // module line. It is no doc comment of the module for that, and the import does not part it
    // from beta.
    into_told("alpha", "Apart").done();
    let head = "module Apart exposing (beta)\n".to_string() + &import("alpha");
    assert_eq!(of.text("Apart"), head + beta);

    // A line that reads like a doc comment is none inside another comment, wherever that one
    // opens
    into_told("plain", "Trail").done();
    let head = "module Trail exposing (kept, trail)\n".to_string() + &import("plain");
    assert_eq!(of.text("Trail"), format!("{head}{noted}\n\n{trail}{kept}"));
    of.assert_ends("Told", &format!("\n    1\n\n\n{plain}"));
    let by_line = of.shift_by_line("trail", "trail =", ["Trail", "Told"]);
    by_line.done();
    let head = "module Trail exposing (kept)\n".to_string() + &import("plain, trail");
    assert_eq!(of.text("Trail"), head + noted + kept);
    of.assert_ends("Told", &format!("\n    4\n\n\n{trail}"));
    of.assert_main_compiles();
}

/// A number with its doc comment, below two blank lines
fn number(name: &str, value: u32) -> String {
    format!("\n\n{{-| The number {name}.\n-}}\n{name} : Int\n{name} =\n    {value}\n")
}

#[test]
fn a_function_stays_in_its_file_where_the_parser_could_not_read_the_lines_around_it() {
    let (one, two, three) = (number("one", 1), number("two", 2), number("three", 3));
    // The compiler takes a case in brackets that close on the line of its last branch, as code
    // that is laid out by hand has it. The parser does not. For it the function with that case
    // goes on to the end of the file, and the two below it are none of the symbols.
    let rounded = "

rounded : Int -> List Int
rounded number =
    [ case number of
       1 ->
        2
       _ ->
        number]
";
    let laid = "module Laid exposing (one, rounded, three, two)\n";
    // A file in the middle of an edit, with a string that is left open. The parser ends that
    // declaration on the type signature of the next one, which stays without it and without its
    // doc comment.
    let open = "\n\nopen : String\nopen =\n    \"left open\n";
    let edited = "module Edited exposing (..)\n";
    // Two declarations that the symbols lack, above the first function and between two. Only a
    // module of the core library declares an operator.
    let kernel = "module Kernel exposing (..)\n\n\ninfix right 5 (::) = one\n";
    let infix = "\n\ninfix left  6 (+)  = two\n";
    // A type signature that has lost its definition. The parser reads it, and the symbols have
    // no function for it.
    let bare = "module Bare exposing (..)\n\n\nlost : Int\n";
    // A branch that is missing, and a module line that never closes its list. Each leaves its
    // file without a symbol.
    let iffy = "\
module Iffy exposing (..)


one : Int -> Int
one number =
    if number > 0 then
        1
";
    let listed = "module Listed exposing (one, two\n";
    // One bracket that is left open, and the parser gives the file up: it has no symbol at all
    let half = "\
module Half exposing (..)


one : Maybe Int -> Int
one maybe =
    case maybe of
        Nothing -> (
";
    // A line of a body that starts in the first column. The function ends above it, for the
    // parser and for the compiler.
    let cut = "

cut : Int -> Int
cut number =
    case number of
        1 ->
            2
";
    let behind = "\
\"left behind
        _ ->
            3
";
    let of_cut = "module Cut exposing (..)\n";
    let modules = [
        ("Laid", [laid, &one, rounded, &two, &three].concat()),
        ("Edited", [edited, &one, open, &two, &three].concat()),
        ("Kernel", [kernel, &one, infix, &two].concat()),
        ("Bare", [bare, &one].concat()),
        ("Iffy", [iffy, &two].concat()),
        ("Listed", [listed, &one, &two].concat()),
        ("Half", [half, &two].concat()),
        ("Cut", [of_cut, cut, behind, &two].concat()),
        ("Told", told()),
    ];
    let of = Moving::between(&modules, &["Laid", "Told"]);
    of.assert_main_compiles();

    let into_told =
        |name: &str, line: &str, from: &str| of.shift_by_line(name, line, [from, "Told"]);
    let assert_unread = |name: &str, line: &str, from: &str, lines: &str| {
        let because = format!(
            r#"^Cannot move "{name}": the parser could not read {lines} of \S*{from}\.elm, so it cannot tell where that begins and ends\. No file was changed\."#
        );
        assert_has(&into_told(name, line, from).refused(), &because);
    };
    let assert_unlisted = |name: &str, line: &str, from: &str, lines: &str| {
        let because = format!(
            r#"^Cannot move "{name}": the parser finds no declaration in {lines} of \S*{from}\.elm, above it, so it cannot tell where that begins\. No file was changed\."#
        );
        assert_has(&into_told(name, line, from).refused(), &because);
    };

    // The function that the parser could not read, by its signature and by its body, and the
    // two that it took for a part of that one
    let untouched = of.project.sources();
    let lines = "lines 12 to 31";
    assert_unread("rounded", "rounded : Int -> List Int", "Laid", lines);
    assert_unread("rounded", "       1 ->", "Laid", lines);
    assert_unread("two", "two =", "Laid", lines);
    assert_unread("three", "three : Int", "Laid", lines);
    // The function below a declaration that the parser could not read, which can end anywhere
    assert_unread("two", "two =", "Edited", "lines 12 to 18");
    // And the one below a declaration that is none of the symbols
    assert_unlisted("one", "one =", "Kernel", "line 4");
    assert_unlisted("two", "two =", "Kernel", "line 14");
    assert_unlisted("one", "one =", "Bare", "line 4");
    // A file without a symbol, by a line that the parser could not read and by one above those
    assert_unread("two", "two =", "Half", "lines 5 to 14");
    assert_unread("one", "one : Maybe Int -> Int", "Half", "lines 5 to 14");
    assert_unread("two", "two =", "Iffy", "lines 5 to 14");
    assert_unread("two", "two =", "Listed", "lines 1 to 15");
    assert_eq!(of.project.sources(), untouched);

    // What stands above those lines moves as ever, and so does what stands below the next
    // declaration
    into_told("one", "one =", "Laid").done();
    of.assert_ends("Told", &one);
    into_told("three", "three =", "Edited").done();
    of.assert_ends("Told", &three);
    // Edited calls three nowhere, so it gets no import of it
    assert_eq!(of.text("Edited"), [edited, &one, open, &two].concat());
    // A function above such lines goes as far as the parser read it, and the rest of its body
    // stays behind
    into_told("cut", "cut number =", "Cut").done();
    of.assert_ends("Told", cut);
    let left = [of_cut, "\n\n", behind, &two].concat();
    assert_eq!(of.text("Cut"), left);

    // elm-format lays the case out as the parser knows it
    let format = || {
        let laid = json!({ "file_path": of.path("Laid") });
        of.client.call("elm_format", laid).done()
    };
    format();
    into_told("two", "two =", "Laid").done();
    of.assert_ends("Told", &two);
    into_told("rounded", "rounded number =", "Laid").done();
    // To the compiler and to elm-format, the doc comment of the first declaration is that of the
    // module where it has no import
    of.assert_begins(
        "Laid",
        "module Laid exposing (three)\n\n{-| The number three.\n",
    );
    let laid = of.text("Laid");
    format();
    assert_eq!(of.text("Laid"), laid);
}

#[test]
fn a_function_stays_in_its_file_where_its_lines_hold_another_declaration() {
    let number = |name: &str, value: u32| format!("\n\n{name} : Int\n{name} =\n    {value}\n");
    // A function that is defined twice, as a copy leaves it before it has a name of its own. The
    // parser begins the second definition at the type signature of the first, over the two
    // functions between them.
    let twice = [
        "module Twice exposing (bar, baz, foo)\n",
        &number("foo", 1),
        &number("bar", 1),
        &number("baz", 1),
        "\n\nfoo =\n    2\n",
    ];
    // A type signature that an edit parted from its definition, with a function and its doc
    // comment in between
    let parted = "\
module Parted exposing (helper, view)


view : Int -> Int


{-| Helps.
-}
helper : Int
helper =
    1


view n =
    n + helper
";
    // The same with a declaration of one line in between
    let lone = "\
module Lone exposing (helper, view)


view : Int -> Int


helper = 1


view n =
    n + helper
";
    // A type signature that an edit left below its definition, and a function laid out the
    // ordinary way
    let flipped = "\
module Flipped exposing (flipped, plain)


flipped =
    1


flipped : Int


plain : Int
plain =
    2
";
    let modules = [
        ("Twice", twice.concat()),
        ("Parted", parted.to_string()),
        ("Lone", lone.to_string()),
        ("Flipped", flipped.to_string()),
        ("Told", told()),
    ];
    // Not one of these compiles, so Main imports none of them
    let of = Moving::between(&modules, &[]);
    let untouched = of.project.sources();

    for (name, line, from, other, lines) in [
        // The second definition and the first, and a function between the two
        ("foo", "    2", "Twice", "foo", "lines 4 to 6"),
        ("foo", "foo : Int", "Twice", "foo", "lines 4 to 20"),
        ("baz", "baz =", "Twice", "foo", "lines 4 to 20"),
        // The function whose signature stands apart, by either of its two parts, and the one in
        // between
        (
            "view",
            "view : Int -> Int",
            "Parted",
            "helper",
            "lines 9 to 11",
        ),
        ("view", "view n =", "Parted", "helper", "lines 9 to 11"),
        ("helper", "helper =", "Parted", "view", "lines 4 to 15"),
        ("view", "view n =", "Lone", "helper", "line 7"),
    ] {
        let refused = of.shift_by_line(name, line, [from, "Told"]).refused();
        let because = format!(
            r#"^Cannot move "{name}": it shares lines of \S*{from}\.elm with "{other}", which the parser reads as {lines}\. A type signature there stands apart from its definition, or a name is defined twice, so it cannot tell where "{name}" begins and ends\. No file was changed\."#
        );
        assert_has(&refused, &because);
    }
    // The function whose signature stands below its definition, by either of its two parts
    for line in ["flipped =", "flipped : Int"] {
        let refused = of.shift_by_line("flipped", line, ["Flipped", "Told"]);
        assert_has(
            &refused.refused(),
            r#"^Cannot move "flipped": its type signature stands below its definition, at line 8 of \S*Flipped\.elm, so the index cannot tell where it begins and ends\. No file was changed\."#,
        );
    }
    // A function laid out the ordinary way, called for on the blank line above its type
    // signature, is not there
    let mut above = of.arguments("plain", "plain : Int", ["Flipped", "Told"]);
    above["line"] = json!(9);
    let refused = of.client.call("elm_move_function", above).refused();
    assert_eq!(refused, "No declaration found at line 10. Expected: plain");
    assert_eq!(of.project.sources(), untouched);
}

#[test]
fn a_function_is_moved_in_a_project_that_holds_a_link_to_nothing_and_a_dot_file() {
    let project = Dir::fixture();
    let link = project.root().join("src/.#Main.elm");
    symlink("someone@host.1234", link).unwrap();
    // What macOS keeps beside Main.elm on some volumes. No module has such a name, whatever the
    // file holds.
    let main = project.read("src/Main.elm");
    project.write("src/._Main.elm", &main);
    let client = Client::of(project.root());

    let moved = client.move_format_name(project.root(), "Types.elm");
    moved.done();
    // Main.elm exposed the function from Utils and now takes it from Types
    assert_lines(&project.read("src/Main.elm"), TYPES_IMPORT);
    assert_lines(&project.read("src/Types.elm"), "formatName name =");
    assert_eq!(project.read("src/._Main.elm"), main);
}

#[test]
fn a_function_is_moved_in_a_project_where_a_source_file_is_a_link_to_the_real_one() {
    let (project, elsewhere) = (Dir::fixture(), Dir::new());
    let (main, real) = (project.path("src/Main.elm"), elsewhere.path("Main.elm"));
    fs::rename(&main, &real).unwrap();
    symlink(&real, &main).unwrap();
    let client = Client::of(project.root());

    let moved = client.move_format_name(project.root(), "Types.elm");
    moved.done();
    // The importing module is reached through its link, like any other
    assert_lines(&elsewhere.read("Main.elm"), TYPES_IMPORT);
}

#[test]
fn a_file_with_two_names_is_one_file_when_a_function_moves() {
    const BODY: &str = "formatName name =\n    String.toUpper name";
    // A file has two names when a link leads to it, and when a directory lists it a second time
    let by_link = |file: &Path, second: &Path| symlink(file, second);
    let by_name = |file: &Path, second: &Path| fs::hard_link(file, second);
    type Way<'w> = &'w dyn Fn(&Path, &Path) -> io::Result<()>;
    for name_twice in [&by_link as Way, &by_name] {
        let elsewhere = Dir::new();
        let client = Client::of(elsewhere.root());
        // Main.elm lists formatName in its import of Utils, which the move writes anew in
        // another file
        let shift = |twice: &str, target: &str| {
            let project = Dir::fixture();
            let src = project.root().join("src");
            name_twice(&src.join(twice), &src.join("Second.elm")).unwrap();
            let before = project.sources();
            let moved = client.move_format_name(project.root(), target);
            (moved, before, project.sources())
        };

        // The target under its other name is the target. Written as another file, it was put
        // back as it had been, and the function was in no file.
        let (moved, _, after) = shift("Types.elm", "Types.elm");
        assert_holds(&moved.done(), "Updated imports in 1 other file(s)");
        assert_lines(&after["src/Types.elm"], BODY);
        assert_eq!(after["src/Second.elm"], after["src/Types.elm"]);
        assert_lacks(&after["src/Utils.elm"], &format!("(?m)^{BODY}$"));

        // A file that imports the function is written once
        let (moved, _, after) = shift("Main.elm", "Types.elm");
        assert_holds(&moved.done(), "Updated imports in 1 other file(s)");
        assert_lines(&after["src/Main.elm"], TYPES_IMPORT);
        assert_lines(&after["src/Types.elm"], BODY);

        // The source under its other name is no place to move to
        let (moved, before, after) = shift("Utils.elm", "Second.elm");
        moved.refused();
        assert_eq!(after, before);
    }
}

#[test]
fn a_move_leaves_another_project_beside_the_source_files_unless_it_has_the_module_too() {
    let project = Dir::fixture();
    let main = "\
module Main exposing (shown)

import Utils exposing (formatName)


shown =
    formatName
";
    let projects = [
        ("admin", json!(["src"])),
        ("examples", json!(["src", "../src"])),
    ];
    for (name, directories) in projects {
        let elm_json = json!({ "type": "application", "source-directories": directories });
        project.write(&format!("{name}/elm.json"), elm_json.to_string());
        project.write(&format!("{name}/src/Main.elm"), main);
    }
    let client = Client::of(project.root());
    let moved = client.move_format_name(project.root(), "Types.elm");
    moved.done();
    assert_eq!(project.read("admin/src/Main.elm"), main);
    let changed = main.replace(
        "import Utils exposing (formatName)",
        "import Types exposing (formatName)\nimport Utils",
    );
    assert_eq!(project.read("examples/src/Main.elm"), changed);
}
