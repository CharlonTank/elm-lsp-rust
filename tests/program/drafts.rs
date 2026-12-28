//! The server that asks before it writes: a refactoring goes into a draft, its open questions
//! come back to the agent, and the files are written once the answers are in and the project
//! compiles

mod answers;
mod changes;
mod compiling;
mod fields;
mod meanwhile;

use regex::Regex;
use serde_json::json;
use std::process::Command;

use crate::asking::{
    assert_shorter, each, number_of, number_with, Asking, BLUE, ON_HOLD, TICKET, TICKETS,
};
use crate::support::{
    assert_has, assert_holds, assert_lacks, first_on_path, install_tool, run, Dir,
};

/// The compiler itself, for a tool that stands in front of it
fn elm() -> String {
    let found = run(Command::new("sh").args(["-c", "command -v elm"]));
    found.stdout.trim_end().to_string()
}

/// A project whose server has a script in the place of the compiler
fn with_compiler(bin: &Dir, script: &str) -> Asking {
    install_tool(bin.root(), "elm", script);
    Asking::started(|command| {
        command.env("PATH", first_on_path(bin.root()));
    })
}

/// A project where a script runs before each build
fn building_after(bin: &Dir, script: &str) -> Asking {
    let build = format!("[ \"$1\" != make ] || {{ {script}; }}");
    with_compiler(bin, &format!("{build}\nexec '{}' \"$@\"", elm()))
}

#[test]
fn a_variant_is_written_once_every_place_that_it_touches_is_decided() {
    let of = Asking::new();
    let asked = of.add_variant("OnHold", json!({ "args": "String" }));
    assert_has(
        &asked,
        r"^Draft d-[0-9a-f]{6}: add variant OnHold to Status\. No file is changed until its \d+ question\(s\) are answered",
    );
    let label = number_of(&asked, "label");
    assert_holds(
        &asked,
        &format!(
            "\n[{label}] label\n{{-| What a status is called\n-}}\nlabel : Status -> String\nlabel status =\n    case status of\n"
        ),
    );
    assert_holds(
        &asked,
        &format!("\n        OnHold _ ->\n            Debug.todo \"?{label}\"\n"),
    );
    let is_closed = number_with(&asked, "^isClosed, `_` takes it$");
    assert_holds(
        &asked,
        &format!(
            "\nisClosed : Status -> Bool\nisClosed status =\n    case status of\n        Closed ->\n            True\n\n        «{is_closed}» _ ->\n            False\n"
        ),
    );
    let is_live = number_with(
        &asked,
        "^isLive, compares with Open, InProgress: False for OnHold$",
    );
    assert_holds(
        &asked,
        &format!("«{is_live}: ticket.status == Open || ticket.status == InProgress»\n"),
    );
    let all = number_with(&asked, "^all, lists Open, InProgress, Closed$");
    assert_holds(&asked, &format!("«{all}: [ Open, InProgress, Closed ]»\n"));
    of.assert_unchanged();

    let is_on_hold = "isOnHold : Status -> Bool\nisOnHold status =\n    case status of\n        OnHold _ ->\n            True\n\n        _ ->\n            False";
    let is_live_now =
        "ticket.status == Open || ticket.status == InProgress || isOnHold ticket.status";
    let written = of.say(json!({
        "answers": {
            label: "OnHold reason -> \"On hold: \" ++ reason",
            number_of(&asked, "badge"): BLUE,
            is_live: is_live_now,
            is_closed: "keep",
            all: "keep",
            number_of(&asked, "fromString"): "keep",
            number_with(&asked, "^compares with Open:"): "keep",
            number_of(&asked, "view"): "keep",
        },
        "edits": [{ "file": TICKET, "source": is_on_hold }],
    }));
    assert_has(
        &written,
        r"^Written: add variant OnHold to Status, in 2 file\(s\): src/Page/Tickets\.elm, src/Ticket\.elm\.\nThe project compiles with it",
    );
    let after = of.project.sources();
    assert_holds(&after[TICKET], "    | Closed\n    | OnHold String\n");
    assert_holds(
        &after[TICKET],
        "        OnHold reason ->\n            \"On hold: \" ++ reason\n",
    );
    assert_holds(
        &after[TICKETS],
        "                ( OnHold _, _ ) ->\n                    ( \"blue\", False )\n",
    );
    for text in after.values() {
        assert_lacks(text, r"Debug\.todo");
    }
    of.assert_builds();
}

