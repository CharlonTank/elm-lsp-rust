//! The questions that are answered together: by one function for those that ask the same of a
//! value, and by a code for each of those that are alike

use regex::Regex;
use serde_json::{json, Value};

use crate::asking::{answers_for, number_of, with, Asking, TICKET};
use crate::support::{assert_has, assert_holds, assert_lacks};

/// The number of the question about a declaration
fn number(asked: &str, name: &str) -> usize {
    number_of(asked, name).parse().unwrap()
}

/// Numbers as an answer has them: "3, 5-7" for 3, 5, 6 and 7
fn in_ranges(mut numbers: Vec<usize>) -> String {
    numbers.sort();
    let ranges = numbers.chunk_by(|one, next| one + 1 == *next);
    let written = ranges.map(|range| match range {
        [one] => one.to_string(),
        _ => format!("{}-{}", range[0], range[range.len() - 1]),
    });
    written.collect::<Vec<_>>().join(", ")
}

const REPORT: &str = "src/Page/Report.elm";

/// A module that asks in many places which of the same statuses something has
const STATUSES: &str = r#"module Page.Report exposing (Row, busy, done, finished, isLate, only, summary, urgent)

import Ticket as T exposing (Status(..))


type alias Row =
    { status : Status, age : Int }


busy : List Row -> Int
busy rows =
    List.length (List.filter (\row -> row.status == Open || row.status == T.InProgress) rows)


done : Row -> Bool
done row =
    row.status == Closed


urgent : Row -> Bool
urgent row =
    (row.status == Open || row.status == InProgress) && row.age > 3


finished : Row -> Bool
finished row =
    row.status /= Open && row.status /= InProgress


isLate : (Row -> Status) -> Row -> Bool
isLate statusOf row =
    if List.member (statusOf row) [ Open, InProgress ] then
        row.age > 7

    else
        False


only : Row -> Bool
only row =
    row.status == Open


summary : Row -> Status -> Bool
summary row status =
    row.status == Open || status == InProgress
"#;

#[test]
fn one_function_answers_all_the_questions_that_ask_the_same() {
    let of = Asking::new();
    of.project.write(REPORT, STATUSES);
    let asked = of.add_variant("OnHold", json!({ "args": "String" }));
    let names = "busy done urgent finished isLate only summary isLive".split(' ');
    let numbers = names.map(|name| number(&asked, name)).collect();
    let (only, summary) = (number_of(&asked, "only"), number_of(&asked, "summary"));
    assert_has(
        &asked,
        r"\n- [\d, -]+ each ask whether it is one of Open, InProgress or of Closed\. One rule can decide",
    );
    assert_holds(
        &asked,
        r#"{"rule": "isX", "trueFor": ["Open","InProgress"]} writes that function beside Status"#,
    );

    // It answers the question about isLive too
    let mut answers = answers_for(&asked);
    let is_live = number_of(&asked, "isLive");
    answers.as_object_mut().unwrap().remove(&is_live);
    let is_active = ["Open", "Ticket.InProgress", "OnHold"];
    let is_active = json!({ "rule": "isActive", "trueFor": is_active });
    let last = of.answer(with(answers, json!({ in_ranges(numbers): is_active })));
    // What asks for another status, or for two values, is no question for the rule
    assert_has(
        &last,
        &format!(
            r"\nNot taken:\n(?:.*\n)*\[{only}\] it is true for Open, which is neither what isActive says nor the opposite\. Give its code\n"
        ),
    );
    assert_holds(
        &last,
        &format!("\n[{summary}] it asks for more than the variants of a value, so isActive cannot answer it. Give its code\n"),
    );
    let written = of.answer(json!({ only: "keep", summary: "keep" }));
    assert_has(
        &written,
        r"^Written: add variant OnHold to Status, in 3 file\(s\)",
    );

    let ticket = of.project.read(TICKET);
    assert_holds(
        &ticket,
        r#"
    | OnHold String


isActive : Status -> Bool
isActive status =
    case status of
        Open ->
            True

        InProgress ->
            True

        Closed ->
            False

        OnHold _ ->
            True
"#,
    );
    assert_has(&ticket, r"^module Ticket exposing \(.*\bisActive\b");
    let report = of.project.read(REPORT);
    for code in [
        r"List.filter (\row -> T.isActive row.status) rows",
        "\ndone row =\n    not (T.isActive row.status)\n",
        // Brackets that were there for the operators go with them
        "\nurgent row =\n    T.isActive row.status && row.age > 3\n",
        "\nfinished row =\n    not (T.isActive row.status)\n",
        "\n    if T.isActive (statusOf row) then\n",
    ] {
        assert_holds(&report, code);
    }
    of.assert_builds();
}

