//! What an agent reads before it changes something: all that uses it, each with the code
//! around that, and the names that go with the variants of a type

use regex::Regex;
use serde_json::json;

use crate::asking::{assert_shorter, each, number_of, Asking, ON_HOLD, TICKET};
use crate::support::{assert_has, assert_holds, assert_lacks, server, Client};

/// A module with long declarations, which use a status here and there. Each comment of one
/// word stands for a dozen values of that name.
const BOARD: &str = r#"import Ticket exposing (Status(..), Ticket)


type alias Counts =
    { open : Int
    , closed : Int
    , all : Int
    }


{-| How many there are of each
-}
count : List Ticket -> Counts
count tickets =
    let
        -- early
        isDone ticket =
            ticket.status == Closed

        -- late
    in
    { open = List.length (List.filter (isDone >> not) tickets)
    , closed = List.length (List.filter isDone tickets)
    , all = List.length tickets
    }


colorOf : Bool -> Ticket -> String
colorOf isDark ticket =
    let
        -- shade
    in
    if isDark && ticket.status == InProgress then
        "yellow"

    else
        "orange"


{-| Not about a status
-}
other : Int
other =
    3
"#;

/// Add that module to a project
fn add_board(of: &Asking) {
    let values = |name: &str| {
        each(12, "\n", |n| {
            format!("        {name}{n} =\n            {n}\n")
        })
    };
    let code = BOARD.replace("        -- early\n", &(values("early") + "\n"));
    let code = code.replace("        -- late\n", &values("late"));
    let code = code.replace("        -- shade\n", &values("shade"));
    of.add_module("Board", &code);
}

