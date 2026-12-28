//! What goes on in a project while a draft of it waits: the changes of somebody else, the
//! draft of another server, and queries of the agent

use serde_json::json;

use super::{building_after, elm, with_compiler};
use crate::asking::{answers_for, number_of, with, Asking, BLUE, ON_HOLD, TICKET};
use crate::support::{
    assert_builds, assert_has, assert_holds, assert_lacks, server, wait_for, Client, Dir,
};

#[test]
fn a_query_between_the_questions_and_the_answers_sees_the_files_as_they_are() {
    let of = Asking::new();
    let file = of.project.path(TICKET);
    let asked = of.add_variant("OnHold", json!({}));
    let place = json!({ "action": "references", "file": file, "line": 3, "character": 5 });
    let references = || of.call("elm_query", place.clone());
    let before = references();
    let answers = json!({
        number_of(&asked, "label"): ON_HOLD,
        number_of(&asked, "badge"): BLUE,
        "3-20": "keep",
    });
    let first = "first : Status\nfirst =\n    Open";
    of.say(json!({
        "answers": { "2": answers["2"] },
        "edits": [{ "file": TICKET, "source": first }],
    }));
    assert_eq!(references(), before);
    assert_has(&of.answer(answers), "^Written: ");
    assert_ne!(references(), before);
}

#[test]
fn two_servers_build_their_drafts_of_one_project_one_after_the_other() {
    let bin = Dir::new();
    let begun = bin.root().join("begun");
    // The compiler of the first one takes its time before it reads the draft
    let of = building_after(&bin, &format!("touch '{}'; sleep 0.5", begun.display()));
    let other = Client::start(server(&["--ask"]).current_dir(of.project.root()));

    let edit = |source: &str| {
        let file = of.project.path(TICKET);
        json!({ "edits": [{ "file": file, "source": source }] })
    };
    let wrong = edit("label : Status -> Int\nlabel _ =\n    42");
    let wrong = of.client.begin("elm_change", wrong);
    wait_for(&begun);
    let right = edit("isClosed : Status -> Bool\nisClosed status =\n    status == Closed");
    let right = other.begin("elm_change", right);
    assert_has(
        &wrong.answer().done(),
        r"1 question\(s\)(?s:.*)\[1\] badge : Ticket -> Html msg, does not compile with this change\nTYPE MISMATCH",
    );
    assert_has(&right.answer().done(), "^Written: ");
    of.assert_builds();
}

#[test]
fn what_somebody_else_writes_into_a_file_of_a_draft_stays() {
    let bin = Dir::new();
    // Somebody writes while the compiler reads the project, once
    let late = bin.path("late");
    let of = building_after(
        &bin,
        &format!("[ ! -e '{late}' ] || sh '{late}'; rm -f '{late}'"),
    );
    let asked = of.add_variant("OnHold", json!({}));

    // Lines above and below the ones of the draft, which has the same numbers for its
    // questions
    let called = "How people call\n    a status";
    let above = of.before[TICKET].replace("What a status is called", called);
    let below = "\n\nother : Int\nother =\n    Debug.todo \"later\"\n";
    of.project.write(TICKET, above + below);
    let some = of.answer(json!({ number_of(&asked, "label"): ON_HOLD }));
    assert_holds(
        &some,
        "\nChanged on disk since the draft was made, which has those changes too: src/Ticket.elm (label, other)\n",
    );
    assert_lacks(&some, "Not taken|later");

    let last = r"\n\nlast : Int\nlast =\n    other\n";
    let ticket = of.project.path(TICKET);
    bin.write("late", format!("printf '{last}' >> '{ticket}'"));
    let written = of.answer(json!({
        number_of(&asked, "badge"): BLUE,
        "3-20": "keep",
    }));
    assert_has(
        &written,
        r"^Written: add variant OnHold to Status, in 2 file\(s\)",
    );
    let after = of.project.read(TICKET);
    assert_has(
        &after,
        r#"\{-\| How people call\n    a status\n-\}\nlabel : (?s:.*)\n        OnHold ->\n            "On hold"\n"#,
    );
    let below = r#"
other : Int
other =
    Debug.todo "later"


last : Int
last =
    other
"#;
    assert!(after.ends_with(below), "{after}");
    of.assert_builds();
}

