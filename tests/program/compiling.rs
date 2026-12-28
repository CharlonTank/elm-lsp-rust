//! The programs that run on behalf of a project: the compiler, whose verdict diagnostics tell,
//! and elm-format

use regex::Regex;
use serde_json::{json, Value};
use std::fs::File;
use std::os::unix::fs::symlink;
use std::slice::from_ref;

use crate::support::{
    assert_has, assert_holds, install_local_tool, install_tool, lamdera_elm_json, renaming, server,
    Answer, Client, Dir,
};

/// Where the system has its own programs, among which is no compiler
const SYSTEM: &str = "/usr/bin:/bin";

/// A directory with shell scripts that stand in for programs, by their names
fn programs(scripts: &[(&str, &str)]) -> Dir {
    let bin = Dir::new();
    for (name, script) in scripts {
        install_tool(bin.root(), name, script);
    }
    bin
}

/// A server in a directory, which looks for programs in `bin` first and then in the places
/// that `rest` lists
fn server_with(bin: &Dir, rest: &str, options: &[&str], directory: &Dir) -> Client {
    let path = format!("{}:{rest}", bin.root().display());
    let mut server = server(options);
    Client::start(server.current_dir(directory.root()).env("PATH", path))
}

fn diagnostics(client: &Client, file: &str) -> Answer {
    client.call("elm_diagnostics", json!({ "file_path": file }))
}

/// A problem in the report of a compiler
fn problem(title: &str, line: u32, message: &str) -> Value {
    let end = json!({ "line": line, "column": 7 });
    let region = json!({ "start": { "line": line, "column": 1 }, "end": end });
    json!({ "title": title, "region": region, "message": [message] })
}

/// What a report says of a file that the compiler rejects
fn rejected(path: &str, problems: &[Value]) -> Value {
    json!({ "path": path, "name": "Main", "problems": problems })
}

/// What a compiler prints that rejects some files, by their paths with their problems
fn report(files: &[(&str, Vec<Value>)]) -> String {
    let errors = files.iter().map(|(path, all)| rejected(path, all));
    let errors: Vec<Value> = errors.collect();
    json!({ "type": "compile-errors", "errors": errors }).to_string()
}

/// The script of a compiler that rejects every build with a report, where the shell puts in
/// what variables stand for
fn rejects_with(report: &str) -> String {
    format!("cat >&2 <<JSON\n{report}\nJSON\nexit 1")
}

/// The script of a compiler that rejects the file which it is given, with its own name as the
/// title of the one problem
fn compiler_named(name: &str) -> String {
    let ran = vec![problem(name, 3, "this compiler ran")];
    rejects_with(&report(&[("$2", ran)]))
}

/// The name of the compiler that builds a project, or whatever else diagnostics tell, for a
/// server with stand-ins for some
fn compiler_of(project: &Dir, options: &[&str], compilers: &[&str], rest: &str) -> String {
    let (bin, elsewhere) = (Dir::new(), Dir::new());
    for name in compilers {
        let script = compiler_named(&format!("GLOBAL {}", name.to_uppercase()));
        install_tool(bin.root(), name, &script);
    }
    let client = server_with(&bin, rest, options, &elsewhere);
    let said = diagnostics(&client, &project.path("src/Main.elm")).text;
    let named = Regex::new(r"^Line 3:1 - (.*)\n\nthis compiler ran$").unwrap();
    let name = named.captures(&said).map(|found| found[1].to_string());
    name.unwrap_or(said)
}

const BOTH: [&str; 2] = ["elm", "lamdera"];

fn path() -> String {
    std::env::var("PATH").unwrap()
}

#[test]
fn a_project_is_built_with_the_elm_in_its_node_modules_where_that_may_run() {
    let project = Dir::fixture();
    install_local_tool(project.root(), "elm", &compiler_named("PROJECT ELM"));
    let used = compiler_of(&project, &["--project-tools"], &BOTH, &path());
    assert_eq!(used, "PROJECT ELM");
}

