//! Which answers are taken, what an agent hears about the others, and what the code of an
//! answer becomes in its place

use regex::Regex;
use serde_json::{json, Value};
use std::fs;

use super::building_after;
use crate::asking::{answers_for, number_of, with, Asking, BLUE, ON_HOLD, TICKET, TICKETS};
use crate::support::{assert_has, assert_holds, assert_lacks, runs_until, wait_for, Dir};

#[test]
fn an_answer_that_does_not_compile_becomes_its_question_again() {
    let of = Asking::new();
    let asked = of.add_variant("OnHold", json!({}));
    let number = |name: &str| number_of(&asked, name);
    let (label, badge, is_closed) = (number("label"), number("badge"), number("isClosed"));
    let says = |text: &str, question: String, error: &str| {
        let again = format!("{question}, what you gave does not compile\n{error}: ");
        assert_holds(text, &again);
    };

    let wrong = json!({
        &label: "onHold",
        &badge: r#"( "blue", colour )"#,
        &is_closed: "OnHold ->\n    closed",
    });
    let again = of.answer(with(answers_for(&asked), wrong));
    assert_has(
        &again,
        r"^Draft d-[0-9a-f]{6}: 2 question\(s\) open\. No file is changed yet\.",
    );
    let of_label = format!("[{label}] label : Status -> String");
    says(&again, of_label.clone(), "NAMING ERROR");
    let of_is_closed = format!("[{is_closed}] isClosed : Status -> Bool");
    says(&again, of_is_closed, "NAMING ERROR");

    // The compiler looks at the types once it knows the names, and at the modules that
    // import one once that is right
    let types = of.answer(json!({ &label: "42", &is_closed: "keep" }));
    says(&types, of_label, "TYPE MISMATCH");
    let last = of.answer(json!({ &label: ON_HOLD }));
    let of_badge = format!("[{badge}] badge : Ticket -> Html msg");
    says(&last, of_badge, "NAMING ERROR");
    of.assert_unchanged();

    let written = of.answer(json!({ &badge: BLUE }));
    assert_has(
        &written,
        r"^Written: add variant OnHold to Status, in 2 file\(s\)",
    );
    of.assert_builds();
}

