//! Several refactorings in one draft: their questions stay beside each other, and all of it
//! is compiled and written together

use serde_json::{json, Value};

use crate::asking::{answers_for, number_of, with, Asking, TICKET};
use crate::support::{assert_has, assert_holds, assert_lacks};

#[test]
fn another_change_joins_a_draft_and_both_are_written_together() {
    let of = Asking::new();
    let asked = of.add_variant("OnHold", json!({}));
    let draft = of.draft();
    let hint = format!(r#"another tool given "draft": "{draft}" adds its change to this one."#);
    assert_holds(&asked, &hint);

    let since = json!([{ "name": "since", "type": "Int" }]);
    let since = json!({ "type": "Ticket", "fields": since, "draft": draft });
    let more = of.change("elm_add_field", since);
    let head = format!("Draft {draft}: add variant OnHold to Status, add field since to Ticket. No file is changed until its 9 question(s) are answered");
    assert!(more.starts_with(&head), "{more}");
    assert_holds(&more, "\nStill open from before: 1-8\n");
    // The type was shown with the first questions
    assert_lacks(&more, r"\| OnHold|Names that go with");
    of.assert_unchanged();

    let year = json!({ number_of(&more, "main"): "2026" });
    let written = of.answer(with(answers_for(&asked), year));
    assert_has(
        &written,
        r"^Written: add variant OnHold to Status, add field since to Ticket, in 3 file\(s\)",
    );
    let after = of.project.sources();
    assert_has(&after[TICKET], r"\n    \| OnHold\n(?s:.*)since : Int");
    assert_holds(&after["src/Main.elm"], "since = 2026");
    of.assert_builds();
}

#[test]
fn a_second_type_is_shown_with_its_questions_and_code_can_join_by_elm_change() {
    let of = Asking::new();
    let reason = r#"type Reason
    = Asked
    | Late


reasonText : Reason -> String
reasonText reason =
    case reason of
        Asked ->
            "asked"

        Late ->
            "late""#;
    let edits = json!([{ "file": TICKET, "source": reason }]);
    let asked = of.add_variant("OnHold", json!({ "edits": edits }));
    let draft = of.draft();
    let lost = json!({ "type": "Reason", "variant": "Lost", "draft": draft });
    let more = of.change("elm_add_variant", lost);
    assert_has(
        &more,
        r"\n\nsrc/Ticket\.elm:\d+\ntype Reason\n    = Asked\n    \| Late\n    \| Lost\n",
    );
    let pause = "pause : Status\npause =\n    OnHold";
    let changed = of.call(
        "elm_change",
        json!({ "edits": [{ "file": TICKET, "source": pause }], "draft": draft }),
    );
    let head = format!("Draft {draft}: 9 question(s) open.");
    assert!(changed.starts_with(&head), "{changed}");
    let lost = json!({ number_of(&more, "reasonText"): r#""lost""# });
    let written = of.answer(with(answers_for(&asked), lost));
    assert_has(
        &written,
        r"^Written: add variant OnHold to Status, add variant Lost to Reason, in 2 file\(s\)",
    );
    assert_holds(&of.project.read(TICKET), &format!("\n{pause}\n"));
    of.assert_builds();
}

#[test]
fn a_change_that_cannot_join_a_draft_leaves_that_as_it_was() {
    let of = Asking::new();
    let asked = of.add_variant("OnHold", json!({}));
    let draft = of.draft();
    let refused = |tool: &str, arguments: Value, words: &str| {
        let joining = json!({ "file": of.project.path(TICKET), "draft": draft });
        let answer = of.client.call(tool, with(joining, arguments));
        assert_has(&answer.refused(), words);
    };
    let field =
        |name: &str| json!({ "type": "Ticket", "fields": [{ "name": name, "type": "Int" }] });
    refused("elm_add_field", field("title"), "title");
    refused(
        "elm_add_field",
        with(field("age"), json!({ "draft": "d-000000" })),
        r"^There is no draft d-000000\.",
    );
    // It would take the code with it that a question is about
    let number = |name: &str| number_of(&asked, name).parse::<usize>().unwrap();
    let mut about = [number("isLive"), number("all")];
    about.sort();
    let [first, last] = about;
    let target = of.project.path("src/Status.elm");
    refused(
        "elm_move_function",
        json!({ "name": "isLive", "also": ["all"], "target": target }),
        &format!(
            r"(?s)question\(s\) .*{first}, {last}.* of draft {draft} are about, so answer those first"
        ),
    );

    let written = of.answer(answers_for(&asked));
    assert_has(
        &written,
        r"^Written: add variant OnHold to Status, in 2 file\(s\)",
    );
    let main = "src/Main.elm";
    assert_eq!(of.project.read(main), of.before[main]);
    of.assert_builds();
}

#[test]
fn the_questions_stay_with_their_code_where_another_change_moves_it() {
    let of = Asking::new();
    let later = "later : Int -> Int\nlater day =\n    day + 1";
    let later = json!([{ "file": TICKET, "source": later, "after": "Ticket" }]);
    let asked = of.add_variant("OnHold", json!({ "edits": later }));
    let draft = of.draft();
    let is_over = json!({ "old_name": "isClosed", "new_name": "isOver", "draft": draft });
    let renamed = of.change("elm_rename", is_over);
    let head = format!("Draft {draft}: add variant OnHold to Status, rename isClosed to isOver.");
    assert!(renamed.starts_with(&head), "{renamed}");
    let removed = of.call(
        "elm_change",
        json!({ "edits": [{ "file": TICKET, "remove": ["later"] }], "draft": draft }),
    );
    let head = format!("Draft {draft}: 8 question(s) open.");
    assert!(removed.starts_with(&head), "{removed}");

    let decided = json!({
        number_of(&asked, "isLive"): "add",
        number_of(&asked, "isClosed"): "True",
    });
    let written = of.answer(with(answers_for(&asked), decided));
    assert_has(&written, "^Written: ");
    let text = of.project.read(TICKET);
    assert_holds(
        &text,
        "\nisLive ticket =\n    ticket.status == Open || ticket.status == InProgress || ticket.status == OnHold\n",
    );
    assert_holds(
        &text,
        r#"
isOver status =
    case status of
        Closed ->
            True

        OnHold ->
            True

        _ ->
            False
"#,
    );
    of.assert_builds();
}

#[test]
fn a_function_without_a_question_moves_out_of_a_file_of_a_draft_that_has_some() {
    let of = Asking::new();
    let next = "next : Int -> Int\nnext day =\n    day + 1";
    let edits = json!([{ "file": TICKET, "source": next, "after": "Ticket" }]);
    let asked = of.add_variant("OnHold", json!({ "edits": edits }));
    let day = "src/Day.elm";
    let target = json!({
        "name": "next",
        "target": of.project.path(day),
        "draft": of.draft(),
    });
    let moved = of.change("elm_move_function", target);
    assert_has(
        &moved,
        r", move next to Day\.elm\. (?s:.*)\nStill open from before: 1-8$",
    );
    let again = of.say(json!({ "more": number_of(&asked, "isLive") }));
    let code =
        r"\nisLive ticket =\n    «\d+: ticket\.status == Open \|\| ticket\.status == InProgress»";
    assert_has(&again, code);

    let all = json!({ number_of(&asked, "all"): "add" });
    let written = of.answer(with(answers_for(&asked), all));
    assert_has(
        &written,
        r"^Written: add variant OnHold to Status, move next to Day\.elm, in 3 file\(s\)",
    );
    let after = of.project.sources();
    assert_eq!(
        after[day],
        format!("module Day exposing (next)\n\n\n{next}\n")
    );
    assert_holds(
        &after[TICKET],
        "\nall =\n    [ Open, InProgress, Closed, OnHold ]\n",
    );
    of.assert_builds();
}
