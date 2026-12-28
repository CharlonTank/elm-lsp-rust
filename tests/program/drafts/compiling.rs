//! What the compiler says of a draft: which errors are the change's own, and which builds
//! there are

use serde_json::{json, Value};
use std::fs;

use super::building_after;
use crate::asking::{number_of, Asking, BLUE, ON_HOLD, TICKET};
use crate::support::{assert_has, assert_holds, runs_until, wait_for, Dir};

/// Make a project a large one, by modules that nothing imports
fn add_parts(of: &Asking) {
    for part in 1..=300 {
        of.add_module(&format!("Part{part}"), &format!("\npart =\n    {part}\n"));
    }
}

/// What the one caller of label needs once that gives a number
fn as_text() -> Value {
    json!({
        "old": "Ticket.label ticket.status",
        "new": "String.fromInt (Ticket.label ticket.status)",
    })
}

#[test]
fn an_error_that_was_mended_is_a_new_one_when_it_comes_back() {
    let of = Asking::new();
    let file = of.project.path(TICKET);
    let wrong = "label : Status -> Int\nlabel _ =\n    1";
    let right = "label : Status -> String\nlabel _ =\n    \"a\"";
    let change = |source: &str| of.edit(json!([{ "file": file, "source": source }]));
    add_parts(&of);
    let ticket = &of.before[TICKET];
    let (above, label) = ticket.split_once("label : Status").unwrap();
    let (_, below) = label.split_once("\"Closed\"\n").unwrap();
    of.project.write(TICKET, format!("{above}{wrong}\n{below}"));
    of.show(json!({ "file": file, "names": "label" }));

    assert_has(
        &change(right),
        r"^Written: (?s:.*)\nThe project compiles with it, built from Main",
    );
    assert_has(
        &change(wrong),
        r"1 question\(s\)(?s:.*)\[1\] badge : Ticket -> Html msg, does not compile with this change\nTYPE MISMATCH",
    );
    assert_has(&of.answer(json!({ "1": as_text() })), "^Written: ");
}

#[test]
fn an_error_that_reads_like_one_from_before_is_a_new_one_all_the_same() {
    let of = Asking::new();
    let sum = |name: &str, number: usize| format!("{name} : Int\n{name} =\n    {number} + \"a\"\n");
    let broken = format!("import Ticket\n\n\n{}", sum("total1", 1));
    let broken = of.add_module("Broken", &broken);
    // It differs in a number, and then in nothing but the line that it is on
    for (name, number) in [("total2", 2), ("other", 1)] {
        let source = sum(name, number);
        let asked = of.edit(json!([{ "file": broken, "source": source }]));
        assert_has(
            &asked,
            &format!(
                r"(?s) 1 question\(s\) .*\n\[1\] {name} : Int, does not compile with this change\nTYPE MISMATCH"
            ),
        );
        let right = source.replace("\"a\"", "1");
        assert_has(
            &of.answer(json!({ "1": right })),
            r"^Written: (?s:.*) It has 1 error\(s\) from before this change in what nothing else imports, the first in src/Broken\.elm:\d+ \(TYPE MISMATCH\)\.",
        );
    }
}