/// A module with branches for some statuses and for all others, and a list of some
const REPORT: &str = r#"module Page.Report exposing (cost, links, since)

import Html exposing (Html, text)
import Ticket exposing (Status(..))


cost : Status -> Int -> Int
cost status days =
    case ( status, days ) of
        ( Closed, _ ) ->
            0

        ( _, 0 ) ->
            1

        ( Open, _ ) ->
            days

        _ ->
            2 * days


links : List (Html msg)
links =
    [ link Open "first", link Open "second", link Closed "last" ]


link : Status -> String -> Html msg
link status name =
    text (Ticket.label status ++ name)


since : Status -> Maybe Int -> String
since status days =
    case ( status, days ) of
        ( _, Nothing ) ->
            ""

        ( Open, Just _ ) ->
            "open"

        ( InProgress, Just _ ) ->
            "started"

        ( Closed, Just _ ) ->
            "closed"
"#;

#[test]
fn the_branches_that_take_a_new_variant_are_asked_about_together() {
    let of = Asking::new();
    let report = "src/Page/Report.elm";
    of.project.write(report, REPORT);
    let asked = of.add_variant("OnHold", json!({}));

    let cost = number_with(&asked, r"^cost, `\( _, 0 \)` and `_` take it$");
    let shown = format!(
        r#"
[{cost}] cost, `( _, 0 )` and `_` take it
cost : Status -> Int -> Int
cost status days =
    case ( status, days ) of
        ( Closed, _ ) ->
            0

        «{cost}» ( _, 0 ) ->
            1

        ( Open, _ ) ->
            days

        _ ->
            2 * days
"#
    );
    assert_holds(&asked, &shown);
    let nothing = number_with(&asked, r"^`\( _, Nothing \)` takes some of it$");
    assert_has(
        &asked,
        &format!(
            r"\n\[\d+\] since\n\[{nothing}\] `\( _, Nothing \)` takes some of it\nsince : [^«]*\n        «{nothing}» \( _, Nothing \) ->\n"
        ),
    );
    // A list about something else is a note
    assert_holds(
        &asked,
        "\nLists that name a few of the variants, which no question is about: src/Page/Report.elm (links)\n",
    );

    let written = of.answer(json!({
        cost: "3 * days",
        number_of(&asked, "since"): r#""on hold""#,
        number_of(&asked, "label"): ON_HOLD,
        number_of(&asked, "badge"): BLUE,
        "1-20": "keep",
    }));
    assert_has(&written, "^Written: ");
    let text = of.project.read(report);
    assert_holds(
        &text,
        r#"
            0

        ( OnHold, _ ) ->
            3 * days

        ( _, 0 ) ->
"#,
    );
    assert_holds(
        &text,
        "\n        ( OnHold, _ ) ->\n            \"on hold\"\n",
    );
    of.assert_builds();
}

