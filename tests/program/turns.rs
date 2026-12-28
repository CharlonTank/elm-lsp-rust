//! The order in which calls run, those that are given up, and the end of the server

use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Lines, Read, Write};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};

use crate::support::{
    assert_has, assert_holds, assert_lacks, assert_lines, calling, end_of, first_on_path,
    initialize, install_tool, program, renaming, run, run_with, runs_until, send_signal, server,
    tell_to_end, wait_for, wait_until, Client, Dir, Ran, PATIENCE, PROGRAM,
};

/// What opens a session, and then some messages: each is a line
fn session(messages: &[Value]) -> String {
    let opened = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    let opening = [initialize("2025-11-25"), opened];
    let all = opening.iter().chain(messages);
    all.map(|message| format!("{message}\n")).collect()
}

/// The message that calls the tool which has all actions
fn action(id: u64, action: &str, params: Value) -> Value {
    calling(id, "elm", json!({ "action": action, "params": params }))
}

/// The id of a request, and the text of the answer to it
fn answer_in(line: &str) -> (u64, String) {
    let answer: Value = serde_json::from_str(line).unwrap();
    let text = answer["result"]["content"][0]["text"].as_str();
    let text = text.unwrap_or_default().to_string();
    (answer["id"].as_u64().unwrap(), text)
}

/// What the server answered to the request with an id before it ended
#[track_caller]
fn answer_to(id: u64, ran: &Ran) -> String {
    let mut answers = ran.stdout.lines().map(answer_in);
    let answer = answers.find(|(of, _)| *of == id);
    answer.unwrap_or_else(|| panic!("no answer to {id}")).1
}

/// The answers of a server, as they come out of it
struct Output(Lines<BufReader<ChildStdout>>);

impl Iterator for Output {
    type Item = (u64, String);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|line| answer_in(&line.unwrap()))
    }
}

/// Start a server and write some messages to it, whose answers come after that to the
/// message that opens the session
fn begun(server: &mut Command, messages: &[Value]) -> (Child, Output) {
    let server = server.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = server.stderr(Stdio::null()).spawn().unwrap();
    let input = child.stdin.as_mut().unwrap();
    input.write_all(session(messages).as_bytes()).unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    let mut answers = Output(output.lines());
    assert_eq!(answers.next().unwrap().0, 1);
    (child, answers)
}

/// Rename two functions of the fixture, by two paths to its root
fn rename_both(client: &Client, roots: [&Path; 2]) {
    let rename = |root: &Path, line: u32, old: &str, new: &str| {
        client.begin("elm_rename_function", renaming(root, line, old, new))
    };
    // Sent together, as a harness does when the model asks for two tool calls in one turn
    let calls = [
        rename(roots[0], 6, "formatName", "formatTheName"),
        rename(roots[1], 11, "greet", "welcome"),
    ];
    for call in calls {
        call.answer().done();
    }
}

/// The import in Main.elm that both renames change
const BOTH_IMPORTED: &str = "import Utils exposing (formatTheName, welcome)";

#[test]
fn two_calls_for_one_project_at_the_same_time_run_one_after_the_other() {
    let project = Dir::fixture();
    let client = Client::of(project.root());
    rename_both(&client, [project.root(); 2]);
    // Computed from the same text, the second rename would write its edits where the first
    // moved everything along
    assert_lines(&project.read("src/Main.elm"), BOTH_IMPORTED);
    let head = "module Utils exposing (formatTheName, helper, welcome)";
    assert_lines(&project.read("src/Utils.elm"), head);
}

#[test]
fn a_project_behind_a_link_takes_its_turn_with_the_same_project_under_its_own_path() {
    let (project, elsewhere) = (Dir::fixture(), Dir::new());
    let linked = elsewhere.root().join("linked");
    symlink(project.root(), &linked).unwrap();
    let client = Client::of(project.root());
    // The two spellings have an index each. What they write is the same files.
    rename_both(&client, [project.root(), &linked]);
    assert_lines(&project.read("src/Main.elm"), BOTH_IMPORTED);
}