#[test]
fn code_that_no_build_has_is_not_changed_or_named_as_such() {
    let of = Asking::new();
    let (path, text) = (
        "scripts/Tool.elm",
        "module Tool exposing (tool)\n\n\ntool : Int\ntool =\n    1\n",
    );
    of.project.write(path, text);
    let edit = json!({ "file": of.project.path(path), "old": "1", "new": "\"no number\"" });
    let refused = of.edit(json!([edit]));
    assert_has(
        &refused,
        r"\nNot taken:\n.*/scripts/Tool\.elm: .*/scripts/Tool\.elm is in no source directory of elm\.json \(src",
    );
    assert_eq!(
        of.answer(json!({})),
        "It compiles as it is. No file was changed."
    );
    assert_eq!(of.project.read(path), text);

    // elm-test finds the packages that the tests of a package use
    let range = |package: &str| (package.to_string(), json!("1.0.0 <= v < 2.0.0"));
    let dependencies = ["elm/core", "elm/html"].map(range).into_iter().collect();
    let elm_json = json!({
        "type": "package",
        "name": "author/tickets",
        "summary": "Tickets",
        "license": "BSD-3-Clause",
        "version": "1.0.0",
        "exposed-modules": ["Ticket"],
        "elm-version": "0.19.0 <= v < 0.20.0",
        "dependencies": Value::Object(dependencies),
        "test-dependencies": {},
    });
    of.project.write("elm.json", elm_json.to_string());
    let test = "tests/TicketTest.elm";
    let code = "module TicketTest exposing (..)\n\nimport Expect\nimport Ticket\n\n\nisIt =\n    Expect.equal True (Ticket.isClosed Ticket.Closed)\n";
    of.project.write(test, code);
    let not_compiled = "Not compiled: tests/TicketTest.elm. No build of the project has what lies in no source directory, or the tests of a package.";
    let edit = json!([{ "file": of.project.path(test), "old": "True", "new": "(not False)" }]);
    assert_eq!(
        of.edit(edit),
        format!("Written: change {test}, in 1 file(s): {test}.\n{not_compiled}")
    );
    let shut = json!({ "old_name": "isClosed", "new_name": "isShut", "kind": "function" });
    let renamed = of.change("elm_rename", shut);
    assert_holds(
        &renamed,
        &format!("in 2 file(s): src/Ticket.elm, {test}.\nThe project compiles with it, "),
    );
    assert_holds(&renamed, not_compiled);
    assert_holds(&of.project.read(test), "(Ticket.isShut Ticket.Closed)");
}