#[test]
fn nothing_in_the_node_modules_of_a_project_runs_unless_it_may() {
    let project = Dir::fixture();
    let ran = project.path("project-tool-ran");
    for tool in ["elm", "lamdera", "elm-format"] {
        install_local_tool(project.root(), tool, &format!("echo {tool} >> '{ran}'"));
    }
    let bin = programs(&[("elm", "exit 0"), ("elm-format", "cat")]);
    let main = project.path("src/Main.elm");

    // The server that only reads is the one a harness may call without asking
    let reading = server_with(&bin, SYSTEM, &["--read-only"], &project);
    reading.assert_compiles(&main);
    let writing = server_with(&bin, SYSTEM, &[], &project);
    let format = writing.call("elm_format", json!({ "file_path": main }));
    format.done();
    assert!(!project.has("project-tool-ran"), "one of them ran");
}

#[test]
fn a_lamdera_project_is_built_with_lamdera_and_not_with_the_elm_in_its_node_modules() {
    let project = Dir::fixture();
    project.write("elm.json", lamdera_elm_json());
    install_local_tool(project.root(), "elm", &compiler_named("PROJECT ELM"));
    let used = compiler_of(&project, &[], &BOTH, &path());
    assert_eq!(used, "GLOBAL LAMDERA");
}

#[test]
fn lamdera_builds_an_elm_project_on_a_machine_without_elm() {
    let used = compiler_of(&Dir::fixture(), &[], &["lamdera"], SYSTEM);
    assert_eq!(used, "GLOBAL LAMDERA");
}

#[test]
fn diagnostics_fail_where_no_compiler_gave_a_verdict() {
    let project = Dir::fixture();
    let reason_with = |bin: &Dir| {
        let client = server_with(bin, SYSTEM, &[], &project);
        diagnostics(&client, &project.path("src/Main.elm")).refused()
    };
    // "No errors or warnings" here would send an agent on with a project nobody compiled
    assert_eq!(
        reason_with(&programs(&[])),
        "Could not run the Elm compiler: neither elm nor lamdera could be started. \
         Is one of them on PATH?"
    );
    let missing = "elm: Map.!: given key is not an element in the map";
    let fails = format!("echo '{missing}' >&2\nexit 1");
    assert_eq!(
        reason_with(&programs(&[("elm", &fails)])),
        format!("The compiler failed, and its report could not be read: {missing}")
    );
}

#[test]
fn a_tool_that_is_missing_from_path_points_at_the_copy_that_the_project_has() {
    let project = Dir::fixture();
    for tool in ["elm", "elm-format"] {
        install_local_tool(project.root(), tool, "exit 0");
    }
    let mut server = server(&[]);
    let client = Client::start(server.current_dir(project.root()).env("PATH", SYSTEM));
    let main = json!({ "file_path": project.path("src/Main.elm") });
    let bin = project.path("node_modules/.bin");
    let hint =
        |tool: &str| format!("This project has {tool} in {bin}. Pass --project-tools to use it.");
    let expected = format!(
        "Could not run the Elm compiler: neither elm nor lamdera could be started. \
         Is one of them on PATH? {}",
        hint("elm")
    );
    let report = client.call("elm_diagnostics", main.clone());
    assert_eq!(report.refused(), expected);
    let format = client.call("elm_format", main).refused();
    let expected = format!("elm-format is not on PATH. {}", hint("elm-format"));
    assert_eq!(format, expected);
}

#[test]
fn diagnostics_know_their_file_under_the_path_that_the_compiler_resolved() {
    let (project, links, elsewhere) = (Dir::fixture(), Dir::new(), Dir::new());
    symlink(project.root(), links.path("link")).unwrap();
    // A compiler that names the file by its resolved path, as elm does
    let resolved = r#"resolved="$(cd "$(dirname "$2")" && pwd -P)/$(basename "$2")""#;
    let naming_error = problem("NAMING ERROR", 3, "broken");
    let rejects = rejects_with(&report(&[("$resolved", vec![naming_error])]));
    let bin = programs(&[("elm", &format!("{resolved}\n{rejects}"))]);
    let client = server_with(&bin, SYSTEM, &[], &elsewhere);
    // Read as the error of another file, this would say that Main.elm itself is fine
    let report = diagnostics(&client, &links.path("link/src/Main.elm"));
    assert_eq!(report.done(), "Line 3:1 - NAMING ERROR\n\nbroken");
}