#[test]
fn calls_that_read_are_answered_while_a_compiler_runs_and_a_refactoring_waits_for_its_end() {
    let (project, bin) = (Dir::fixture(), Dir::new());
    let done = bin.root().join("done");
    install_tool(bin.root(), "elm", &runs_until(&done));
    let main = json!({ "file_path": project.path("src/Main.elm") });
    let utils = json!({ "file_path": project.path("src/Utils.elm") });
    let rename = renaming(project.root(), 6, "formatName", "shout");
    let calls = [
        calling(2, "elm_diagnostics", main),
        calling(3, "elm_symbols", utils.clone()),
        calling(4, "elm_rename_function", rename),
        calling(5, "elm_symbols", utils),
    ];
    let mut server = server(&[]);
    let server = server.current_dir(project.root());
    let path = first_on_path(bin.root());
    let (_server, mut answers) = begun(server.env("PATH", path), &calls);
    let (first, text) = answers.next().unwrap();
    assert_eq!(first, 3);
    assert_has(&text, r"(?m)^formatName \(function\)");

    fs::write(&done, "").unwrap();
    let report = "No errors or warnings".to_string();
    assert_eq!(answers.next(), Some((2, report)));
    let (third, text) = answers.next().unwrap();
    assert_eq!(third, 4);
    assert_has(&text, r"Applied 6 edit\(s\)");
    let (last, text) = answers.next().unwrap();
    assert_eq!(last, 5);
    assert_has(&text, r"(?m)^shout \(function\)");
}

#[test]
fn calls_that_are_given_up_while_they_wait_change_no_file_and_start_no_program() {
    let (project, bin) = (Dir::fixture(), Dir::new());
    let [main, utils] = ["src/Main.elm", "src/Utils.elm"].map(|file| project.path(file));
    let [done, started] = ["done", "started"].map(|file| bin.root().join(file));
    let log = started.display();
    let elm = format!("echo \"elm make $2\" >> '{log}'\n{}", runs_until(&done));
    install_tool(bin.root(), "elm", &elm);
    let elm_format = format!("echo \"elm-format $2\" >> '{log}'");
    install_tool(bin.root(), "elm-format", &elm_format);
    let mut server = server(&[]);
    let server = server.current_dir(project.root());
    let client = Client::start(server.env("PATH", first_on_path(bin.root())));
    let before = project.sources();
    let begin = |tool: &str, file: &str| client.begin(tool, json!({ "file_path": file }));

    let report = begin("elm_diagnostics", &main);
    wait_for(&started);
    let verdict = begin("elm_diagnostics", &utils);
    let symbols = begin("elm_symbols", &utils);
    let new_name = json!({ "file": utils, "old_name": "formatName", "new_name": "shout" });
    let rename = client.begin("elm_rename", new_name);
    let format = begin("elm_format", &utils);
    // By then one of them waits for the compiler of the first call, and two for their turns
    symbols.answer();
    for call in [verdict, rename, format] {
        assert!(!call.is_answered());
        call.cancel();
    }
    // The server takes messages in their order, so it knows of that once it answers this one
    client.request("ping", json!({}));

    fs::write(&done, "").unwrap();
    assert_eq!(report.answer().text, "No errors or warnings");
    // The turn of this call comes after theirs
    let symbols = begin("elm_symbols", &utils).answer();
    assert_has(&symbols.text, r"(?m)^formatName \(function\)");
    assert_eq!(project.sources(), before);
    let ran = fs::read_to_string(&started).unwrap();
    assert_eq!(ran, format!("elm make {main}\n"));
}

#[test]
fn a_call_that_is_given_up_leaves_the_compiler_to_itself_and_lets_the_next_one_run() {
    let (project, bin) = (Dir::fixture(), Dir::new());
    let [done, started] = ["done", "started"].map(|file| bin.root().join(file));
    let elm = format!("touch '{}'\n{}", started.display(), runs_until(&done));
    install_tool(bin.root(), "elm", &elm);
    let mut server = server(&[]);
    let server = server.current_dir(project.root());
    let client = Client::start(server.env("PATH", first_on_path(bin.root())));
    let main = json!({ "file_path": project.path("src/Main.elm") });
    let report = client.begin("elm_diagnostics", main.clone());
    wait_for(&started);
    report.cancel();
    let renamed = client.rename_format_name(project.root(), "formatName", "shout");
    assert_has(&renamed.done(), r"Applied 6 edit\(s\)");
    // The next build waits for that compiler all the same
    let report = client.begin("elm_diagnostics", main);
    thread::sleep(Duration::from_millis(300));
    assert!(!report.is_answered());
    fs::write(&done, "").unwrap();
    assert_eq!(report.answer().text, "No errors or warnings");
}

