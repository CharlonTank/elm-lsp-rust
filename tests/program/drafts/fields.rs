//! The fields of a type and the arguments of a function or a variant, which change in every
//! place that gives or reads them

use regex::Regex;
use serde_json::{json, Value};

use crate::asking::{number_of, number_with, Asking, TICKET, TICKETS};
use crate::support::{assert_has, assert_holds};

#[test]
fn a_new_field_goes_into_every_record_with_one_value_or_one_for_each() {
    let of = Asking::new();
    let note = json!({
        "type": "Ticket",
        "name": "note",
        "field_type": "Maybe String",
        "value": "Nothing",
    });
    let written = of.change("elm_add_field", note);
    assert_has(
        &written,
        r"^Written: add field note to Ticket, in 2 file\(s\): src/Main\.elm, src/Ticket\.elm\.\n",
    );
    assert_holds(&written, "1 record(s) get note = Nothing");
    let main = || of.project.read("src/Main.elm");
    assert_holds(
        &main(),
        r#"{ title = "One", status = Ticket.Open, note = Nothing }"#,
    );
    assert_holds(
        &of.project.read(TICKET),
        "{ title : String, status : Status, note : Maybe String }",
    );

    let place = json!({ "type": "Ticket", "name": "place", "field_type": "Int" });
    let asked = of.change("elm_add_field", place);
    assert_has(
        &asked,
        r#"\[1\] main\nmain : Html\.Html msg\n(?s:.*)place = Debug\.todo "\?1""#,
    );
    assert_has(&of.answer(json!({ "1": "3" })), "^Written: ");
    assert_holds(&main(), "note = Nothing, place = 3 }");
    assert_ne!(of.project.sources(), of.before);
    of.assert_builds();
}