#[test]
fn diagnostics_say_when_the_errors_are_in_other_files() {
    let (project, bin) = (Dir::fixture(), Dir::new());
    let [main, types] = ["src/Main.elm", "src/Types.elm"].map(|file| project.path(file));
    // A compiler that fails with whatever report was written last
    let last = format!("cat '{}' >&2\nexit 1", bin.path("report.json"));
    install_tool(bin.root(), "elm", &last);
    let client = server_with(&bin, SYSTEM, &[], &project);
    let diagnostics_of = |file: &str, files: &[(&str, Vec<Value>)]| {
        bin.write("report.json", report(files));
        diagnostics(&client, file).done()
    };

    let in_types = (types.as_str(), vec![problem("NAMING ERROR", 3, "broken")]);
    assert_eq!(
        diagnostics_of(&main, from_ref(&in_types)),
        format!(
            "No errors in this file, but the project does not compile. \
             Errors in other files:\n  {types}:3 - NAMING ERROR"
        )
    );
    assert_eq!(
        diagnostics_of(&types, from_ref(&in_types)),
        "Line 3:1 - NAMING ERROR\n\nbroken"
    );
    let in_main = (main.as_str(), vec![problem("TYPE MISMATCH", 9, "broken")]);
    assert_eq!(
        diagnostics_of(&main, &[in_types, in_main]),
        format!(
            "Line 9:1 - TYPE MISMATCH\n\nbroken\n\n\
             Errors in other files:\n  {types}:3 - NAMING ERROR"
        )
    );

    // A long list is cut after 20 entries
    let many = (1..=23).map(|line| problem("NAMING ERROR", line, "broken"));
    let told = diagnostics_of(&main, &[(&types, many.collect())]);
    let lines: Vec<&str> = told.split('\n').collect();
    assert_eq!(lines.len(), 22);
    assert_eq!(lines[20], format!("  {types}:20 - NAMING ERROR"));
    assert_eq!(lines[21], "  ... and 3 more");
}

#[test]
fn only_diagnostics_run_the_compiler() {
    let project = Dir::fixture();
    // A compiler that records each build and finds nothing wrong. To ask it for its version
    // is no build.
    let runs = project.path("compiler-runs.log");
    let records = format!("if [ \"$1\" = make ]; then echo run >> '{runs}'; fi");
    for compiler in ["lamdera", "elm"] {
        install_local_tool(project.root(), compiler, &records);
    }
    let mut server = server(&["--project-tools"]);
    let client = Client::start(server.current_dir(project.root()));
    let utils = project.path("src/Utils.elm");

    // Navigation and a refactoring read and change files, which starts no build
    client.call("elm_symbols", json!({ "file_path": utils }));
    let format_name = json!({ "file_path": utils, "line": 6, "character": 0 });
    client.call("elm_references", format_name);
    let assist = renaming(project.root(), 16, "helper", "assist");
    client.call("elm_rename_function", assist).done();
    assert!(!project.has("compiler-runs.log"), "one of them ran it");

    client.assert_compiles(&utils);
    assert_eq!(project.read("compiler-runs.log"), "run\n");
}

#[test]
fn diagnostics_leave_the_project_to_the_compiler_which_needs_no_index_of_it() {
    let (project, elsewhere) = (Dir::fixture(), Dir::new());
    // No module imports this file, and no index is complete without it
    project.write("src/Stray.elm", [0xff]);
    let client = Client::of(elsewhere.root());
    let utils = project.path("src/Utils.elm");
    client.assert_compiles(&utils);
    let symbols = client.call("elm_symbols", json!({ "file_path": utils }));
    let stray = project.path("src/Stray.elm");
    let reason = format!("Cannot read {stray}: stream did not contain valid UTF-8.");
    assert_eq!(symbols.refused(), reason);
}

#[test]
fn tools_at_the_root_of_a_repository_are_found_from_the_project_inside_it() {
    let (project, elsewhere) = (Dir::copy_of("fixture", "client"), Dir::new());
    let repository = project.root().parent().unwrap();
    let records = r#"echo "$@" > "$(dirname "$0")/elm-format.called"; cat"#;
    install_local_tool(repository, "elm-format", records);
    let mut server = server(&["--project-tools"]);
    let client = Client::start(server.current_dir(elsewhere.root()));
    let main = project.path("src/Main.elm");
    let formatted = client.call("elm_format", json!({ "file_path": main }));
    assert_eq!(formatted.done(), format!("Successfully formatted {main}"));
    let called = project.read("../node_modules/.bin/elm-format.called");
    assert_eq!(called, "--stdin\n");
}