#[test]
fn a_draft_is_compiled_again_where_somebody_else_wrote_another_file_meanwhile() {
    let bin = Dir::new();
    // Somebody writes once the compiler has read the project, before it is done
    let (elm, late) = (elm(), bin.path("late"));
    let script = format!(
        r#"[ "$1" = make ] || exec '{elm}' "$@"
'{elm}' "$@"
code=$?
[ ! -e '{late}' ] || sh '{late}'
exit $code"#
    );
    let of = with_compiler(&bin, &script);
    let ticket = of.project.path(TICKET);
    let mut others = of.before.clone();
    let shut = others[TICKET].replace("isClosed", "isShut");
    bin.write("Ticket.elm", &shut);
    let copy = format!("cp '{}' '{ticket}'; rm '{late}'", bin.path("Ticket.elm"));
    bin.write("late", copy);
    let main = of.project.path("src/Main.elm");
    let source =
        "areClosed : List Ticket.Status -> Bool\nareClosed =\n    List.all Ticket.isClosed";
    let asked = of.edit(json!([{ "file": main, "source": source, "imports": ["Ticket"] }]));
    assert_has(&asked, r"(?s)\n\[1\] areClosed.*isClosed");
    others.insert(TICKET.to_string(), shut);
    assert_eq!(of.project.sources(), others);
    let shut = json!({ "old": "isClosed", "new": "isShut" });
    assert_has(
        &of.answer(json!({ "1": shut })),
        r"^Written: (?s:.*)\nThe project compiles with it, ",
    );
    of.assert_builds();

    // Where that goes on all the time, the agent hears of it
    bin.write("late", format!("echo '-- more' >> '{ticket}'"));
    let last = of.edit(json!([{ "file": main, "old": "List.all", "new": "List.any" }]));
    assert_has(
        &last,
        r"^Written: (?s:.*)\nIt compiled, but other files of the project changed during each of 3 builds\. Compile it again",
    );
}

#[test]
fn an_answer_to_code_that_somebody_else_has_changed_waits_for_a_look_at_that() {
    let of = Asking::new();
    let asked = of.add_variant("OnHold", json!({}));
    let number = |name: &str| number_of(&asked, name);
    let (all, is_live, from) = (number("all"), number("isLive"), number("fromString"));
    // One has code in the place of code, one is another expression, and one gets a branch
    let changes = [
        (
            "[ Open, InProgress, Closed ]",
            "[ Open, Open, InProgress, Closed ]",
        ),
        (
            "ticket.status == Open || ticket.status == InProgress",
            "not (isClosed ticket.status)",
        ),
        (
            "        _ ->\n            Nothing",
            "        \"done\" ->\n            Just Closed\n\n        _ ->\n            Nothing",
        ),
    ];
    let theirs = |text: String, (old, new): &(&str, &str)| text.replacen(old, new, 1);
    let theirs = changes.iter().fold(of.before[TICKET].clone(), theirs);
    of.project.write(TICKET, theirs);
    let others = of.project.sources();
    let from_string = "fromString : String -> Maybe Status\nfromString _ =\n    Nothing";
    let answers = json!({
        &all: "[ Open, InProgress, Closed, OnHold ]",
        &is_live: "add",
        &from: from_string,
    });
    let again = of.answer(with(answers_for(&asked), answers.clone()));
    assert_has(
        &again,
        r"^Draft d-[0-9a-f]{6}: 3 question\(s\) open\. No file is changed yet\.\n\nChanged on disk since the draft was made, which has those changes too: src/Ticket\.elm \(all, fromString, isLive\)\n",
    );
    for number in [&all, &is_live, &from] {
        let refusal = format!("\n[{number}] somebody else has changed its code since you saw it");
        assert_holds(&again, &refusal);
    }
    let as_it_is = format!("«{all}: [ Open, Open, InProgress, Closed ]»");
    assert_holds(&again, &as_it_is);
    assert_has(
        &again,
        &format!(r"\n\[{is_live}\] isLive, .*\n(?s:.*)\n    not \(isClosed ticket\.status\)\n"),
    );
    assert_holds(&again, "\n        \"done\" ->\n            Just Closed\n");
    assert_eq!(of.project.sources(), others);

    let seen = json!({
        &all: "[ Open, Open, InProgress, Closed, OnHold ]",
        &is_live: "keep",
        &from: "keep",
    });
    assert_has(&of.answer(seen), "^Written: ");
    let after = of.project.read(TICKET);
    assert_holds(&after, "\n    [ Open, Open, InProgress, Closed, OnHold ]\n");
    assert_holds(&after, "\n    not (isClosed ticket.status)\n");
    assert_holds(&after, "\n        \"done\" ->\n            Just Closed\n");
    of.assert_builds();
}

