//! What elm_show answers: declarations with their types and their callers, the lines of a
//! file, those of the project that have a text, and what a file declares

use regex::Regex;
use serde_json::{json, Value};

use crate::asking::{assert_shorter, each, Asking, TICKET};
use crate::support::{assert_has, server, Answer, Client, Dir};

#[test]
fn a_declaration_is_shown_whole_with_its_types_and_its_callers() {
    let of = Asking::new();
    let file = of.project.path(TICKET);
    let show = |names: Value| of.show(json!({ "file": file, "names": names }));
    let shown = show(json!("label"));
    assert_has(
        &shown,
        r#"^src/Ticket\.elm:14\n\{-\| What a status is called\n-\}\nlabel : Status -> String\nlabel status =\n(?s:.*)"Closed"\n\nsrc/Ticket\.elm:4\ntype Status\n"#,
    );
    assert_has(
        &shown,
        r"\n\nUsed in 1 place\(s\):\nsrc/Page/Tickets\.elm\n  \d+ badge: \[ text \(Ticket\.label ticket\.status\) \]$",
    );

    let two = show(json!(["Page.Tickets.column", "Ticket"]));
    assert_has(
        &two,
        r"^src/Page/Tickets\.elm:\d+\ncolumn : Status -> List Ticket -> Html msg\n",
    );
    let heads = two.lines().filter(|line| *line == "type alias Ticket =");
    assert_eq!(heads.count(), 1, "{two}");
    // A type that the first answer has does not come again, unless somebody asks for it
    assert_has(
        &two,
        r"\n\nTypes that they name, which an earlier answer has and names shows again: Ticket\.Status$",
    );
    assert_has(&show(json!("Status")), r"^src/Ticket\.elm:4\ntype Status\n");

    // A name of a single other module needs no module in front, and those that nobody has
    // keep nothing back
    assert_has(
        &show(json!(["column", "color", "size"])),
        r"^src/Page/Tickets\.elm:\d+\ncolumn : (?s:.*)\n\nTicket declares no color, size\. It declares Status, .*\blabel\b.*$",
    );
}

#[test]
fn the_first_file_tells_the_project_and_later_a_name_in_it_is_enough() {
    let (project, elsewhere) = (Dir::copy_of("fixture-drafts", "app"), Dir::new());
    let client = Client::start(server(&["--ask"]).current_dir(elsewhere.root()));
    let show = |what: Value| client.call("elm_show", what);
    let refusal = |why: &str| Answer {
        text: why.to_string(),
        is_error: true,
    };
    assert_eq!(
        show(json!({ "uses": ["Status"] })),
        refusal("Give the absolute path of any file of the project, so that it is known")
    );
    let first = show(json!({ "file": project.path(TICKET), "names": "4" }));
    assert_has(&first.text, r"^src/Ticket\.elm:4\ntype Status$");

    assert_has(
        &show(json!({ "uses": "Status" })).text,
        r"^src/Ticket\.elm:4\ntype Status\n(?s:.*)\n\nStatus: used in \d+ place\(s\)",
    );
    assert_has(
        &show(json!({ "names": ["isClosed", "4-7", "Ticket:7"] })).text,
        r"^Lines need their module in front, as in Page\.Home:120-300\n\nsrc/Ticket\.elm:7\n    \| Closed\n\nsrc/Ticket\.elm:\d+\nisClosed : ",
    );
    assert_has(
        &show(json!({ "find": "in-progress" })).text,
        r"^1 line\(s\) in 1 file\(s\)\.\nsrc/Ticket\.elm\n",
    );
    assert_eq!(
        show(json!({})),
        refusal("Say what to show: file, names, uses or find")
    );

    let size = json!({ "file": "src/Page/New.elm", "source": "size : Int\nsize =\n    1" });
    let made = client.call("elm_change", json!({ "edits": [size] }));
    assert_has(
        &made.text,
        r"^Written: change src/Page/New\.elm, in 1 file\(s\)",
    );
    assert_has(
        &project.read("src/Page/New.elm"),
        r"^module Page\.New exposing \(size\)\n",
    );
}