#[test]
fn a_declaration_that_is_too_long_to_show_has_the_code_around_each_question() {
    let of = Asking::new();
    let long = each(1_000, "\n", |n| format!("            , {}", 10_000 + n));
    let code = format!(
        r#"

sizes : Ticket -> List Int
sizes ticket =
    case ticket.status of
        Open ->
            []

        Closed ->
            [ 1
{long}
            ]

        _ ->
            if ticket.status == InProgress then
                [ 2 ]

            else
                []


ordered : String -> Maybe Status
ordered text =
    case text of
        "a" ->
            Just Open

        "b" ->
            Just InProgress

        "c" ->
            Just Closed

        _ ->
            [ 1
{long}
{long}
            ]
                |> List.head
                |> Maybe.andThen (\_ -> Nothing)
"#
    );
    of.append(TICKET, &code);
    let asked = of.add_variant("OnHold", json!({}));

    // Some of the numbers can stand above what is left out of them, and some below
    let number = Regex::new(r"(?m)^            , \d+\n").unwrap();
    let takes = number_with(&asked, "^sizes, `_` takes it$");
    let compares = r#"^compares with InProgress: False for OnHold \("add"\)$"#;
    let compares = number_with(&asked, compares);
    let shown = format!(
        r#"
[{takes}] sizes, `_` takes it
[{compares}] compares with InProgress: False for OnHold ("add")
sizes ticket =
    case ticket.status of
        Open ->
            []

        Closed ->
            [ 1
            …
            ]

        «{takes}» _ ->
            if «{compares}: ticket.status == InProgress» then
                [ 2 ]

            else
                []
"#
    );
    assert_holds(&number.replace_all(&asked, ""), &shown);
    assert_holds(&asked, r#""more": [3] shows a whole declaration"#);

    // One that names the variants here and there has the lines that do
    assert_has(
        &asked,
        r#"\n\[\d+\] ordered, names every other variant\nordered : (?s:.*?)
        "a" ->
            Just Open

        "b" ->
            Just InProgress

        "c" ->
            Just Closed
(?s:.*?)
            …
"#,
    );
    assert_shorter(&asked, 10_000);

    let (sizes, ordered) = (number_of(&asked, "sizes"), number_of(&asked, "ordered"));
    let more = of.more(json!([sizes]));
    assert_has(
        &more,
        r"^src/Ticket\.elm\n\[\d+\] sizes, `_` takes it\nsizes : Ticket -> List Int\n(?s:.*)\n            , 10999\n            \]\n",
    );

    // One that is too long for an answer has what is around the question
    let part = of.more(json!([ordered]));
    assert_has(
        &part,
        r"^src/Ticket\.elm\n\[\d+\] ordered, names every other variant\nordered : String -> Maybe Status\n(?s:.*)\n            , \d+\n            …$",
    );
    assert_shorter(&part, 36_000);

    // Several share the room, so that none has to be asked for again, and a short one is
    // there in full
    let three = of.more(json!([sizes, ordered, number_of(&asked, "badge")]));
    assert_has(
        &three,
        r"(?s)^src/Ticket\.elm\n\[\d+\] sizes, `_` takes it\nsizes ticket =\n.*\n            …\n.*\n        «\d+» _ ->\n.*\n\n\[\d+\] ordered, names every other variant\nordered : String -> Maybe Status\n.*\n            …\n\nsrc/Page/Tickets\.elm\n\[\d+\] badge\nbadge : ",
    );
    assert_lacks(&three, "ask for these again");
    assert_shorter(&three, 37_000);
}

#[test]
fn a_comparison_and_a_list_take_a_new_variant_beside_the_others() {
    let of = Asking::new();
    let asked = of.add_variant("OnHold", json!({}));
    let is_live = r#"^isLive, compares with Open, InProgress: False for OnHold \("add"\)$"#;
    let is_live = number_with(&asked, is_live);
    let all = number_with(&asked, r#"^all, lists .* \("add"\)$"#);
    let written = of.answer(json!({
        number_of(&asked, "label"): ON_HOLD,
        number_of(&asked, "badge"): BLUE,
        format!("{is_live},{all}"): "add",
        "1-20": "keep",
    }));
    assert_has(&written, "^Written: ");
    let text = of.project.read(TICKET);
    assert_holds(&text, "\n    [ Open, InProgress, Closed, OnHold ]\n");
    assert_holds(
        &text,
        "\n    ticket.status == Open || ticket.status == InProgress || ticket.status == OnHold\n",
    );
    of.assert_builds();
}