#[test]
fn what_is_written_to_a_file_while_elm_format_reads_it_stays() {
    for is_given_up in [true, false] {
        let (project, bin) = (Dir::fixture(), Dir::new());
        let [done, started] = ["done", "started"].map(|file| bin.root().join(file));
        let path = first_on_path(bin.root());
        let real = "exec env PATH=\"${PATH#*:}\" elm-format \"$@\"";
        let slow = format!(
            "touch '{}'\n{}\n{real}",
            started.display(),
            runs_until(&done)
        );
        install_tool(bin.root(), "elm-format", &slow);
        let mut server = server(&[]);
        let client = Client::start(server.current_dir(project.root()).env("PATH", path));
        let utils = json!({ "file_path": project.path("src/Utils.elm") });
        let format = client.begin("elm_format", utils.clone());
        wait_for(&started);
        let before = project.read("src/Utils.elm");
        let with = |mine: &str| format!("{before}\n\nmine =\n{mine}1\n");
        project.write("src/Utils.elm", with("  "));
        if is_given_up {
            format.cancel();
            client.request("ping", json!({}));
            fs::write(&done, "").unwrap();
            // Its turn comes after that
            client.call("elm_symbols", utils).done();
            assert_eq!(project.read("src/Utils.elm"), with("  "));
        } else {
            fs::write(&done, "").unwrap();
            let file = project.path("src/Utils.elm");
            let formatted = format!("Successfully formatted {file}");
            assert_eq!(format.answer().done(), formatted);
            assert_eq!(project.read("src/Utils.elm"), with("    "));
        }
    }
}

#[test]
fn two_servers_in_one_project_lose_nothing_that_the_other_one_writes() {
    const EACH: usize = 15;
    let numbers = |of: &'static str| (0..EACH).map(move |at| format!("{of}{at}"));
    let declare = |name: String| format!("\n\n{name} : Int\n{name} =\n    1\n");
    let declared: String = numbers("a").chain(numbers("b")).map(declare).collect();
    let text = format!("module Both exposing (..)\n{declared}");
    let project = Dir::with(&[("src/Both.elm", &text)]);
    let file = project.path("src/Both.elm");
    thread::scope(|scope| {
        for of in ["a", "b"] {
            let (project, file) = (&project, &file);
            scope.spawn(move || {
                let client = Client::of(project.root());
                for name in numbers(of) {
                    let new_name = format!("{name}Now");
                    let rename = json!({ "file": file, "old_name": name, "new_name": new_name });
                    // Each starts over by itself where the other one was faster, a few times
                    while client.call("elm_rename", rename.clone()).is_error {}
                }
            });
        }
    });
    let after = declared.replace(" :", "Now :").replace(" =", "Now =");
    assert_eq!(
        project.read("src/Both.elm"),
        format!("module Both exposing (..)\n{after}")
    );
}

#[test]
fn calls_that_arrive_in_one_write_take_their_turns_in_the_order_in_which_they_were_written() {
    let project = Dir::fixture();
    let utils = json!({ "file": project.path("src/Utils.elm") });
    // A refactoring with five arguments, then a call with one, which is checked sooner
    let rename = renaming(project.root(), 6, "formatName", "formatTheName");
    let calls = [
        action(2, "rename_function", rename),
        action(3, "symbols", utils),
    ];
    let mut server = server(&[]);
    let ran = run_with(server.current_dir(project.root()), &session(&calls));
    let symbols = answer_to(3, &ran);
    assert_has(&symbols, r"(?m)^formatTheName \(function\)");
    assert_lacks(&symbols, "(?m)^formatName ");
}