#[test]
fn the_lines_of_a_file_and_those_of_the_project_that_have_a_text_are_shown() {
    let of = Asking::new();
    let file = of.project.path(TICKET);
    let show = |names: Value| of.show(json!({ "file": file, "names": names }));
    assert_eq!(
        show(json!("4-7")),
        "src/Ticket.elm:4\ntype Status\n    = Open\n    | InProgress\n    | Closed"
    );
    assert_has(
        &show(json!(["7", "column", "900-910"])),
        r"^src/Ticket\.elm:7\n    \| Closed\n\nsrc/Ticket\.elm has \d+ lines, and none of 900-910\n\nsrc/Page/Tickets\.elm:\d+\ncolumn : ",
    );

    // Lines of other files are named by their module or their path, and one that is not
    // there keeps nothing back
    let several = show(json!([
        "Page.Tickets:1-1",
        "src/Main.elm:1",
        "6-7",
        "Page.Ticket:3",
        "src/Mian.elm:3-4"
    ]));
    assert_has(
        &several,
        r"^src/Page/Tickets\.elm:1\nmodule Page\.Tickets exposing .*\n\nsrc/Main\.elm:1\nmodule Main exposing .*\n\nsrc/Ticket\.elm:6\n    \| InProgress\n    \| Closed\n\nThe project has no module Page\.Ticket\n\nThere is no file src/Mian\.elm$",
    );
    assert_eq!(
        show(json!("../../Secret.elm:1-9")),
        "There is no file ../../Secret.elm"
    );

    let find = |text: &str| of.show(json!({ "file": file, "find": text }));
    assert_eq!(
        find("in-progress|[Cc]alled"),
        "2 line(s) in 1 file(s).\nsrc/Ticket.elm\n  14: {-| What a status is called\n  40 fromString: \"in-progress\" ->"
    );
    let none = "No line of the project's Elm files has that.";
    assert_eq!(find("nowhere"), none);
    assert_has(
        &of.show(json!({ "file": file, "names": "7", "find": "isLive :" })),
        r"^src/Ticket\.elm:7\n    \| Closed\n\n1 line\(s\) in 1 file\(s\)\.\nsrc/Ticket\.elm\n  \d+: isLive : Ticket -> Bool$",
    );
    let half = json!({ "file": file, "find": "is(" });
    assert_has(
        &of.client.call("elm_show", half).refused(),
        r#"^"is\(" cannot be looked for\. "#,
    );

    // The text of a draft is not in the files, and no search finds it there
    let label = "label : Status -> Int\nlabel _ =\n    1234";
    of.edit(json!([{ "file": file, "source": label }]));
    assert_has(&find("1234"), "^No line ");
}