#[test]
fn elm_format_runs_in_a_server_whose_environment_has_options_for_the_compiler() {
    let project = Dir::fixture();
    project.write("src/Laid.elm", "module Laid exposing (..)\nx=1\n");
    let mut server = server(&[]);
    let server = server.current_dir(project.root()).env("GHCRTS", "-A32m");
    let file = project.path("src/Laid.elm");
    let formatted = Client::start(server).call("elm_format", json!({ "file_path": file }));
    assert_eq!(formatted.done(), format!("Successfully formatted {file}"));
    let laid_out = "module Laid exposing (..)\n\n\nx =\n    1\n";
    assert_eq!(project.read("src/Laid.elm"), laid_out);
}

#[test]
fn a_file_stays_as_it_is_where_elm_format_gives_no_other_text_for_it() {
    let project = Dir::fixture();
    project.write(
        "src/Broken.elm",
        "module Broken exposing (..)\n\n\nx =\n    (1\n",
    );
    let before = project.sources();
    let broken = project.path("src/Broken.elm");
    let format = |client: &Client| {
        let given = json!({ "file_path": broken });
        client.call("elm_format", given).refused()
    };
    assert_has(
        &format(&Client::of(project.root())),
        r"^Error formatting: Unable to parse file /.*/src/Broken\.elm:\d+:\d+ ",
    );
    let bin = programs(&[("elm-format", "exit 0")]);
    let silent = server_with(&bin, SYSTEM, &[], &project);
    let reason = "Error formatting: elm-format printed nothing";
    assert_eq!(format(&silent), reason);
    assert_eq!(project.sources(), before);
}

#[test]
fn elm_format_formats_an_elm_file_and_nothing_else() {
    let (project, elsewhere) = (Dir::fixture(), Dir::new());
    // Laid out in a way that elm-format changes
    let types = project.read("src/Types.elm");
    let types = types.replace("module Types exposing", "module  Types exposing");
    project.write("src/Types.elm", types);
    let note = |module: &str| format!("module  {module} exposing (x)\n\nx = 1\n");
    project.write("notes.txt", note("Notes"));
    let before = project.sources();
    let client = Client::of(project.root());
    let format = |path: &str| client.call("elm_format", json!({ "file_path": path }));

    // elm-format formats every .elm file below a directory
    let src = project.path("src");
    let reason = format!("Cannot read {src}: it is not a file");
    assert_eq!(format(&src).refused(), reason);
    assert_eq!(project.sources(), before);
    let notes = project.path("notes.txt");
    let reason = format!("Cannot format {notes}: the name of an Elm file ends in .elm");
    assert_eq!(format(&notes).refused(), reason);
    assert_eq!(project.read("notes.txt"), note("Notes"));
    // A value that begins with a dash is a path, and no option of elm-format
    let option = project.path("--help");
    let reason = format!("Cannot read {option}: it does not exist");
    assert_eq!(format("--help").refused(), reason);
    // So is the name of a file that begins with one
    project.write("-Dashed.elm", note("Dashed"));
    let dashed = project.path("-Dashed.elm");
    let formatted = format("-Dashed.elm").done();
    assert_eq!(formatted, format!("Successfully formatted {dashed}"));
    let text = project.read("-Dashed.elm");
    assert_has(&text, r"^module Dashed exposing \(x\)\n");
    // A lone Elm file needs no project around it
    elsewhere.write("Lone.elm", note("Lone"));
    let lone = elsewhere.path("Lone.elm");
    let formatted = format(&lone).done();
    assert_eq!(formatted, format!("Successfully formatted {lone}"));
    let text = elsewhere.read("Lone.elm");
    assert_has(&text, r"^module Lone exposing \(x\)\n");
}

#[test]
fn a_build_starts_only_while_the_machine_has_as_much_memory_as_the_server_was_told() {
    let project = Dir::fixture();
    let main = project.path("src/Main.elm");
    let server_from = |gigabytes: &str| {
        let mut server = server(&["--build-memory", gigabytes]);
        Client::start(server.current_dir(project.root()))
    };
    let short = server_from("1000000");
    assert_has(
        &diagnostics(&short, &main).refused(),
        r"^Not compiled: this machine has [\d.]+ GB of memory available, and the server starts the compiler from 1000000 GB on\. This says nothing about the code\.",
    );
    // What needs no compiler works as before
    let symbols = short.call("elm_symbols", json!({ "file_path": main }));
    symbols.done();
    diagnostics(&server_from("0.001"), &main).done();
}