#[test]
fn requests_that_arrived_before_the_input_closed_are_answered() {
    let project = Dir::fixture();
    let rename = renaming(project.root(), 6, "formatName", "shout");
    // As from "cat requests | elm_lsp mcp": all are in the pipe, and it is closed behind them
    let requests = session(&[action(2, "rename_function", rename)]);
    let ran = run_with(server(&[]).current_dir(project.root()), &requests);
    assert_eq!(ran.code, 0);
    let answer = answer_to(2, &ran);
    assert_has(&answer, r"Applied 6 edit\(s\) in 2 file\(s\)");
    // The refactoring wrote every file before the server left
    assert_lines(&project.read("src/Utils.elm"), "shout name =");
    assert_holds(&project.read("src/Main.elm"), "shout model.user.name");
}

#[test]
fn a_call_that_was_given_up_does_not_keep_the_server_once_its_input_has_closed() {
    let (project, bin) = (Dir::fixture(), Dir::new());
    // A compiler that takes a second, so the call still runs when it is given up
    install_tool(bin.root(), "elm", "sleep 1");
    let main = json!({ "file": project.path("src/Main.elm") });
    let given_up = json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": 2, "reason": "the user pressed escape" },
    });
    let messages = session(&[action(2, "diagnostics", main), given_up]);
    let mut server = server(&[]);
    let path = format!("{}:/usr/bin:/bin", bin.root().display());
    let server = server.current_dir(project.root()).env("PATH", path);
    let begun = Instant::now();
    assert_eq!(run_with(server, &messages).code, 0);
    // It gets no answer, so waiting for one would last the full minute of grace
    let stayed = begun.elapsed();
    assert!(stayed < Duration::from_secs(20), "it stayed for {stayed:?}");
}

/// A server that has answered a call of its harness, which goes on
fn used() -> (Dir, Child, Output) {
    let project = Dir::fixture();
    let types = json!({ "file_path": project.path("src/Types.elm") });
    let mut server = server(&[]);
    let server = server.current_dir(project.root());
    let (child, mut answers) = begun(server, &[calling(2, "elm_symbols", types)]);
    assert_eq!(answers.next().unwrap().0, 2);
    (project, child, answers)
}

#[test]
fn the_server_ends_when_the_harness_closes_its_input() {
    let (_project, mut child, _answers) = used();
    drop(child.stdin.take());
    assert_eq!(end_of(&mut child).code(), Some(0));
}

#[test]
fn the_server_ends_when_the_harness_tells_it_to() {
    // The last of these comes when a terminal closes
    for signal in ["TERM", "INT", "HUP"] {
        let (_project, mut child, _answers) = used();
        send_signal(&child, signal);
        assert_eq!(end_of(&mut child).code(), Some(0), "{signal}");
    }
}

#[test]
fn a_server_that_was_started_to_outlive_its_terminal_does() {
    let project = Dir::fixture();
    let types = json!({ "file_path": project.path("src/Types.elm") });
    let mut shell = Command::new("sh");
    // As nohup does
    shell.args(["-c", "trap '' HUP; exec \"$0\" mcp", PROGRAM]);
    let shell = shell.current_dir(project.root());
    let (mut child, mut answers) = begun(shell, &[]);
    send_signal(&child, "HUP");
    let symbols = calling(2, "elm_symbols", types);
    writeln!(child.stdin.as_mut().unwrap(), "{symbols}").unwrap();
    assert_eq!(answers.next().unwrap().0, 2);
    tell_to_end(&child);
    assert_eq!(end_of(&mut child).code(), Some(0));
}

#[test]
fn the_server_ends_when_the_harness_is_gone_without_a_word() {
    let (_project, mut child, answers) = used();
    // Its end of the output is closed, and a request is still on its way
    drop(answers);
    let request = json!({ "jsonrpc": "2.0", "id": 99, "method": "tools/list" });
    writeln!(child.stdin.as_mut().unwrap(), "{request}").unwrap();
    assert_eq!(end_of(&mut child).code(), Some(0));
}