#[test]
fn answers_in_one_file_that_do_not_compile_are_open_again_together() {
    let of = Asking::new();
    let source = r#"one : Int
one =
    Debug.todo "later"


two : Status -> Int
two status =
    case status of
        Open ->
            Debug.todo "open"

        _ ->
            2"#;
    of.edit(json!([{ "file": of.project.path(TICKET), "source": source }]));
    // Each for its new code
    let again = of.answer(json!({ "1": r#""a""#, "2": r#""b""# }));
    assert_has(
        &again,
        r"\n\[1\] one : Int, what you gave does not compile\n(?s:.*)\n\[2\] two : Status -> Int, what you gave does not compile\n",
    );
    // The code of one can be a Debug.todo again
    let last = of.answer(json!({ "1": r#"1 + Debug.todo "?1""#, "2": "20" }));
    assert_has(&last, r"^Draft d-[0-9a-f]{6}: 1 question\(s\) open\.");
    assert_lacks(&last, "Not taken");
    assert_has(&of.answer(json!({ "1": "10" })), "^Written: ");
    let written = of.project.read(TICKET);
    assert_holds(&written, "\none =\n    1 + 10\n");
    assert_holds(&written, "        Open ->\n            20\n");
    of.assert_builds();
}

#[test]
fn the_answers_that_cannot_be_taken_are_named_and_the_others_are_kept() {
    let of = Asking::new();
    let asked = of.add_variant("OnHold", json!({}));
    let number = |name: &str| number_of(&asked, name);
    let (label, badge, is_closed) = (number("label"), number("badge"), number("isClosed"));

    let some = of.answer(json!({
        &label: "keep",
        &badge: { "code": BLUE },
        "99": "keep",
        "first": "keep",
        &is_closed: "OnHold ->\n    True",
    }));
    assert_holds(
        &some,
        &format!("[{label}] it needs code, and cannot be kept\n"),
    );
    assert_holds(&some, "[99] there is no such question");
    assert_holds(
        &some,
        r#""first" is neither the number of a question nor a range such as "3-7""#,
    );
    let still = format!(r"Still open from before: .*\b{label}\b");
    assert_has(&some, &still);
    let taken = format!(r"from before: .*\b(?:{badge}|{is_closed})\b");
    assert_lacks(&some, &taken);
    of.assert_unchanged();

    // The whole code comes for a question that is open still, with what the answers beside
    // it led to
    let more = of.say(json!({
        "answers": { number("isLive"): "keep" },
        "more": [&label, &badge],
    }));
    assert_has(
        &more,
        &format!(
            r"(?s)^Draft d-[0-9a-f]{{6}}: \d+ question\(s\) open\..*\n\[{label}\] label\n.*\nlabel : Status -> String\nlabel status =\n"
        ),
    );
    assert_lacks(&more, "badge");
    let code = &more[more.find(TICKET).unwrap()..];
    assert_eq!(of.more(json!(label)), code);
    assert_has(
        &of.refused(json!({ "more": "label" })),
        r#"^"label" is neither the number of a question"#,
    );

    assert_eq!(
        of.say(json!({ "answers": {}, "cancel": true })),
        "Cancelled: add variant OnHold to Status. No file was changed."
    );
    assert_has(
        &of.refused(json!({ "answers": { label: ON_HOLD } })),
        r"^There is no draft d-[0-9a-f]{6}\.",
    );
    of.assert_unchanged();
}

#[test]
fn a_call_that_is_given_up_leaves_the_draft_as_it_was() {
    let bin = Dir::new();
    let (begun, done) = (bin.root().join("begun"), bin.root().join("done"));
    let script = format!("touch '{}'; {}", begun.display(), runs_until(&done));
    let of = building_after(&bin, &script);
    let asked = of.add_variant("OnHold", json!({}));
    let (label, badge) = (number_of(&asked, "label"), number_of(&asked, "badge"));
    let answers = json!({ &label: ON_HOLD, &badge: BLUE, "3-20": "keep" });

    // The compiler reads the draft with the answers when the harness gives up
    let call = of.begin(json!({ "answers": answers }));
    wait_for(&begun);
    assert!(!call.is_answered());
    call.cancel();
    fs::write(&done, "").unwrap();
    let open = of.more(json!([&label, &badge]));
    assert_has(
        &open,
        &format!(
            r#"(?s)\[{label}\] label\n.*Debug\.todo "\?{label}".*\[{badge}\] badge\n.*Debug\.todo "\?{badge}""#
        ),
    );
    of.assert_unchanged();

    // The same answers go into the same places then
    assert_has(&of.answer(answers), "^Written: ");
    assert_holds(
        &of.project.read(TICKET),
        "\n        OnHold ->\n            \"On hold\"\n\n\nall : List Status\n",
    );
    of.assert_builds();
}

#[test]
fn an_answer_without_code_is_not_taken_and_a_range_leaves_out_what_has_its_own() {
    let of = Asking::new();
    let asked = of.add_variant("OnHold", json!({}));
    let number = |name: &str| number_of(&asked, name);
    let (label, badge, is_closed) = (number("label"), number("badge"), number("isClosed"));
    let some = of.answer(json!({
        &label: {},
        &badge: "",
        &is_closed: { "old": "not there", "new": "x" },
    }));
    let empty = format!(r#"\[{label}\] the answer is empty\. Give code, or "keep".*\n"#);
    assert_has(&some, &empty);
    assert_holds(&some, &format!("[{badge}] the code is empty\n"));
    assert_holds(
        &some,
        &format!("[{is_closed}] the code in old is not there\n"),
    );
    assert_has(&some, r"Still open from before: 1-\d+$");

    // The code that goes in a known place needs no old
    let written = of.answer(json!({
        "1-20": "keep",
        number("all"): "add",
        number("isLive"): { "new": "ticket.status /= Closed" },
        label: { "new": ON_HOLD },
        badge: BLUE,
    }));
    assert_has(&written, "^Written: ");
    let after = of.project.read(TICKET);
    assert_holds(&after, "\n    [ Open, InProgress, Closed, OnHold ]\n");
    assert_holds(&after, "\nisLive ticket =\n    ticket.status /= Closed\n");
    of.assert_builds();
}

#[test]
fn what_looks_like_the_mark_of_a_question_in_a_string_stays() {
    let of = Asking::new();
    let step = r#""Step «1» of «3: end»""#;
    let ticket = of.before[TICKET].replace(r#""In progress""#, step);
    of.project.write(TICKET, ticket);
    let asked = of.add_variant("OnHold", json!({}));
    let is_live = number_of(&asked, "isLive");
    let shown = Regex::new(&format!("«{is_live}: [^»]*»")).unwrap();
    let shown = shown.find(&asked).unwrap().as_str();
    let code = r#"if «7: True» then
    "«1» on «2: hold»" -- «4» of all

else
    "Off""#;
    let written = of.answer(json!({
        number_of(&asked, "label"): code,
        is_live: format!("not ({shown})"),
        number_of(&asked, "badge"): BLUE,
        "3-20": "keep",
    }));
    assert_has(&written, "^Written: ");
    let after = of.project.read(TICKET);
    assert_holds(&after, step);
    assert_has(
        &after,
        r#"\n            if True then\n                "«1» on «2: hold»"\n(?s:.*)-- «4» of all\n"#,
    );
    assert_holds(
        &after,
        "\n    not (ticket.status == Open || ticket.status == InProgress)\n",
    );
}

#[test]
fn a_piece_of_a_string_keeps_what_looks_like_the_mark_of_a_question() {
    let of = Asking::new();
    let help = r#"help : String
help =
    "Press «3» twice, then « OK »"


long : String
long =
    """
    Type «12: help» for more
    The end
    """"#;
    let file = of.add_module("Help", &format!("\n{help}\n"));
    let edit = |old: &str, new: &str| {
        let written = of.edit(json!([{ "file": file, "old": old, "new": new }]));
        assert_has(&written, "^Written: ");
    };
    edit("«3» twice", "«4» twice");
    edit("The end", "Type «13: quit» to end");
    edit("« OK »", "« Yes » «5» times");
    let after = help
        .replace("«3» twice", "«4» twice")
        .replace("The end", "Type «13: quit» to end")
        .replace("« OK »", "« Yes » «5» times");
    assert_holds(&of.project.read("src/Help.elm"), &after);

    // The marks that come with the code of a question go, also from code that has it in it
    let asked = of.add_variant("OnHold", json!({}));
    let is_live = number_of(&asked, "isLive");
    let shown = Regex::new(&format!(r"isLive ticket =\n    «{is_live}: .*»\n")).unwrap();
    let shown = shown.find(&asked).unwrap().as_str().trim_end();
    let new = shown.replace("Progress", "Progress || ticket.title == \"«1» «2: x»\"");
    let answers = json!({ is_live: { "old": shown, "new": new } });
    let written = of.answer(with(answers_for(&asked), answers));
    assert_has(&written, "^Written: ");
    assert_has(
        &of.project.read(TICKET),
        r#"\nisLive ticket =\n    ticket\.status == Open \|\| ticket\.status == InProgress \|\| ticket\.title == "«1» «2: x»"\n"#,
    );
}

#[test]
fn an_answer_for_many_is_for_those_that_are_open_and_a_list_has_one_for_each() {
    let of = Asking::new();
    let asked = of.add_variant("OnHold", json!({}));
    let first = ["badge", "label"].map(|name| number_of(&asked, name));
    assert_eq!(first, ["1", "2"]);
    of.answer(json!({ "2": ON_HOLD }));
    let some = of.answer(json!({ "1-2, 90-91": BLUE }));
    assert_holds(
        &some,
        "\n[1-2, 90-91] leaves what was answered before as it is: 2. Such a question is answered anew by its own number\n",
    );
    assert_holds(
        &some,
        "\n[1-2, 90-91] names questions that are not there: 90-91\n",
    );

    let both = of.answer(json!({
        "1-2": [r#"( "violet", True )"#, r#""Waits""#],
        "1": r#"( "red", True )"#,
        "3-20": "keep",
    }));
    assert_has(
        &both,
        r"^Draft d-[0-9a-f]{6}: no question is open\. No file is changed yet\.\n\nNot taken:\n\[1\] there is another answer beside this one\n",
    );
    assert_has(&of.answer(json!({})), "^Written: ");
    let after = of.project.sources();
    assert_holds(&after[TICKET], "\n            \"Waits\"\n");
    assert_lacks(&after[TICKET], "On hold");
    assert_eq!(after[TICKETS].matches(r#"( "red", True )"#).count(), 2);
    of.assert_builds();
}

#[test]
fn a_rule_is_written_with_what_else_the_answer_has() {
    let of = Asking::new();
    let asked = of.add_variant("OnHold", json!({}));
    let is_live = number_of(&asked, "isLive");
    let rule = |more: Value| {
        let rule = json!({ "rule": "isGoingOn", "trueFor": ["Open", "InProgress"] });
        json!({ &is_live: with(rule, more) })
    };
    let refused = of.answer(rule(json!({ "code": "True" })));
    assert_holds(
        &refused,
        &format!("\n[{is_live}] give the rule or its code, not both\n"),
    );
    let more = json!({
        "imports": ["Dict"],
        "source": "extra : Dict.Dict Int Int\nextra =\n    Dict.empty",
    });
    let written = of.answer(with(answers_for(&asked), rule(more)));
    assert_has(&written, "^Written: ");
    let after = of.project.read(TICKET);
    assert_has(&after, r"\n\nimport Dict\n");
    assert_holds(&after, "\nextra =\n    Dict.empty\n");
    assert_holds(&after, "\nisLive ticket =\n    isGoingOn ticket.status\n");
    of.assert_builds();
}

#[test]
fn a_debug_todo_of_the_change_is_asked_about_where_the_file_has_the_same_one() {
    let of = Asking::new();
    let main = "src/Main.elm";
    of.append(
        main,
        "\n\nnote : String\nnote =\n    Debug.todo \"place\"\n",
    );
    let place = json!({ "type": "Ticket", "name": "place", "field_type": "String" });
    let asked = of.change("elm_add_field", place);
    assert_has(&asked, r"(?s) \d+ question\(s\).*\[1\] ");
    let number = Regex::new(r"(?m)^\[(\d+)\] ").unwrap();
    let last = number.captures_iter(&asked).last().unwrap();
    let next = last[1].parse::<usize>().unwrap() + 1;

    // One that the agent gives is open too, and it hears why
    assert_has(
        &of.answer(json!({ "1": r#"Debug.todo "later""# })),
        &format!(
            r"(?s)Each Debug\.todo that you give is a question too, .*: {next}\n.*\[{next}\] "
        ),
    );
    let here = json!({ format!("2-{next}"): r#""here""# });
    assert_has(&of.answer(here), "^Written: ");
    let after = of.project.read(main);
    assert_eq!(after.matches(r#"Debug.todo "place""#).count(), 1, "{after}");
    assert_holds(&after, r#"place = "here""#);
}

#[test]
fn a_debug_todo_with_the_number_of_a_question_is_one_of_its_own() {
    let of = Asking::new();
    let asked = of.add_variant("OnHold", json!({}));
    let (label, all) = (number_of(&asked, "label"), number_of(&asked, "all"));
    let helper = format!("helper : String\nhelper =\n    Debug.todo \"?{label}\"");
    let list = format!("[ Open, InProgress, Closed, Debug.todo \"?{all}\" ]");
    let more = of.say(json!({
        "answers": with(answers_for(&asked), json!({ all: list })),
        "edits": [{ "file": TICKET, "source": helper }],
    }));
    let (helper, last) = (number_of(&more, "helper"), number_of(&more, "all"));
    let written = of.answer(json!({ helper: r#""help""#, last: "OnHold" }));
    assert_has(&written, "^Written: ");
    let after = of.project.read(TICKET);
    assert_holds(&after, "\n        OnHold ->\n            \"On hold\"\n");
    assert_holds(&after, "\nhelper =\n    \"help\"\n");
    assert_holds(&after, "\n    [ Open, InProgress, Closed, OnHold ]\n");
    assert_lacks(&after, "Debug");
    of.assert_builds();
}

#[test]
fn the_imports_that_an_answer_needs_are_written_with_it() {
    let of = Asking::new();
    of.project.write(
        "src/Text/Of.elm",
        "module Text.Of exposing (onHold)\n\n\nonHold : String\nonHold =\n    \"On hold\"\n",
    );
    let asked = of.add_variant("OnHold", json!({}));
    let colour = "blue : String\nblue =\n    \"blue\"";
    let written = of.say(json!({
        "answers": {
            number_of(&asked, "label"): "Text.Of.onHold",
            number_of(&asked, "badge"): {
                "code": "( Colour.blue, False )",
                "imports": ["Colour"],
            },
            "3-20": "keep",
        },
        "edits": [{ "file": "src/Colour.elm", "source": colour }],
    }));
    assert_has(&written, "^Written: ");
    assert_holds(&written, "Imported in src/Ticket.elm: Text.Of");
    of.assert_builds();
}