/// What elm prints about a file of its cache that it cannot read, and the report of the build
/// below it
fn corrupt(file: &str) -> String {
    let report = r#"{"type":"error","path":null,"title":"CORRUPT CACHE","message":["Try deleting elm-stuff/"]}"#;
    format!("+----------\n|  Corrupt File: {file}\n+----------\n\n{report}")
}

#[test]
fn a_build_whose_compiler_finds_its_own_cache_locked_is_run_again_three_times_at_most() {
    let project = Dir::fixture();
    // The compiler leaves half of its cache behind, and every later one stumbles over that
    let cache = project.path("elm-stuff/0.19.1");
    let corrupt = corrupt(&format!("{cache}/i.dat"));
    let locked = "elm: elm-stuff/0.19.1/d.dat: openBinaryFile: resource busy (file is locked)";
    let diagnostics_after = |failures: usize| {
        let bin = Dir::new();
        let runs = bin.path("runs");
        let elm = format!(
            r#"echo run >> '{runs}'
[ ! -e '{cache}/d.dat' ] || {{ echo '{corrupt}' >&2; exit 1; }}
[ $(wc -l < '{runs}') -gt {failures} ] && exit 0
mkdir -p '{cache}'
echo > '{cache}/d.dat'
echo '{locked}' >&2
exit 1"#
        );
        install_tool(bin.root(), "elm", &elm);
        let client = server_with(&bin, SYSTEM, &[], &project);
        let said = diagnostics(&client, &project.path("src/Main.elm"));
        (said, bin.read("runs").lines().count())
    };

    let (said, runs) = diagnostics_after(2);
    assert_eq!(said.done(), "No errors or warnings");
    assert_eq!(runs, 3);
    let (said, runs) = diagnostics_after(3);
    assert_holds(&said.refused(), locked);
    assert_eq!(runs, 3);
}

#[test]
fn a_build_whose_compiler_crashes_is_run_again() {
    let project = Dir::fixture();
    // By itself, without a dump of its memory, and behind a script that starts it
    let by_itself = "{ prlimit --core=1 --pid $$ || ulimit -c 0; } 2>&-; kill -SEGV $$";
    for crash in [by_itself, "exit 139"] {
        let bin = Dir::new();
        let runs = bin.path("runs");
        let once = format!("[ $(wc -l < '{runs}') -gt 1 ] || {{ {crash}; }}");
        let elm = format!("echo run >> '{runs}'\n{once}");
        install_tool(bin.root(), "elm", &elm);
        let client = server_with(&bin, SYSTEM, &[], &project);
        client.assert_compiles(&project.path("src/Main.elm"));
        assert_eq!(bin.read("runs"), "run\nrun\n");
    }
}

#[test]
fn a_build_starts_over_where_a_compiler_that_was_stopped_left_half_of_its_cache() {
    let project = Dir::fixture();
    let client = Client::of(project.root());
    let main = project.path("src/Main.elm");
    client.assert_compiles(&main);
    // What another compiler keeps next to it is none of this one's
    let lamdera = "elm-stuff/lamdera-1.5.1-0.19.3/d.dat";
    project.write(lamdera, "");

    let interfaces = project.path("elm-stuff/0.19.1/i.dat");
    let interfaces = File::options().write(true).open(interfaces).unwrap();
    let length = interfaces.metadata().unwrap().len();
    interfaces.set_len(length / 2).unwrap();
    client.assert_compiles(&main);
    assert!(project.has(lamdera));
}

#[test]
fn a_cache_that_stays_corrupt_is_told_in_the_words_of_the_compiler() {
    let project = Dir::fixture();
    let stumbles = format!("echo '{}' >&2; exit 1", corrupt("i.dat"));
    let bin = programs(&[("elm", &stumbles)]);
    let client = server_with(&bin, SYSTEM, &[], &project);
    let said = diagnostics(&client, &project.path("src/Main.elm"));
    assert_has(&said.text, "CORRUPT CACHE: Try deleting elm-stuff/");
}