#[test]
fn a_server_that_is_told_to_end_finishes_what_runs_and_takes_no_other_call() {
    let (project, bin) = (Dir::fixture(), Dir::new());
    let [done, started] = ["done", "started"].map(|file| bin.root().join(file));
    let elm = format!("touch '{}'\n{}", started.display(), runs_until(&done));
    install_tool(bin.root(), "elm", &elm);
    let main = json!({ "file_path": project.path("src/Main.elm") });
    let utils = json!({ "file_path": project.path("src/Utils.elm") });
    let mut server = server(&[]);
    let server = server.current_dir(project.root());
    let server = server.env("PATH", first_on_path(bin.root()));
    let (mut child, mut answers) = begun(server, &[calling(2, "elm_diagnostics", main)]);
    wait_for(&started);

    tell_to_end(&child);
    let mut ids = 3..;
    // It hears of that beside its work, so a call or two can still come before
    wait_until("the refusal of a call", || {
        let id = ids.next().unwrap();
        let symbols = calling(id, "elm_symbols", utils.clone());
        writeln!(child.stdin.as_mut().unwrap(), "{symbols}").unwrap();
        let (of, text) = answers.next().unwrap();
        assert_eq!(of, id);
        text.starts_with("elm-lsp-rust is about to end, so this call did nothing.")
    });
    fs::write(&done, "").unwrap();
    let report = "No errors or warnings".to_string();
    assert_eq!(answers.next(), Some((2, report)));
    assert_eq!(end_of(&mut child).code(), Some(0));
}

/// A project with a pipe in the place of the diagram that a tool writes, and the arguments
/// for that. The pipe holds less than all of the diagram, so whoever writes it stays in the
/// middle until somebody reads it.
fn with_long_diagram() -> (Dir, String, Value) {
    let project = Dir::fixture();
    let fields: Vec<String> = (0..4000).map(|at| format!("field{at:04} : Int")).collect();
    let module = format!(
        "module Long exposing (..)\n\n\ntype alias Model =\n    {{ all : Long }}\n\n\ntype alias Long =\n    {{ {}\n    }}\n",
        fields.join("\n    , ")
    );
    project.write("src/Long.elm", &module);
    let pipe = project.path("erd.mmd");
    assert_eq!(run(Command::new("mkfifo").arg(&pipe)).code, 0);
    let diagram = json!({ "file_path": project.path("src/Long.elm"), "type_name": "Model" });
    (project, pipe, diagram)
}

/// Tell a program to end in the middle of the diagram, as a harness does that closes: once,
/// and again a moment later. Then read what it writes.
#[track_caller]
fn assert_written_whole(pipe: String, child: &mut Child) {
    let (opened, opening) = channel();
    // The two wait here for each other
    thread::spawn(move || opened.send(File::open(pipe).unwrap()));
    let mut pipe = opening.recv_timeout(PATIENCE).unwrap();
    for _ in 0..2 {
        tell_to_end(child);
        thread::sleep(Duration::from_millis(200));
    }
    assert!(child.try_wait().unwrap().is_none(), "it left");
    let mut diagram = String::new();
    pipe.read_to_string(&mut diagram).unwrap();
    assert_has(&diagram, r"^erDiagram\n[^}]* field3999\n    \}\n$");
}

#[test]
fn a_change_is_made_whole_however_often_the_server_is_told_to_end() {
    let (project, pipe, diagram) = with_long_diagram();
    let mut server = server(&[]);
    let calls = [calling(2, "elm_generate_erd", diagram)];
    let (mut child, _answers) = begun(server.current_dir(project.root()), &calls);
    assert_written_whole(pipe, &mut child);
    assert_eq!(end_of(&mut child).code(), Some(0));
}

#[test]
fn a_change_from_the_command_line_is_made_whole_when_that_is_told_to_end() {
    let (_project, pipe, diagram) = with_long_diagram();
    let mut command = program(&["elm_generate_erd", "--args", &diagram.to_string()]);
    let mut child = command.stdout(Stdio::null()).spawn().unwrap();
    assert_written_whole(pipe, &mut child);
    assert_eq!(end_of(&mut child).code(), Some(1));
}