#[test]
fn what_is_too_long_for_one_answer_is_named_to_be_asked_for() {
    let of = Asking::new();
    let line = |name: &str, n: usize| format!(r#""line {n} of {name} with some more words in it""#);
    let long = |name: &str, lines: usize| {
        let lines = each(lines, "\n", |n| format!("    , {}", line(name, n)));
        format!("{name} : List String\n{name} =\n    [ \"first\"\n{lines}\n    ]\n")
    };
    let (longest, one, two) = (long("longest", 900), long("one", 420), long("two", 420));
    let file = of.add_module(
        "Long",
        &format!(
            r#"import Ticket


{longest}

{one}

{two}

last : Ticket.Status -> List String
last _ =
    longest ++ one
"#
        ),
    );
    let ticket = of.project.path(TICKET);
    let show = |names: Value| of.show(json!({ "file": file, "names": names }));

    // As many lines as there is room for, and where the others are
    let longest = show(json!("longest"));
    assert_shorter(&longest, 41_000);
    let more = r#"\n… \d+ more lines, which names: \["src/Long\.elm:(\d+)-(\d+)"\] shows\n"#;
    let more = Regex::new(more).unwrap().captures(&longest);
    let (_, [from, to]) = more.expect(&longest).extract();
    let rest = json!({ "file": ticket, "names": format!("src/Long.elm:{from}-{to}") });
    let shown = Regex::new(r#""line (\d+) of longest"#).unwrap();
    let last = shown.captures_iter(&longest).last().unwrap();
    let next = last[1].parse::<usize>().unwrap() + 1;
    assert_has(
        &of.show(rest),
        &format!(
            r#"^src/Long\.elm:{from}\n    , "line {next} of longest (?s:.*)"line 899 of longest (?s:.*)\n    \]$"#
        ),
    );

    let both = show(json!(["last", "one", "two"]));
    assert_has(
        &both,
        r"^src/Long\.elm:\d+\nlast : Ticket\.Status -> List String\n(?s:.*)\n\nToo long to show at once, so ask for these again: Long\.two$",
    );
    assert_has(&both, r"\nsrc/Ticket\.elm:4\ntype Status\n");
    assert_has(
        &show(json!(["10-500", "Long:600-1100", "Ticket:4-5", "one"])),
        r#"^src/Long\.elm:10\n(?s:.*)\n\nsrc/Ticket\.elm:4\ntype Status\n    = Open\n\nToo long to show at once, so ask for these again: "src/Long\.elm:600-1100"\n\nToo long to show at once, so ask for these again: Long\.one$"#,
    );

    // Lines that are alike but for their strings are one line, which says where the others
    // are
    let alike = of.show(json!({ "file": file, "find": "line [0-3] of" }));
    let all = ["longest", "one", "two"].into_iter();
    let all = all.flat_map(|name| (0..4).map(move |n| (name, n)));
    let others = all
        .skip(1)
        .map(|(name, n)| format!(r"\d+ {name} {}", line(name, n)));
    let others: Vec<String> = others.collect();
    assert_has(
        &alike,
        &format!(
            r"^12 line\(s\) in 1 file\(s\)\.\nsrc/Long\.elm\n  \d+ longest: , {}\n    and like it {}$",
            line("longest", 0),
            others.join(", ")
        ),
    );

    // The lines of the file that was named come first
    let values = each(900, "\n\n\n", |n| {
        format!("value{n} = -- one of the values, with some more words behind it\n    1")
    });
    let wide = of.add_module("Wide", &format!("import Ticket\n\n\n{values}\n"));
    let find = |file: &str, text: &str| of.show(json!({ "file": file, "find": text }));
    let found = find(&wide, "some more words behind|Ticket");
    assert_has(
        &found,
        r"^\d{3} line\(s\) in 5 file\(s\)\.\nsrc/Wide\.elm\n  3: import Ticket\n(?s:.*)\n  and \d+ more\nNot all lines are shown\. (?s:.*)\nMore are in src/Page/Tickets\.elm \(6\), src/\w+\.elm \(3\), src/\w+\.elm \(3\), src/Long\.elm \(\d\)$",
    );
    assert_shorter(&found, 21_000);
    // Of several things the one that is everywhere takes no room from the others
    assert_has(
        &find(&ticket, "some more words behind|Ticket"),
        r"\nsrc/Ticket\.elm\n(?s:.*)\nsrc/Wide\.elm\n  3: import Ticket\nIn too many lines to show\. .*\n- some more words behind: 900 line\(s\) in 1 file\(s\), src/Wide\.elm \(900\)$",
    );
    assert_has(
        &find(&ticket, "some more words behind"),
        r"^900 line\(s\) in 1 file\(s\)\.\nsrc/Wide\.elm\n(?:  \d+: value\d .*\n){4}  and 896 more\nNot all lines are shown\. ",
    );

    // A line is looked at by itself
    assert_eq!(
        find(&wide, r#""[^"]*nowhere[^"]*""#),
        "No line of the project's Elm files has that."
    );
}

#[test]
fn a_type_that_is_used_in_many_places_has_the_files_with_those() {
    let of = Asking::new();
    let file = of.project.path(TICKET);
    let show = |name: &str| of.show(json!({ "file": file, "names": name }));
    assert_has(
        &show("Status"),
        r"\nUsed in 22 place\(s\):\nsrc/Main\.elm\n  10 main: .* status = Ticket\.Open \} \]\n",
    );
    let many = each(70, "\n\n", |n| {
        let status = if n % 7 == 0 { "Open" } else { "Closed" };
        format!("is{n} =\n    (==) Ticket.{status}\n")
    });
    of.add_module("Many", &format!("import Ticket\n\n\n{many}"));
    assert_has(
        &show("Status"),
        r#"\nUsed in 92 place\(s\), which uses: \["Status"\] shows with the code around them: src/Many\.elm \(70\), src/Ticket\.elm \(\d+\), src/Page/Tickets\.elm \(\d+\), src/Main\.elm \(1\)\nIts variants: Closed \(\d+\), Open \(\d+\), InProgress \(\d+\)$"#,
    );
    assert_has(
        &show("Closed"),
        r#"\nClosed is used in \d+ place\(s\), which uses: \["Closed"\] shows with the code around them: src/Many\.elm \(60\), .*$"#,
    );
}

#[test]
fn a_long_type_that_a_declaration_names_is_named_with_its_length() {
    let of = Asking::new();
    let fields = each(50, "\n    , ", |n| format!("field{n} : Int"));
    let file = of.add_module(
        "Wide",
        &format!(
            r#"
type alias Wide =
    {{ {fields}
    }}


type alias Small =
    {{ wide : Wide }}


first : Small -> Wide -> Int
first small _ =
    small.wide.field0
"#
        ),
    );
    let show = |name: &str| of.show(json!({ "file": file, "names": name }));
    assert_eq!(
        show("first"),
        "\
src/Wide.elm:62
first : Small -> Wide -> Int
first small _ =
    small.wide.field0

src/Wide.elm:58 type alias Small = { wide : Wide }

Nothing else in the project uses it.

Types that they name, which names shows: Wide.Wide (52 lines)"
    );
    assert_has(
        &show("Wide"),
        r"^src/Wide\.elm:4\ntype alias Wide =\n(?s:.*), field49 : Int\n    \}\n\nUsed in 2 place\(s\):",
    );
}

#[test]
fn one_name_can_come_as_name_and_a_wrong_call_hears_in_a_few_words_what_is_wrong() {
    let of = Asking::new();
    let file = of.project.path(TICKET);
    assert_eq!(
        of.show(json!({ "file": file, "name": "isLive" })),
        of.show(json!({ "file": file, "names": ["isLive"] }))
    );
    for (names, words) in [
        (
            json!(3),
            r"Invalid arguments for elm_show: names: \S.{0,60}$",
        ),
        (json!("color"), r"^Ticket declares no color\. It declares "),
    ] {
        let wrong = json!({ "file": file, "names": names });
        assert_has(&of.client.call("elm_show", wrong).refused(), words);
    }
}

#[test]
fn without_names_a_file_is_shown_whole_and_a_long_one_by_what_it_declares() {
    let of = Asking::new();
    let show = |file: &str| of.show(json!({ "file": file }));
    assert_eq!(
        show(&of.project.path(TICKET)),
        format!("{TICKET}\n{}", of.before[TICKET])
    );

    let words = each(2_000, "\n", |n| format!("    , \"word {n}\""));
    let code = format!(
        r#"
type alias Word =
    String


{{-| All of them
-}}
words : List Word
words =
    [ ""
{words}
    ]


first default =
    List.head words
"#
    );
    let long = of.add_module("Long", &code);
    assert_eq!(
        show(&long),
        "\
src/Long.elm has 2018 lines and declares
  4-5 type alias Word
  10-2013 words : List Word
  2016-2017 first default

Ask for those to read by their names."
    );

    // Of thousands of declarations the names are enough to ask for one
    let values = each(1_500, "\n\n", |n| {
        format!("value{n} : Maybe String\nvalue{n} =\n    Nothing\n")
    });
    of.add_module("Long", &format!("\n{values}"));
    assert_has(
        &show(&long),
        r"^src/Long\.elm has 7502 lines and 1500 declarations\nvalue0, value1, .*, value1499\n\nAsk for those to read by their names\.$",
    );
}