#[test]
fn a_rule_that_cannot_be_is_refused_once_and_a_second_one_keeps_its_meaning() {
    let of = Asking::new();
    of.project.write(REPORT, STATUSES);
    let asked = of.add_variant("OnHold", json!({}));
    let [busy, urgent, done] = ["busy", "urgent", "done"].map(|name| number_of(&asked, name));
    let range = in_ranges(vec![number(&asked, "busy"), number(&asked, "urgent")]);
    let refusal = Regex::new(r"(?s)\nNot taken:\n(.*?)\n\n").unwrap();
    let refusal_of = |rule: Value| {
        let text = of.answer(json!({ &range: rule }));
        let refusal = refusal.captures(&text).expect(&text);
        refusal[1].to_string()
    };
    let rule = |name: &str, statuses: &[&str]| json!({ "rule": name, "trueFor": statuses });
    let live = ["Open", "InProgress"];
    assert_eq!(
        refusal_of(rule("Active", &live)),
        format!("[{range}] Active cannot be the name of a function")
    );
    assert_eq!(
        refusal_of(rule("label", &live)),
        format!("[{range}] the module of Status has a label already. Give another name, or call that one in the code of the answers")
    );
    assert_eq!(
        refusal_of(rule("isActive", &["Closed", "Open"])),
        format!("[{range}] none of these asks for Closed, Open or for all others. Give their code")
    );
    let unknown = format!(
        "[{busy}] there is no rule isActive yet. Say with trueFor which variants it is True for"
    );
    let refusal = refusal_of(json!({ "rule": "isActive" }));
    assert!(refusal.starts_with(&unknown), "{refusal}");

    let taken = of.answer(json!({ &busy: rule("isActive", &live) }));
    assert_lacks(&taken, "Not taken");
    let again = of.answer(json!({ &urgent: { "rule": "isActive" } }));
    assert_lacks(&again, "Not taken");
    assert_holds(
        &of.answer(json!({ done: rule("isActive", &["Open"]) })),
        "isActive is True for Open, InProgress already. Give the one for Open another name",
    );
    // The code from before can come back in its place
    let back = of.answer(json!({ urgent: "keep" }));
    assert_lacks(&back, "Not taken");
    let rest = ["done", "finished", "isLate", "only", "summary"];
    let rest = rest.map(|name| (number_of(&asked, name), json!("keep")));
    let rest = Value::Object(rest.into_iter().collect());
    let written = of.answer(with(rest, answers_for(&asked)));
    assert_has(&written, "^Written: ");
    let report = of.project.read(REPORT);
    assert_holds(
        &report,
        "\n    (row.status == Open || row.status == InProgress) && row.age > 3\n",
    );
    assert_holds(&report, "T.isActive row.status) rows");
    of.assert_builds();
}

#[test]
fn declarations_that_differ_in_their_texts_alone_take_a_code_each_in_one_answer() {
    let of = Asking::new();
    let languages = [
        ("english", ["Open", "Being done", "Done"], "On hold"),
        ("french", ["Ouvert", "En cours", "Fini"], "En attente"),
        ("dutch", ["Nieuw", "Bezig", "Klaar"], "Wacht"),
        ("german", ["Neu", "In Arbeit", "Fertig"], "Wartet"),
    ];
    let texts = languages.map(|(language, [open, busy, done], _)| {
        format!(
            r#"{language} : Texts
{language} =
    {{ yes = "{language} yes"
    , status =
        \status ->
            case status of
                Open ->
                    "{open}"

                InProgress ->
                    "{busy}"

                Closed ->
                    "{done}"
    }}
"#
        )
    });
    let head = r#"import Ticket exposing (Status(..))


type alias Texts =
    { yes : String, status : Status -> String }


"#;
    of.add_module("Texts", &format!("{head}{}", texts.join("\n\n")));
    let asked = of.add_variant("OnHold", json!({}));

    let of_texts = r"(?m)^\[(\d+)\] (english|french|dutch|german)\b(.*)$";
    let of_texts = Regex::new(of_texts).unwrap();
    let questions = of_texts.captures_iter(&asked).map(|it| it.extract().1);
    let questions: Vec<[&str; 3]> = questions.collect();
    let names = languages.map(|(language, ..)| language);
    let asked_of: Vec<&str> = questions.iter().map(|[_, name, _]| *name).collect();
    assert_eq!(asked_of, names);
    // The code is there once, and the title of each other one has its texts
    assert_eq!(questions[1][2], r#": "Ouvert", "En cours", "Fini""#);
    assert_holds(
        &asked,
        r#"
    , status =
        \status ->
            case status of
                Open ->
                    "Open"
"#,
    );
    let shown = "case status of\n                Open";
    assert_eq!(asked.matches(shown).count(), 1, "{asked}");

    let range = format!("{}-{}", questions[0][0], questions[3][0]);
    assert_holds(
        &asked,
        &format!(
            r#"- several with a code for each, in their order: "{range}": ["...", "...", ...]"#
        ),
    );
    let codes = languages.map(|(_, _, on_hold)| format!("\"{on_hold}\""));
    let two = json!({ &range: codes[..2] });
    let short = of.answer(with(answers_for(&asked), two));
    let miscounted = format!("[{range}] these are 4 question(s), with 2 code(s) for them");
    assert_holds(&short, &miscounted);
    assert_has(&of.answer(json!({ range: codes })), "^Written: ");
    let after = of.project.read("src/Texts.elm");
    for (language, _, on_hold) in languages {
        let start = after.find(&format!("\n{language} =")).unwrap();
        let own = after[start..].split("\n\n\n").next().unwrap();
        assert_holds(own, on_hold);
    }
    of.assert_builds();
}