#[test]
fn a_use_of_a_field_whose_record_cannot_be_told_stops_no_change() {
    let of = Asking::new();
    of.project.write(
        "src/Odd.elm",
        r#"module Odd exposing (first)

import Ticket exposing (Ticket)


first : List Ticket -> String
first tickets =
    (firstOf tickets).title
"#,
    );
    let heading = json!({
        "old_name": "title",
        "new_name": "heading",
        "kind": "field",
        "type": "Ticket",
    });
    let renamed = of.change("elm_rename", heading);
    assert_has(
        &renamed,
        r"^Written: rename title to heading, in 3 file\(s\): src/Main\.elm, src/Page/Tickets\.elm, src/Ticket\.elm\.\n",
    );
    assert_holds(
        &renamed,
        "The project compiles with it, built from Main. There is no need to compile it again. It has 1 error(s) from before this change in what nothing else imports, the first in src/Odd.elm:8 (NAMING ERROR).",
    );
    // It is left to the compiler
    assert_has(
        &renamed,
        r"Left to the compiler: the server could not tell the type of the record at src/Odd\.elm:8:23, .*because it could not type `firstOf` at src/Odd\.elm:8:6",
    );

    let heading = json!({ "name": "heading", "type": "Ticket" });
    let asked = of.change("elm_remove_field", heading);
    assert_holds(&asked, "2 question(s)");
    let written = of.answer(json!({ "1": r#""""#, "2": r#""""# }));
    assert_has(&written, "^Written: remove field heading");
    assert_holds(&of.project.read(TICKET), "    { status : Status }");
    assert_ne!(of.project.sources(), of.before);
}

#[test]
fn what_an_error_from_before_keeps_from_being_checked_is_named() {
    let of = Asking::new();
    of.add_module(
        "Broken",
        "import Ticket\n\n\ncount : Int\ncount =\n    \"one\"\n",
    );
    let all = "import Ticket\n\n\nall =\n    Ticket.all\n";
    of.add_module("Above", &format!("import Broken\n{all}"));
    of.add_module("Remote", &format!("import NotThere\n{all}"));
    let every = json!({ "old_name": "all", "new_name": "every", "kind": "function" });
    let named = of.change("elm_rename", every);
    assert_has(
        &named,
        r"^Written: rename all to every, in 3 file\(s\): src/Above\.elm, src/Remote\.elm, src/Ticket\.elm\.\n",
    );
    // The rest is checked
    assert_has(
        &named,
        r"\nAbove could not be checked, because what it imports has 2 error\(s\) from before this change, the first in src/\w+\.elm:\d+ \([A-Z ]+\)\. There can be more to find in src/Remote\.elm, which the change touches, once that is mended\. The rest compiles with it, built from Main\.",
    );
}

#[test]
fn an_error_that_somebody_else_brings_while_questions_are_open_is_no_question() {
    let of = Asking::new();
    let add = |name: &str, value: &str| {
        let count = format!("import Ticket\n\n\ncount : Int\ncount =\n    {value}\n");
        of.add_module(name, &count)
    };
    add("Broken", r#""one""#);
    let label = "label : Status -> Int\nlabel _ =\n    42";
    let label = json!([{ "file": of.project.path(TICKET), "source": label }]);
    let asked = of.change("elm_change", json!({ "edits": label }));
    assert_has(&asked, r" 1 question\(s\)(?s:.*)\[1\] badge");
    add("Other", r#""two""#);
    assert_has(
        &of.answer(json!({ "1": as_text() })),
        r"^Written: (?s:.*) It has 2 error\(s\) from before this change in what nothing else imports, the first in src/Broken\.elm:8 \(TYPE MISMATCH\)\.",
    );
}

#[test]
fn a_name_that_is_missing_in_several_places_is_one_error() {
    let of = Asking::new();
    let ticket = of.project.path(TICKET);
    let edits = ["isClosed", "isLive"]
        .map(|name| json!({ "file": ticket, "source": format!("{name} _ =\n    isOdd") }));
    let missing = of.edit(json!(edits));
    // It says where they are
    assert_has(
        &missing,
        r"1 question\(s\)(?s:.*)\n\[1\] is\w+, does not compile with this change\nNAMING ERROR: I cannot find a `isOdd` variable:\n(?s:.*)\nThe same in 1 more place\(s\): src/Ticket\.elm \(is\w+\)\n",
    );
    let is_odd = "isOdd : Bool\nisOdd =\n    True";
    let written = of.say(json!({
        "answers": {},
        "edits": [{ "file": TICKET, "source": is_odd }],
    }));
    assert_has(&written, "^Written: ");
    of.assert_builds();
}

#[test]
fn one_compile_at_most_waits_while_the_agent_answers() {
    let bin = Dir::new();
    let (builds, done) = (bin.root().join("builds"), bin.root().join("done"));
    let script = format!(
        "echo build >> '{}'; {}",
        builds.display(),
        runs_until(&done)
    );
    let of = building_after(&bin, &script);
    let asked = of.add_variant("OnHold", json!({}));
    wait_for(&builds);
    for name in ["isLive", "all", "fromString", "isClosed"] {
        of.answer(json!({ number_of(&asked, name): "keep" }));
    }
    fs::write(&done, "").unwrap();
    // It reads the draft as it is then
    let written = of.answer(json!({
        number_of(&asked, "label"): ON_HOLD,
        number_of(&asked, "badge"): BLUE,
        "1-20": "keep",
    }));
    assert_has(&written, "^Written: ");
    let count = bin.read("builds").lines().count();
    assert!(count <= 3, "{count} builds");
    of.assert_builds();
}

#[test]
fn a_large_project_is_compiled_while_the_agent_reads_it_and_not_again_without_a_change() {
    let bin = Dir::new();
    // In the place of the drafts, a file that no change touches is a link
    let state = "[ -L src/Ticket.elm ] && echo as it is || echo changed";
    let script = format!("{{ {state}; }} >> '{}'", bin.path("builds"));
    let of = building_after(&bin, &script);
    add_parts(&of);
    of.add_module(
        "Broken",
        "import Ticket\n\n\ncount : Int\ncount =\n    Ticket.all\n",
    );
    let ticket = of.project.path(TICKET);
    of.show(json!({ "file": ticket, "name": "label" }));

    // The error is in a caller, which the change leaves alone, and the one of Broken was
    // there before
    let caller = "Ticket.label ticket.status";
    let of_maybe = format!(r#"(Maybe.withDefault "" ({caller}))"#);
    let of_int = format!("(String.fromInt ({caller}))");
    for (kind, value, in_caller, fixed) in [
        ("Maybe String", r#"Just """#, caller, of_maybe.as_str()),
        ("Int", "1", &of_maybe, &of_int),
    ] {
        let label = format!("label : Status -> {kind}\nlabel _ =\n    {value}");
        let asked = of.edit(json!([{ "file": ticket, "source": label }]));
        assert_has(
            &asked,
            r"^Draft (?s:.*) 1 question\(s\)(?s:.*)\n\[1\] badge : Ticket -> Html msg, does not compile with this change\nTYPE MISMATCH",
        );
        assert_has(
            &of.answer(json!({ "1": { "old": in_caller, "new": fixed } })),
            r"^Written: (?s:.*) It has 1 error\(s\) from before this change in what nothing else imports, the first in src/Broken\.elm",
        );
    }
    assert_has(&bin.read("builds"), r"^(as it is\n)+(changed\n)+$");
}