#[test]
fn a_question_is_there_still_where_somebody_else_writes_beside_its_code() {
    let of = Asking::new();
    let asked = of.add_variant("OnHold", json!({}));
    let is_live = number_of(&asked, "isLive");
    let line = "ticket.status == Open || ticket.status == InProgress";
    let checked = of.before[TICKET].replace(line, &format!("{line} -- checked"));
    of.project.write(TICKET, checked);
    let mut answers = answers_for(&asked);
    answers.as_object_mut().unwrap().remove(&is_live);
    let some = of.answer(answers);
    assert_holds(&some, ": 1 question(s) open. No file is changed yet.");
    assert_holds(&some, &format!("Still open from before: {is_live}"));
    assert_has(&of.answer(json!({ is_live: "add" })), "^Written: ");
    let after = of.project.read(TICKET);
    assert_holds(&after, " || ticket.status == OnHold");
    assert_holds(&after, "-- checked");
    of.assert_builds();
}

#[test]
fn a_declaration_that_somebody_else_has_changed_is_not_replaced_unseen() {
    let of = Asking::new();
    let later = "later : Int\nlater =\n    Debug.todo \"later\"";
    let ticket = of.project.path(TICKET);
    of.edit(json!([{ "file": ticket, "source": later }]));
    let theirs = of.before[TICKET].replace("\"Closed\"\n\n\nall", "\"Shut\"\n\n\nall");
    of.project.write(TICKET, &theirs);
    let label = "label : Status -> String\nlabel _ =\n    \"\"";
    let edits = json!([{ "file": TICKET, "source": label }]);
    let refused = of.say(json!({ "answers": { "1": "2" }, "edits": edits }));
    assert_holds(
        &refused,
        "\nNot taken:\nsrc/Ticket.elm: somebody else has changed label since the draft was made.",
    );
    assert_eq!(of.project.read(TICKET), theirs);
    // By now the agent knows
    let written = of.say(json!({ "answers": {}, "edits": edits }));
    assert_has(&written, "^Written: ");
    let after = of.project.read(TICKET);
    assert_holds(&after, "\nlabel _ =\n    \"\"\n");
    assert_holds(&after, "\nlater =\n    2\n");
}

#[test]
fn a_module_that_comes_while_the_draft_is_compiled_is_compiled_too() {
    let bin = Dir::new();
    // Somebody writes a module once the compiler has read the project with all the answers
    let (elm, late) = (elm(), bin.path("Late.elm"));
    let place = bin.path("place");
    let script = format!(
        r#"[ "$1" = make ] || exec '{elm}' "$@"
'{elm}' "$@"
code=$?
if [ -e '{place}' ] && grep -q '"On hold"' src/Ticket.elm; then
    cp '{late}' "$(cat '{place}')"
    rm '{place}'
fi
exit $code"#
    );
    let of = with_compiler(&bin, &script);
    let asked = of.add_variant("OnHold", json!({}));
    let code = r#"module Late exposing (short)

import Ticket exposing (Status(..))


short : Status -> String
short status =
    case status of
        Open ->
            "o"

        InProgress ->
            "p"

        Closed ->
            "c"
"#;
    bin.write("Late.elm", code);
    bin.write("place", of.project.path("src/Late.elm"));
    let again = of.answer(answers_for(&asked));
    assert_has(
        &again,
        r"(?s) 1 question\(s\) open\..*\] short : Status -> String, does not compile with this change\nMISSING PATTERNS",
    );
    assert_eq!(of.project.read(TICKET), of.before[TICKET]);
    let branch = "        Closed ->\n            \"c\"";
    let more = format!("{branch}\n\n        OnHold ->\n            \"h\"");
    let written = of.answer(json!({
        number_of(&again, "short"): { "old": branch, "new": more },
    }));
    assert_has(&written, "^Written: ");
    assert_builds(of.project.root(), "src/Late.elm");
}

#[test]
fn a_draft_is_not_written_over_lines_that_somebody_else_has_changed_as_well() {
    let of = Asking::new();
    let closed = "\"Closed\"\n\n\nall";
    let asked = of.edit(json!([{
        "file": of.project.path(TICKET),
        "old": closed,
        "new": "\"Done\" ++ 1\n\n\nall",
    }]));
    assert_holds(&asked, " 1 question(s)");
    let shut = of.before[TICKET].replace(closed, "\"Shut\"\n\n\nall");
    of.project.write(TICKET, shut);
    let others = of.project.sources();
    let right = json!({ "1": { "old": "++ 1", "new": "" } });
    assert_has(
        &of.refused(json!({ "answers": right })),
        r"^Nothing was written: src/Ticket\.elm changed on disk since draft d-[0-9a-f]{6} was made, in the lines that it changes too\. Cancel it",
    );
    assert_eq!(of.project.sources(), others);
}
