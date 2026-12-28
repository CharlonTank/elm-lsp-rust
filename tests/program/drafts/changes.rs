//! Any code that an agent changes by way of a draft, and what moves to another file or
//! another module

use regex::Regex;
use serde_json::json;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use crate::asking::{each, number_of, with, Asking, TICKET, TICKETS};
use crate::support::{assert_has, assert_holds, assert_lacks, Dir};

#[test]
fn any_code_changes_by_way_of_a_draft_and_its_errors_come_back_as_questions() {
    let of = Asking::new();
    let badge = "badge : Ticket -> Html msg\nbadge ticket =\n    Html.b [] [ text ticket.titel ]";
    let asked = of.edit(json!([
        {
            "file": of.project.path(TICKET),
            "old": "\"Closed\"\n\n\nall",
            "new": "\"Done\"\n\n\nall",
        },
        { "file": TICKETS, "source": badge, "imports": ["Html"] },
        { "file": "src/Main.elm", "old": "not there", "new": "" },
    ]));
    assert_has(
        &asked,
        r"^Draft d-[0-9a-f]{6}: change src/Ticket\.elm, src/Page/Tickets\.elm, src/Main\.elm\.",
    );
    assert_holds(
        &asked,
        "Not taken:\nsrc/Main.elm: the code in old is not there\n",
    );
    of.assert_unchanged();

    let wrong = of.answer(json!({}));
    assert_holds(
        &wrong,
        "[1] badge : Ticket -> Html msg, does not compile with this change\nTYPE MISMATCH: This `ticket` record does not have a `titel` field",
    );
    of.assert_unchanged();

    let written = of.answer(json!({ "1": { "old": "titel", "new": "title" } }));
    assert_has(
        &written,
        r"^Written: change .*, in 2 file\(s\): src/Page/Tickets\.elm, src/Ticket\.elm\.",
    );
    assert_holds(&of.project.read(TICKET), r#""Done""#);
    assert_has(
        &of.project.read(TICKETS),
        r"\nimport Html exposing \(Html, div, text\)\n(?s:.*)\nbadge ticket =\n    Html\.b \[\] \[ text ticket\.title \]\n$",
    );
    of.assert_builds();
}

#[test]
fn a_draft_changes_a_module_in_a_directory_that_a_link_leads_to() {
    let (of, elsewhere) = (Asking::new(), Dir::new());
    let (link, pages) = (of.project.path("src/Page"), elsewhere.path("Page"));
    fs::rename(&link, &pages).unwrap();
    symlink(&pages, &link).unwrap();
    let badge = "badge : Ticket -> Html msg\nbadge ticket =\n    text ticket.title";
    let written = of.edit(json!([{ "file": TICKETS, "source": badge }]));
    assert_has(&written, r"^Written: change src/Page/Tickets\.elm");
    assert_holds(&elsewhere.read("Page/Tickets.elm"), badge);
    assert_eq!(fs::read_link(&link).unwrap(), Path::new(&pages));
    of.assert_builds();
}

#[test]
fn a_change_of_code_that_is_not_there_or_that_says_no_place_leaves_nothing() {
    let of = Asking::new();
    let asked = of.edit(json!([
        {
            "file": of.project.path(TICKET),
            "old": "\"Closed\"\n\n\nall",
            "new": "\"Done\"\n\n\nall",
        },
        { "file": "src/Page/Ticket.elm", "old": "div []", "new": "span []" },
        { "file": TICKET, "new": "all" },
        { "file": TICKET, "source": " " },
    ]));
    assert_has(
        &asked,
        r"Not taken:\nsrc/Page/Ticket\.elm: there is no such file\. .*\nsrc/Ticket\.elm: new needs old, .*\nsrc/Ticket\.elm: the source is empty\n",
    );
    assert_has(
        &of.answer(json!({})),
        r"^Written: change (?s:.*) in 1 file\(s\): src/Ticket\.elm\.",
    );
    let after = of.project.sources();
    assert!(after.keys().eq(of.before.keys()), "{after:?}");
    of.assert_builds();
}

#[test]
fn an_error_goes_with_the_answer_that_has_what_it_misses() {
    let of = Asking::new();
    let ticket = of.project.path(TICKET);
    let broken = [("isClosed", "isOdd"), ("isLive", "isEven")].map(|(name, missing)| {
        json!({ "file": ticket, "source": format!("{name} _ =\n    {missing} 1") })
    });
    let asked = of.edit(json!(broken));
    assert_holds(&asked, "2 question(s)");
    let odd = r#"isOdd : Int -> Bool
isOdd n =
    not (isEven n)


isEven : Int -> Bool
isEven n =
    modBy 2 n == 0"#;
    let right = json!({
        "old": "isOdd 1",
        "new": "isOdd 3",
        "imports": ["Odd exposing (isEven, isOdd)"],
    });
    let written = of.say(json!({
        "answers": { number_of(&asked, "isClosed"): right },
        "edits": [{ "file": "src/Odd.elm", "source": odd }],
    }));
    assert_has(&written, "^Written: ");
    of.assert_builds();
}

#[test]
fn old_names_code_without_its_blank_lines_in_a_file_with_returns_too() {
    let of = Asking::new();
    let old = r#"label status =
    case status of
        Open ->
            "Open"
        InProgress ->
            "In progress""#;
    let last = "\"Under way\"\n\n        -- the last one";
    let new = old.replace(r#""In progress""#, last);
    let change = json!([{ "file": of.project.path(TICKET), "old": old, "new": new }]);
    let alone = Regex::new(r"[^\r]\n").unwrap();
    let ticket = &of.before[TICKET];
    for text in [ticket.clone(), ticket.replace('\n', "\r\n")] {
        of.project.write(TICKET, text);
        assert_has(&of.edit(change.clone()), "^Written: ");
        let after = of.project.read(TICKET);
        assert_has(
            &after,
            r#"\n            "Open"\r?\n(?:\r?\n)?        InProgress ->\r?\n            "Under way"\r?\n\r?\n        -- the last one\r?\n"#,
        );
        // The lines all end in the same way
        assert_eq!(after.contains("\r\n"), !alone.is_match(&after), "{after:?}");
        of.assert_builds();
    }
}

#[test]
fn a_declaration_is_written_as_given_and_who_leaves_its_type_out_hears_of_it() {
    let of = Asking::new();
    let file = of.project.path(TICKET);
    let written = of.edit(json!([
        { "file": file, "source": "label _ =\n    \"?\"" },
        { "file": file, "source": "isLive _ =\n    True" },
    ]));
    assert_has(
        &written,
        r"^Written: (?s:.*)\nNow without a type annotation, as given: isLive, label$",
    );
    assert_holds(
        &of.project.read(TICKET),
        "{-| What a status is called\n-}\nlabel _ =\n    \"?\"\n",
    );
    // A type alone is one for the code that is there
    let typed = of.edit(json!([{ "file": file, "source": "label : Status -> String" }]));
    assert_lacks(&typed, "annotation");
    assert_holds(
        &of.project.read(TICKET),
        "-}\nlabel : Status -> String\nlabel _ =\n    \"?\"\n",
    );
}

#[test]
fn new_code_that_other_modules_of_the_draft_name_is_exposed() {
    let of = Asking::new();
    let level = r#"type Level
    = High
    | Low


level : Ticket -> Level
level ticket =
    if isLive ticket then
        High

    else
        lowest


lowest : Level
lowest =
    Low"#;
    let hidden = r"div [ Attr.hidden (List.all (\ticket -> Ticket.level ticket == Ticket.High) tickets) ] [ column Open tickets";
    let edits = json!([
        { "file": of.project.path(TICKET), "source": level },
        {
            "file": of.project.path(TICKETS),
            "old": "div [] [ column Open tickets",
            "new": hidden,
        },
    ]);
    let written = of.change("elm_change", json!({ "edits": edits }));
    assert_has(
        &written,
        r"(?m)^Written: (?s:.*)\nNew in src/Ticket\.elm: Level, level, lowest\nExposed in src/Ticket\.elm: Level\(\.\.\), level$",
    );
    assert_has(
        &of.project.read(TICKET),
        r"^module Ticket exposing \(Level\(\.\.\), Status\(\.\.\), Ticket, all, fromString, isClosed, isLive, label, level\)\n",
    );
    of.assert_builds();
}

#[test]
fn of_a_long_file_only_the_declarations_that_change_are_formatted() {
    let of = Asking::new();
    let lines = each(12_000, "\n", |n| format!("    , \"word number {n}\""));
    // The one below is not as elm-format has it, and stays so
    let words = format!(
        r#"

words : List String
words =
    [ ""
{lines}
    ]


odd : Int
odd = 1
"#
    );
    of.append(TICKET, &words);
    let source = r#"label : Status -> String
label status = if status == Open then
        fromInt 1
  else
        """#;
    let imports = ["String exposing (fromInt)", "Array"];
    let edit = json!({
        "file": of.project.path(TICKET),
        "source": source,
        "imports": imports,
    });
    let written = of.change("elm_change", json!({ "edits": [edit] }));
    assert_has(&written, r"^Written: .*\nThe project compiles with it.*$");
    let text = of.project.read(TICKET);
    let head = text.strip_suffix(words.as_str());
    let head = head.expect("what stands below stays as it was");
    assert_has(
        head,
        r"^module .*\n\nimport Array\nimport String exposing \(fromInt\)\n\n\ntype Status\n",
    );
    assert_holds(
        head,
        r#"
label : Status -> String
label status =
    if status == Open then
        fromInt 1

    else
        ""


all : List Status
"#,
    );
    of.assert_builds();
}

#[test]
fn the_blanks_of_a_migration_become_questions_and_a_deployed_version_stays() {
    let of = Asking::new();
    let model = |fields: &str| format!("\ntype alias Model =\n    {{ {fields} }}\n");
    let deployed = of.add_module("Evergreen.V1.Types", &model("count : Int"));
    let current = model("count : Int, name : String");
    of.add_module("Evergreen.V2.Types", &current);
    let code = |name: &str| {
        format!(
            r#"import Evergreen.V1.Types
import Evergreen.V2.Types


model : Evergreen.V1.Types.Model -> Evergreen.V2.Types.Model
model old =
    {{ count = old.count, name = {name} }}
"#
        )
    };
    let migration = of.add_module("Evergreen.Migrate.V2", &code("Unimplemented"));

    let asked = of.edit(json!([{ "file": migration }]));
    assert_has(
        &asked,
        r"\[1\] model : Evergreen\.V1\.Types\.Model -> Evergreen\.V2\.Types\.Model, does not compile with this change\nNAMING ERROR: (?s:.*)Unimplemented",
    );
    let none = json!({ "old": "Unimplemented", "new": r#""none""# });
    assert_has(
        &of.answer(json!({ "1": none })),
        r"^Written: change src/Evergreen/Migrate/V2\.elm, in 1 file\(s\)",
    );
    assert_eq!(
        of.project.read("src/Evergreen/Migrate/V2.elm"),
        format!(
            "module Evergreen.Migrate.V2 exposing (..)\n\n{}",
            code(r#""none""#)
        )
    );
    assert_eq!(
        of.edit(json!([{ "file": migration }])),
        "It compiles as it is. No file was changed."
    );

    let float = json!([{ "file": deployed, "old": "Int", "new": "Float" }]);
    let refusal = of.client.call("elm_change", json!({ "edits": float }));
    assert_holds(
        &refusal.text,
        "V1/Types.elm, which belongs to a deployed version, so no file was changed",
    );
}

#[test]
fn the_debug_todos_that_a_project_has_are_no_questions_where_a_change_moves_them() {
    let of = Asking::new();
    let shop = of.add_module(
        "Shop",
        r#"
give : Int -> String -> String
give count name =
    name ++ String.fromInt count


given : String
given =
    give 1 (Debug.todo "the name, see 12")
"#,
    );
    let turned = json!({ "file": shop, "name": "give", "arguments": [2, 1] });
    assert_has(&of.call("elm_change_arguments", turned), "^Written: ");
    let own = r#"give (Debug.todo "the name, see 12") 1"#;
    assert_holds(&of.project.read("src/Shop.elm"), own);

    // Nor is one that only reads like it
    let help = r#"{-| Write `Debug.todo "later"` for what is to come
-}
help : String
help =
    -- or Debug.todo "never"
    """Write Debug.todo "later" for it""""#;
    let written = of.edit(json!([{ "file": shop, "source": help }]));
    assert_has(&written, "^Written: ");
    assert_holds(&of.project.read("src/Shop.elm"), help);

    // One more of the same is one
    let twice = format!("given : String\ngiven =\n    {own} ++ {own}");
    let asked = of.edit(json!([{ "file": shop, "source": twice }]));
    assert_has(&asked, r": 1 question\(s\)|its 1 question\(s\)");
    assert_has(&of.answer(json!({ "1": r#""Shop""# })), "^Written: ");
    let after = of.project.read("src/Shop.elm");
    assert_eq!(after.matches("see 12").count(), 1, "{after}");
    of.assert_builds();
}

#[test]
fn edits_beside_a_tool_that_has_nothing_to_do_are_made_all_the_same() {
    let of = Asking::new();
    let give =
        "\ngive : Int -> String -> Bool\ngive amount name =\n    amount > String.length name\n";
    let as_they_are =
        json!({ "file": of.add_module("Share", give), "name": "give", "arguments": [1, 2] });
    let nothing = "There is nothing left to do for this: change the arguments of give";
    assert_eq!(
        of.call("elm_change_arguments", as_they_are.clone()),
        format!("{nothing}. No file was changed.")
    );
    let ticket = of.project.path(TICKET);
    let one = json!([{ "file": ticket, "source": "one : Int\none =\n    1" }]);
    let with_one = with(as_they_are, json!({ "edits": one }));
    let written = of.call("elm_change_arguments", with_one);
    assert_has(
        &written,
        r"^Written: change src/Ticket\.elm, in 1 file\(s\): src/Ticket\.elm\.\n",
    );
    assert_holds(&written, &format!("\n{nothing}"));
    assert_lacks(&written, r"use\(s\)");
    assert_holds(&of.project.read(TICKET), "\none =\n    1\n");
}

#[test]
fn a_file_that_another_path_leads_to_as_well_is_one() {
    let of = Asking::new();
    symlink("src", of.project.path("linked")).unwrap();
    let [ticket, tickets] = ["Ticket", "Page/Tickets"].map(|name| {
        let path = format!("linked/{name}.elm");
        of.project.path(&path)
    });
    let declares = |name: &str| format!("{name} : Int\n{name} =\n    1");
    let both = of.edit(json!([
        { "file": ticket, "source": declares("one") },
        { "file": of.project.path(TICKET), "source": declares("two") },
    ]));
    assert_has(&both, r"^Written: .*, in 1 file\(s\): src/Ticket\.elm\.\n");
    let after = of.project.read(TICKET);
    for name in ["one", "two"] {
        assert_holds(&after, &format!("\n{}\n", declares(name)));
    }
    let moved = json!({ "file": ticket, "name": "two", "target": tickets });
    assert_has(
        &of.call("elm_move_function", moved),
        r"^Written: .*, in 2 file\(s\): src/Page/Tickets\.elm, src/Ticket\.elm\.\n",
    );
    assert_holds(&of.project.read(TICKETS), &declares("two"));
    assert_lacks(&of.project.read(TICKET), "two");
    of.assert_builds();
}

#[test]
fn an_empty_file_becomes_a_module_like_one_that_is_not_there() {
    let of = Asking::new();
    for (name, empty) in [("Empty", ""), ("Blank", "\n  \n")] {
        let path = format!("src/{name}.elm");
        of.project.write(&path, empty);
        let edit = json!([{ "file": of.project.path(&path), "source": "one : Int\none =\n    1" }]);
        assert_has(&of.edit(edit), "^Written: ");
        assert_eq!(
            of.project.read(&path),
            format!("module {name} exposing (one)\n\n\none : Int\none =\n    1\n")
        );
    }
    of.assert_builds();
}

#[test]
fn a_file_is_formatted_renamed_and_moved_at_once_inside_a_project_and_outside() {
    let (of, outside) = (Asking::new(), Dir::new());
    outside.write("Alone.elm", "module Alone exposing (..)\nx=1\n");
    let does = |tool: &str, arguments| of.client.call(tool, arguments).done();
    does(
        "elm_format",
        json!({ "file_path": outside.path("Alone.elm") }),
    );
    assert_eq!(
        outside.read("Alone.elm"),
        "module Alone exposing (..)\n\n\nx =\n    1\n"
    );
    does(
        "elm_rename_file",
        json!({ "file_path": of.project.path(TICKET), "new_name": "Card.elm" }),
    );
    let (card, moved) = ("src/Card.elm", "src/Data/Card.elm");
    does(
        "elm_move_file",
        json!({ "file_path": of.project.path(card), "target_path": of.project.path(moved) }),
    );
    assert_has(&of.project.read(moved), r"^module Data\.Card exposing ");
    of.assert_builds();
}

#[test]
fn a_function_moves_to_a_module_that_is_made_for_it() {
    let of = Asking::new();
    let label = "src/Ticket/Label.elm";
    let target = of.project.path(label);
    let there = json!({ "name": "label", "target": target });
    let moved = of.change("elm_move_function", there);
    assert_has(
        &moved,
        r"^Written: move label to Label\.elm, in 3 file\(s\)",
    );

    let after = of.project.sources();
    let made = r#"module Ticket.Label exposing (label)

import Ticket exposing (Status(..))


{-| What a status is called
-}
label : Status -> String
"#;
    assert!(after[label].starts_with(made), "{}", after[label]);
    assert_holds(&after[label], "\n        InProgress ->\n");
    assert_lacks(&after[TICKET], "label");
    assert_has(&after[TICKETS], r"(?m)^import Ticket\.Label$");
    assert_holds(&after[TICKETS], "text (Ticket.Label.label ticket.status)");
    of.assert_builds();
    assert!(!of.before.contains_key(label));

    // The way back leaves nothing in that module, which no module can be
    let ticket = of.project.path(TICKET);
    let back = json!({ "file": target, "name": "label", "target": ticket });
    let back = of.change("elm_move_function", back);
    assert_has(
        &back,
        r"^Written: move label to Ticket\.elm, in 2 file\(s\): src/Page/Tickets\.elm, src/Ticket\.elm\.\n",
    );
    assert_holds(
        &back,
        &format!("Left {target} as it was, since a module cannot be empty. Nothing of it is used any more, so delete it"),
    );
    of.assert_builds();
}