#[test]
fn several_fields_go_into_a_type_at_once_each_with_the_code_of_its_declaration() {
    let of = Asking::new();
    let words = |name: &str, yes: &str| {
        format!("\n\n{name} : Words\n{name} =\n    {{ yes = \"{yes}\"\n    }}\n")
    };
    let words =
        [("english", "Yes"), ("french", "Oui"), ("thai", "ใช่")].map(|(name, yes)| words(name, yes));
    let kind = "\ntype alias Words =\n    { yes : String\n    }\n";
    let file = of.add_module("Words", &format!("{kind}{}", words.concat()));
    let values = json!({
        "english": "\\days ->\n    String.fromInt days ++ \" days late\"",
        "Words.french": r#"\days -> "En retard de " ++ String.fromInt days"#,
        "_": r#"\_ -> "?""#,
    });
    let late = |values: &Value| json!({ "name": "late", "type": "Int -> String", "value": values });
    let add = |fields: Value| json!({ "file": file, "type": "Words", "fields": fields });

    let mut unknown = values.clone();
    unknown["german"] = json!(r#"\_ -> """#);
    let refusal = of
        .client
        .call("elm_add_field", add(json!([late(&unknown)])));
    assert_has(
        &refusal.refused(),
        r"^Cannot add field 'late' to 'Words': no record of Words was found in german, which has a value for late\. They are in: Words\.english, Words\.french, Words\.thai",
    );

    let no = json!({ "english": r#""No""#, "french": r#""Non""# });
    let no = json!({ "name": "no", "type": "String", "value": no });
    let asked = of.change("elm_add_field", add(json!([late(&values), no])));
    assert_has(
        &asked,
        r"^Draft \S+: add field late, no to Words\. No file is changed until its 1 question\(s\) ",
    );
    assert_has(
        &asked,
        r"(?s)\n3 record\(s\) get late, no\n.*\[1\] thai\n.*no = Debug\.todo",
    );
    assert_has(&of.answer(json!({ "1": r#""ไม่""# })), "^Written: ");
    let after = of.project.read("src/Words.elm");
    assert_holds(
        &after,
        "    { yes : String\n    , late : Int -> String\n    , no : String\n    }\n",
    );
    assert_holds(
        &after,
        r#"    { yes = "Yes"
    , late =
        \days ->
            String.fromInt days ++ " days late"
    , no = "No"
    }
"#,
    );
    assert_holds(
        &after,
        r#"    { yes = "ใช่"
    , late = \_ -> "?"
    , no = "ไม่"
    }
"#,
    );
    of.assert_builds();
}

#[test]
fn a_question_about_a_new_field_shows_the_one_that_is_called_most_like_it() {
    let of = Asking::new();
    // Long enough for the questions to show a part of each record
    let names = "title body close ticketTitle ticketStatusOpen ticketStatusDone";
    let mut names: Vec<String> = names.split(' ').map(str::to_string).collect();
    names.extend((0..200).map(|n| format!("word{n}")));
    let braces = |fields: Vec<String>| format!("    {{ {}\n    }}\n", fields.join("\n    , "));
    let fields = names.iter().map(|name| format!("{name} : String"));
    let kind = format!("\ntype alias Words =\n{}", braces(fields.collect()));
    let field = |language: &str, name: &str| match (language, name) {
        ("german", "ticketStatusDone") => {
            format!("{name} =\n        \"Das Ticket ist \"\n            ++ \"erledigt\"")
        }
        ("german", _) => {
            format!(r#"{name} = "{name} auf Deutsch, für die Leute, die ein Ticket lesen""#)
        }
        _ => format!(
            r#"{name} = "The {name} of a ticket, in the words of someone who reads English""#
        ),
    };
    let languages = ["english", "german"];
    let records = languages.map(|language| {
        let fields = names.iter().map(|name| field(language, name));
        let fields = braces(fields.collect());
        format!("\n\n{language} : Words\n{language} =\n{fields}")
    });
    let file = of.add_module("Words", &(kind + &records.concat()));

    let add = |name: &str| {
        let fields = json!([{ "name": name, "type": "String" }]);
        let field = json!({ "file": file, "type": "Words", "fields": fields });
        of.change("elm_add_field", field)
    };
    let asked = add("ticketStatusPaused");
    for language in languages {
        let field = |name: &str| field(language, name);
        let (title, body, close) = (field("title"), field("body"), field("close"));
        let (open, done) = (field("ticketStatusOpen"), field("ticketStatusDone"));
        let shown = format!(
            "
{language} =
    {{ {title}
    , {body}
    , {close}
    …
    , {open}
    , {done}
    …
"
        );
        assert_holds(&asked, &shown);
    }
    // Where none is called like it the first fields say which record it is
    assert_has(
        &add("archive"),
        r"\nenglish =\n    \{ title = .*\n    , body = .*\n    , close = .*\n    …\n    , word\d+ = ",
    );
}

#[test]
fn a_field_of_another_type_asks_about_what_gives_it_and_what_reads_it() {
    let of = Asking::new();
    of.append(
        TICKET,
        r#"

isUntitled : Ticket -> Bool
isUntitled ticket =
    ticket.title == "" && isLive ticket
"#,
    );
    let before = of.project.sources();
    let titles = json!({
        "type": "Ticket",
        "name": "title",
        "new_name": "titles",
        "field_type": "List String",
        "values": { r#""One""#: r#"[ "One" ]"# },
    });
    let asked = of.change("elm_change_field", titles);
    assert_holds(&asked, "1 value(s) of titles replaced as values says");
    // The code that each question is about, in the marks that carry its number
    let reads = |name: &str, code: &str| {
        let title = format!("{name}, reads titles, which is List String now");
        let number = number_with(&asked, &format!("^{title}$"));
        let code = regex::escape(&code.replace('«', &format!("«{number}: ")));
        assert_has(&asked, &format!(r"\[{number}\] {title}\n[^«]*{code}"));
        number
    };
    let column = reads("column", "text «ticket.titles»");
    let badge = reads("badge", "case ( ticket.status, «ticket.titles» ) of");
    let is_untitled = "\n    «ticket.titles == \"\"» && isLive ticket\n";
    let is_untitled = reads("isUntitled", is_untitled);
    assert_eq!(of.project.sources(), before);

    // The patterns of the case are those of a String, which the compiler finds
    let wrong = of.answer(json!({ "1-3": "keep" }));
    assert_holds(&wrong, "does not compile with this change\nTYPE MISMATCH");
    let written = of.answer(json!({
        // Code gets the brackets that it needs in its place
        column: r#"String.join " " ticket.titles"#,
        is_untitled: r#"List.isEmpty ticket.titles || ticket.titles == [ "" ]"#,
        // New code for more than the question is about
        badge: {
            "old": "( ticket.status, ticket.titles )",
            "code": r#"( ticket.status, String.join " " ticket.titles )"#,
        },
    }));
    assert_has(
        &written,
        r"^Written: change field title of Ticket, in 3 file\(s\)",
    );
    let after = of.project.sources();
    assert_holds(
        &after["src/Main.elm"],
        r#"{ titles = [ "One" ], status = Ticket.Open }"#,
    );
    assert_holds(
        &after[TICKET],
        "    (List.isEmpty ticket.titles || ticket.titles == [ \"\" ]) && isLive ticket\n",
    );
    assert_holds(&after[TICKETS], r#"text (String.join " " ticket.titles)"#);
    of.assert_builds();
}

#[test]
fn a_field_goes_into_a_type_of_its_own_by_one_template_for_values_and_one_for_reads() {
    let of = Asking::new();
    let ticket = of.project.path(TICKET);
    let title = r#"type Title
    = Title String



toText : Title -> String
toText (Title text) =
    text"#;
    let edit = json!([{ "file": ticket, "source": title, "expose": ["Title(..)", "toText"] }]);
    assert_has(&of.edit(edit), "^Written: ");

    // The module that declares the type is not named in itself, and the others import it
    // where they have to
    let title = json!({
        "type": "Ticket",
        "name": "title",
        "field_type": "Title",
        "values": { "_": "Ticket.Title _" },
        "reads": { "_": "Ticket.toText _" },
    });
    let written = of.change("elm_change_field", title);
    assert_has(
        &written,
        r"^Written: change field title of Ticket, in 3 file\(s\)",
    );
    assert_holds(&written, "1 value(s) of title replaced as values says");
    assert_holds(&written, "2 read(s) of title replaced as reads says");
    let after = of.project.sources();
    assert_holds(&after[TICKET], "{ title : Title, status : Status }");
    assert_holds(
        &after["src/Main.elm"],
        r#"{ title = Ticket.Title "One", status = Ticket.Open }"#,
    );
    let tickets = &after[TICKETS];
    assert_holds(tickets, "(Ticket.toText ticket.title)");
    assert_holds(
        tickets,
        "case ( ticket.status, Ticket.toText ticket.title ) of",
    );
    assert_ne!(after, of.before);
    of.assert_builds();

    let untitled = r#"untitled : Ticket
untitled =
    { title = Ticket.Title "", status = Ticket.Open }"#;
    let edits = json!([{ "file": ticket, "source": untitled }]);
    let emptied = of.change("elm_change", json!({ "edits": edits }));
    assert_has(&emptied, "^Written: ");
    assert_holds(
        &of.project.read(TICKET),
        r#"{ title = Title "", status = Open }"#,
    );
}

#[test]
fn the_code_that_a_change_needs_comes_with_it() {
    let of = Asking::new();
    let reason = "type Reason\n    = Asked\n    | Late";
    let title = json!({
        "type": "Ticket",
        "name": "title",
        "new_name": "reason",
        "field_type": "Reason",
        "values": { r#""One""#: "Ticket.Asked" },
        "reads": { "_": "Debug.toString _" },
        "edits": [{ "file": TICKET, "source": reason, "expose": ["Reason(..)"] }],
    });
    let written = of.change("elm_change_field", title);
    assert_has(
        &written,
        r"^Written: change field title of Ticket, in 3 file\(s\)",
    );
    assert_has(
        &of.project.read(TICKET),
        r"^module Ticket exposing \(Reason\(\.\.\), ",
    );
    of.assert_builds();

    // It can come later too, and "keep" leaves an error to it
    let place = json!([{ "name": "place", "type": "Place" }, 1]);
    let label = json!({ "name": "label", "arguments": place });
    let asked = of.change("elm_change_arguments", label);
    assert_has(&asked, r"1 question\(s\)(?s:.*)\n\[1\] badge\n");
    let missing = of.answer(json!({ "1": "Ticket.Here" }));
    assert_holds(
        &missing,
        "\n[2] label : Place -> Status -> String, does not compile with this change\nNAMING ERROR: ",
    );
    assert_holds(
        &of.answer(json!({ "2": "keep" })),
        "\nNot taken:\n[2] it needs code, and cannot be kept\n",
    );
    let place = "type Place\n    = Here";
    let done = of.say(json!({
        "answers": { "2": "keep" },
        "edits": [{ "file": TICKET, "source": place, "expose": ["Place(..)"] }],
    }));
    assert_has(
        &done,
        r"^Written: change the arguments of label, in 2 file\(s\)",
    );
    of.assert_builds();
}

#[test]
fn a_function_takes_its_arguments_in_another_order_and_one_more_in_every_call() {
    let of = Asking::new();
    let column = json!({
        "file": of.project.path(TICKETS),
        "name": "column",
        "arguments": ["tickets", 1],
    });
    let written = of.change("elm_change_arguments", column);
    assert_has(
        &written,
        r"^Written: change the arguments of column, in 1 file\(s\): src/Page/Tickets\.elm\.\n(?s:.*)2 use\(s\) of column changed",
    );
    let after = of.project.read(TICKETS);
    assert_holds(&after, "[ column tickets Open, column tickets Closed ]");
    assert_holds(
        &after,
        "column : List Ticket -> Status -> Html msg\ncolumn tickets status =",
    );

    let prefix = json!([{ "name": "prefix", "type": "String" }, 1]);
    let label = json!({ "name": "label", "arguments": prefix });
    let asked = of.change("elm_change_arguments", label);
    assert_has(
        &asked,
        r#"\[1\] badge\nbadge : Ticket -> Html msg\n(?s:.*)Ticket\.label \(Debug\.todo "\?1"\) ticket\.status"#,
    );
    assert_has(&of.answer(json!({ "1": r#""Is: ""# })), "^Written: ");
    assert_holds(
        &of.project.read(TICKETS),
        r#"text (Ticket.label "Is: " ticket.status)"#,
    );
    of.assert_builds();
}

#[test]
fn a_variant_takes_an_argument_of_another_type_and_a_new_one() {
    let of = Asking::new();
    of.append(
        TICKET,
        r#"

type Move
    = Hold Bool
    | Drop


describe : Move -> String
describe move =
    case move of
        Hold True ->
            "long"

        Hold _ ->
            "short"

        Drop ->
            "gone"


moves : List Move
moves =
    [ Hold True, Hold (1 > 2), Drop ]
"#,
    );
    let hold = json!({
        "name": "Hold",
        "arguments": [
            { "argument": 1, "type": "Status", "values": { "True": "Open" } },
            { "name": "reason", "type": "String", "value": r#""none""# },
        ],
    });
    let asked = of.change("elm_change_arguments", hold);
    let questions = Regex::new(r"(?m)^\[\d+\] ").unwrap();
    assert_eq!(questions.find_iter(&asked).count(), 2, "{asked}");
    // Its branches can use the new one
    assert_has(
        &asked,
        r#"\[1\] describe, Hold has reason : String too, which this branch passes over\. "keep", or give the whole branch\n\[2\] Hold has (?s:.*)
        «1: Hold Open _ ->
            "long"»

        «2: Hold _ _ ->
            "short"»
"#,
    );

    // The condition is no Status, which the compiler says once the branches are decided
    let long = "Hold Open reason ->\n    \"long, \" ++ reason";
    let typed = of.answer(json!({ "1": long, "2": "keep" }));
    assert_has(
        &typed,
        r"\[\d+\] moves : List Move, does not compile with this change\nTYPE MISMATCH: ",
    );
    let closed = json!({ "old": "(1 > 2)", "new": "Closed" });
    let written = of.answer(json!({ number_of(&typed, "moves"): closed }));
    assert_has(
        &written,
        r"^Written: change the arguments of Hold, in 1 file\(s\)",
    );
    let ticket = of.project.read(TICKET);
    assert_holds(&ticket, "\n    = Hold Status String\n");
    assert_holds(
        &ticket,
        r#"
        Hold Open reason ->
            "long, " ++ reason

        Hold _ _ ->
            "short"
"#,
    );
    assert_holds(
        &ticket,
        "\n    [ Hold Open \"none\", Hold Closed \"none\", Drop ]\n",
    );
    of.assert_builds();
}