#[test]
fn all_that_uses_a_type_is_shown_by_declaration_each_with_the_code_around_it() {
    let of = Asking::new();
    add_board(&of);
    let shown = of.show(json!({ "file": of.project.path(TICKET), "uses": ["Status"] }));
    let head = r#"src/Ticket.elm:4
type Status
    = Open
    | InProgress
    | Closed

Status: used in 24 place(s), in 12 declaration(s).

src/Board.elm
"#;
    assert!(shown.starts_with(head), "{shown}");

    // What a value is for, and both ways of a condition
    assert_holds(
        &shown,
        r#"
count : List Ticket -> Counts
count tickets =
    …
        isDone ticket =
            ticket.status == Closed
        …
    { open = List.length (List.filter (isDone >> not) tickets)
    , closed = List.length (List.filter isDone tickets)
    …
"#,
    );
    assert_holds(
        &shown,
        r#"
colorOf : Bool -> Ticket -> String
colorOf isDark ticket =
    …
    if isDark && ticket.status == InProgress then
        "yellow"

    else
        "orange"
"#,
    );
    // A short one is there in full, without its comment, and what uses nothing of it is not
    assert_holds(
        &shown,
        r#"
label : Status -> String
label status =
    case status of
        Open ->
            "Open"
"#,
    );
    assert_lacks(&shown, "What a status is called|other");

    // The names that nothing links to the type
    assert_has(
        &shown,
        r"\n\nNames that go with the variants of Status, though nothing links them to it:\n- open, closed: src/Board\.elm \(Counts\)$",
    );
}

#[test]
fn of_code_that_is_alike_in_several_declarations_there_is_one() {
    let of = Asking::new();
    let view = |name: &str, word: &str| {
        format!(
            r#"{name} : Ticket -> String
{name} ticket =
    if ticket.status == Closed then
        "{word}"

    else
        ""
"#
        )
    };
    let head = "import Ticket exposing (Status(..), Ticket)\n\n\n";
    let badges = [("one", "done"), ("two", "done"), ("three", "fini")];
    let badges = badges.map(|(name, word)| view(name, word)).join("\n\n");
    of.add_module("Badges", &format!("{head}{badges}"));
    of.add_module("Other", &format!("{head}{}", view("four", "done")));
    let shown = of.show(json!({ "file": of.project.path(TICKET), "uses": ["Closed"] }));
    // It says where the others are
    let one = format!(
        r#"src/Badges.elm
{}The same in src/Badges.elm (two), src/Other.elm (four)
The same but for its texts:
- src/Badges.elm (three): "fini", ""
"#,
        view("one", "done")
    );
    assert_holds(&shown, &one);
    assert_lacks(&shown, r"\n(?:two|three|four) ticket =");
}

#[test]
fn a_function_has_the_code_around_each_call_and_what_has_no_use_says_so() {
    let of = Asking::new();
    let file = of.project.path(TICKET);
    let shown = of.show(json!({ "file": file, "uses": "label" }));
    assert_has(
        &shown,
        r"^label: used in 1 place\(s\), in 1 declaration\(s\)\.\n\nsrc/Page/Tickets\.elm\nbadge : Ticket -> Html msg\nbadge ticket =\n    …\n    div \[.*\n        \[ text \(Ticket\.label ticket\.status\) \]$",
    );
    of.add_module("Alone", "alone =\n    1\n");
    assert_eq!(
        of.show(json!({ "file": file, "uses": ["Alone.alone"] })),
        "Nothing else in the project uses alone."
    );
    assert_has(
        &of.show(json!({ "file": file, "uses": ["nowhere"], "names": ["all"] })),
        r"^Ticket declares no nowhere\. It declares .*\n\nsrc/Ticket\.elm:\d+\nall : ",
    );
}

#[test]
fn a_field_is_shown_with_its_value_in_each_record_and_where_it_is_read() {
    let of = Asking::new();
    let names = |name: &str| (0..20).map(|n| format!("{name}{n}")).collect::<Vec<_>>();
    let names = [names("word"), vec!["open".to_string()], names("text")].concat();
    let fields = |of_name: &dyn Fn(&str) -> String| {
        let fields: Vec<String> = names.iter().map(|name| of_name(name)).collect();
        format!("    {{ {}\n    }}\n", fields.join("\n    , "))
    };
    let kind = fields(&|name| format!("{name} : String"));
    let record = |language: &str, open: &str| {
        let fields = fields(&|name| {
            let text = if name == "open" { open } else { name };
            format!("{name} = \"{text}\"")
        });
        format!("{language} : Words\n{language} =\n{fields}")
    };
    let code = [
        String::new(),
        format!("type alias Words =\n{kind}"),
        record("english", "Open"),
        record("french", "Ouvert"),
        record("german", "Offen"),
        "first : Words -> String\nfirst words =\n    words.open\n".to_string(),
    ];
    let file = of.add_module("Words", &code.join("\n\n"));
    assert_eq!(
        of.show(json!({ "file": file, "uses": ["Words.open"] })),
        r#"open: used in 4 place(s), in 4 declaration(s).

src/Words.elm
english : Words
english =
    …
    , open = "Open"
    …
The same but for its texts:
- src/Words.elm (french): "Ouvert"
- src/Words.elm (german): "Offen"

first : Words -> String
first words =
    words.open"#
    );
}

#[test]
fn a_long_declaration_has_what_the_work_is_about_and_all_of_it_for_who_asks_again() {
    let of = Asking::new();
    let above = r#"view : Ticket -> List String
view ticket =
    let
        words =
"#;
    let between = r#"        color =
            if ticket.status == Closed then
                "grey"

            else
                "red"

        sizes =
"#;
    let below = "    in\n    [ color, words.word, sizes.size ]";
    let record = |name: &str| {
        let texts = each(40, "\n", |n| {
            format!("            , {name}{n} = \"a text about something else, number {n}\"")
        });
        format!("            {{ {name} = \"\"\n{texts}\n            }}")
    };
    let (word, size) = (record("word"), record("size"));
    let whole = format!("{above}{word}\n\n{between}{size}\n{below}\n");
    let file = of.add_module(
        "Long",
        &format!("import Ticket exposing (Status(..), Ticket)\n\n\n{whole}"),
    );
    let starts = |shown: &str, code: &str| {
        let start = format!("src/Long.elm:6\n{code}");
        assert!(shown.starts_with(&start), "{shown}");
    };
    // Nobody has said what the work is about
    let first = of.show(json!({ "file": file, "names": "view" }));
    starts(&first, &whole);

    // The rest is named by its lines
    of.show(json!({ "uses": ["Status"] }));
    let folded = of.show(json!({ "names": "Long.view" }));
    let short = format!("{above}            … 10-51\n{between}            … 61-102\n{below}\n");
    starts(&folded, &short);
    assert_has(
        &folded,
        r#"\n\n… 10-51 stands for those lines, .*names: \["src/Long\.elm:10-51"\] shows them, and all of view when you ask again\.$"#,
    );
    assert_eq!(
        of.show(json!({ "names": "src/Long.elm:10-51" })),
        format!("src/Long.elm:10\n{word}")
    );
    starts(&of.show(json!({ "names": "Long.view" })), &whole);
    // What one agent works on is nothing to another one
    let other = Client::start(server(&["--ask"]).current_dir(of.project.root()));
    let shown = other.call("elm_show", json!({ "file": file, "names": "view" }));
    assert_eq!(shown.text, first);
}

#[test]
fn the_tests_that_use_something_are_named_and_shown_where_nothing_else_does() {
    let of = Asking::new();
    let file = of.project.path(TICKET);
    of.project.write(
        "tests/TicketTest.elm",
        r#"module TicketTest exposing (..)

import Ticket exposing (Status(..))


closed =
    ( Ticket.isClosed Closed, Closed )


never =
    Ticket.fromString "never" == Just Open
"#,
    );
    let shown = of.show(json!({ "file": file, "uses": ["Status"] }));
    assert_has(
        &shown,
        r"\nsrc/Main\.elm\n(?s:.*)\n\nTests that use it too: tests/TicketTest\.elm \(closed, never\)$",
    );
    assert_lacks(&shown, "isClosed Closed, Closed");

    let both = of.show(json!({ "file": file, "uses": ["Status", "isClosed"] }));
    assert_has(
        &both,
        r"\n\nTests that use them too: tests/TicketTest\.elm \(closed, never\)$",
    );
    assert_eq!(
        of.show(json!({ "file": file, "uses": ["fromString"] })),
        r#"fromString: used in 1 place(s), in 1 declaration(s).

tests/TicketTest.elm
never =
    Ticket.fromString "never" == Just Open"#
    );
}

#[test]
fn what_is_too_long_for_one_answer_is_named_and_the_short_declarations_are_there() {
    let of = Asking::new();
    let big = |name: &str, lines: usize, by: usize| {
        let lines = each(lines, "\n", |n| {
            let status = if n % 2 == 0 { "Closed" } else { "Open" };
            format!("    , {status} -- number {}", n * by)
        });
        format!("{name} : Ticket -> List Status\n{name} ticket =\n    [ ticket.status\n{lines}\n    ]\n")
    };
    let show = |code: String| {
        let head = "import Ticket exposing (Status(..), Ticket)\n\n\n";
        of.add_module("Big", &format!("{head}{code}"));
        of.show(json!({ "file": of.project.path(TICKET), "uses": ["Status"] }))
    };
    assert_has(
        &show(big("first", 700, 1)),
        r"\n    , Open -- number 57\n(?:    , \w+ -- number \d+\n)*    …\nand 6\d\d more place\(s\) in it\n",
    );

    let all = show(each(60, "\n\n", |n| big(&format!("big{n}"), 60, n + 1)));
    assert_shorter(&all, 42_000);
    assert_has(
        &all,
        r"\n\nToo long to show at once, so ask for those to read by their names: src/Big\.elm \((?:big\d+(?:, )?)+ and \d+ more\)$",
    );
    assert_holds(&all, "\nisLive : Ticket -> Bool\n");
}

#[test]
fn the_first_questions_come_with_the_type_and_the_names_that_go_with_its_variants() {
    let of = Asking::new();
    add_board(&of);
    let asked = of.add_variant("OnHold", json!({}));
    assert_has(
        &asked,
        r"^Draft d-[0-9a-f]{6}: add variant OnHold to Status\. .*\n\nsrc/Ticket\.elm:4\ntype Status\n    = Open\n    \| InProgress\n    \| Closed\n    \| OnHold\n\n",
    );
    // What only gives one as a value is named, so that nobody has to look for more
    assert_holds(
        &asked,
        "\n\nEvery place in the project that names a variant of Status is asked about or named here, so there is none to search for.\n\nOnly give",
    );
    assert_holds(
        &asked,
        "\nOnly give one of the variants as a value, so no question is about them: src/Main.elm (main)\n",
    );
    assert_holds(
        &asked,
        "\n\nNames that go with the other variants, though nothing links them to Status. See which of them OnHold needs too:\n- open, closed: src/Board.elm (Counts)\n\nAnswer with ",
    );
    // Once is enough
    let next = of.answer(json!({ number_of(&asked, "label"): ON_HOLD }));
    assert_lacks(&next, r"Names that go with|\| OnHold");
}

#[test]
fn no_question_is_left_for_later_because_of_the_lines_around_another_one() {
    let of = Asking::new();
    let view = |n: usize| {
        let lines = each(25, "\n", |line| {
            format!("    , {n} * {line} -- one of many lines")
        });
        format!(
            r#"view{n} : Status -> List Int
view{n} status =
    let
        label =
            case status of
                Open ->
                    {}

                InProgress ->
                    {}

                Closed ->
                    {}
    in
    [ label
{lines}
    ]
"#,
            n * 10,
            n * 10 + 1,
            n * 10 + 2
        )
    };
    let views = each(70, "\n\n", view);
    of.add_module(
        "Many",
        &format!("import Ticket exposing (Status(..))\n\n\n{views}"),
    );
    let asked = of.add_variant("OnHold", json!({}));
    assert_lacks(&asked, "shown when these are answered");
    let of_view = Regex::new(r"(?m)^\[\d+\] view\d+").unwrap();
    assert_eq!(of_view.find_iter(&asked).count(), 70);
    assert_shorter(&asked, 45_000);
}
