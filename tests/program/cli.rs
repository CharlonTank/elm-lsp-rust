//! The command line, for agents and scripts without a client of the server

use serde_json::{json, Value};
use std::fs::{self, Permissions};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::process::Command;

use crate::asking::with;
use crate::support::{
    as_root, assert_has, assert_holds, cli, first_on_path, install_local_tool, install_tool,
    program, run, run_with, Dir, Ran, PROGRAM, REPO,
};

/// What a tool that fails leaves behind: one line for the agent, and no result
fn failed(line: String) -> Ran {
    Ran {
        code: 1,
        stdout: String::new(),
        stderr: line + "\n",
    }
}

#[test]
fn tools_are_listed_and_json_describes_their_arguments() {
    let listing = cli(&["tools"]);
    assert_eq!(listing.code, 0);
    assert_eq!(listing.stdout.lines().count(), 26);
    assert_has(
        &listing.stdout,
        r"(?m)^elm_references\s+Find all references to a symbol across the project\. For a record field",
    );

    let described = cli(&["tools", "--json"]).stdout;
    let described: Vec<Value> = serde_json::from_str(&described).unwrap();
    assert_eq!(described.len(), 26);
    let tool = |name: &str| described.iter().find(|tool| tool["name"] == name).unwrap();
    let parameter = |name: &str, kind: &str, required: bool, description: &str| json!({ "name": name, "type": kind, "required": required, "description": description });
    let (skipped, most) = (
        "Number of symbols to skip (default: 0)",
        "Maximum number of symbols to return (default: 50)",
    );
    let symbols = json!({
        "name": "elm_symbols",
        "description": "Get all symbols in an Elm file with optional pagination",
        "readOnly": true,
        "parameters": [
            parameter("file_path", "string", true, "Path to the Elm file"),
            parameter("offset", "number", false, skipped),
            parameter("limit", "number", false, most),
        ],
    });
    assert_eq!(*tool("elm_symbols"), symbols);
    let parameters = tool("elm_add_variant")["parameters"].as_array().unwrap();
    let branches = parameters.iter().find(|one| one["name"] == "branches");
    assert_eq!(branches.unwrap()["type"], "json");
}

#[test]
fn a_tool_runs_with_flags_and_prints_its_result() {
    let project = Dir::fixture();
    let main = project.path("src/Main.elm");
    let utils = project.path("src/Utils.elm");

    // The elm_ prefix is optional, and a relative path resolves against the working directory
    let place = [
        "--file_path",
        "src/Utils.elm",
        "--line",
        "6",
        "--character",
        "0",
    ];
    let mut references = program(&["references"]);
    let ran = run(references.args(place).current_dir(project.root()));
    // The declaration is one of them
    let told = format!(
        "Found 6 references:\n{main}:6:23\n{main}:51:36\n{utils}:1:23\n{utils}:6:0\n{utils}:7:0\n{utils}:18:4\n"
    );
    let expected = Ran {
        code: 0,
        stdout: told,
        stderr: String::new(),
    };
    assert_eq!(ran, expected);
}

#[test]
fn a_refactoring_writes_its_edits() {
    let (project, elsewhere) = (Dir::fixture(), Dir::new());
    let utils = project.path("src/Utils.elm");

    // --file-path and --file_path are the same argument
    let place = ["--file-path", &utils, "--line", "16", "--character", "0"];
    let names = ["--old_name", "helper", "--newName", "assist"];
    let mut rename = program(&["elm_rename_function"]);
    let rename = rename.args(place).args(names);
    let renamed = run(rename.current_dir(elsewhere.root()));
    assert_eq!(renamed.code, 0, "{}", renamed.stderr);
    assert_has(&renamed.stdout, r#"Renamed function "helper" to "assist""#);
    assert_has(&project.read("src/Utils.elm"), "(?m)^assist name =$");
}

#[test]
fn args_passes_what_flags_cannot_express() {
    let project = Dir::fixture();
    let main = project.path("src/Main.elm");
    let added = |name: &str, branches: Value| {
        let args = json!({
            "file_path": main,
            "type_name": "Msg",
            "new_variant_name": name,
            "branches": branches,
        });
        cli(&["elm_add_variant", "--args", &args.to_string()])
    };
    let reset = added("Reset", json!([{ "AddCode": "{ model | count = 0 }" }]));
    assert_eq!(reset.code, 0, "{}", reset.stderr);
    let text = project.read("src/Main.elm");
    assert_has(&text, r"Reset ->\n\s+\{ model \| count = 0 \}");

    // The same nested value as one flag
    let (of, branches) = (["--type_name", "Msg"], ["--branches", r#"["AddDebug"]"#]);
    let mut again = program(&["elm_add_variant", "--file_path", &main]);
    let again = again.args(of).args(["--new_variant_name", "Clear"]);
    let again = run(again.args(branches));
    assert_eq!(again.code, 0, "{}", again.stderr);
    let text = project.read("src/Main.elm");
    assert_has(&text, r"Clear ->\n\s+Debug\.todo");

    // A count of branches that does not fit changes nothing, and the answer lists the cases
    // that need one
    let miscounted = added("Halve", json!(["AddDebug", "AddDebug"]));
    assert_eq!(miscounted.code, 1);
    assert_has(
        &miscounted.stderr,
        r"^Cannot add variant 'Halve' to type 'Msg'\nReason: Wrong number of branches: got 2 but exactly 1 .*\n\nPrepare info \(casesNeedingBranch: 1\):\n  \[0\] Main: ",
    );
    assert_eq!(project.read("src/Main.elm"), text);
}

#[test]
fn a_change_of_a_field_or_of_arguments_tells_what_is_left_to_do() {
    let user = r#"module User exposing (..)


type alias User =
    { name : String, age : Int }


ann : User
ann =
    { name = "Ann" ++ "a", age = 3 }


greet : User -> String
greet user =
    user.name ++ "! " ++ user.name


isOld : Int -> User -> Bool
isOld least user =
    user.age >= least


old : List User -> List User
old users =
    List.filter (isOld 65) users
"#;
    let project = Dir::with(&[("src/User.elm", user)]);
    let call = |tool: &str, arguments: Value| {
        let file = json!({ "file_path": project.path("src/User.elm") });
        let ran = cli(&[tool, "--args", &with(file, arguments).to_string()]);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        ran.stdout
    };

    // The template has the parentheses already, and a line that reads the field twice is one
    let name = json!({ "type_name": "User", "field_name": "name" });
    let typed = json!({ "field_type": "Name", "values": { "_": "Name (_)" } });
    assert_eq!(
        call("elm_change_field", with(name.clone(), typed)),
        "Successfully: Changed field 'name' of 'User', with 1 value(s) of it\n\
         Applied 2 edit(s) in 1 file(s):\n  src/User.elm:5,10\n\
         Left to you:\n  - src/User.elm:15 reads it\n\
         Skip git diff/grep; run the compiler once.\n"
    );
    let text = project.read("src/User.elm");
    assert_holds(&text, "{ name : Name, age : Int }");
    assert_holds(&text, r#"{ name = Name ("Ann" ++ "a"), age = 3 }"#);

    let arguments = |given: Value| json!({ "function_name": "isOld", "arguments": given });
    let turned = arguments(json!(["user", "least"]));
    assert_eq!(
        call("elm_change_arguments", turned),
        "Successfully: Changed the arguments of 'isOld' and 1 use(s) of it\n\
         Applied 5 edit(s) in 1 file(s):\n  src/User.elm:18,19,25\n\
         Without all the arguments, so written as a function of their own:\n  \
         - src/User.elm:25 `List.filter (isOld 65) users`\n\
         Skip git diff/grep; run the compiler once and stop if it passes.\n"
    );
    let text = project.read("src/User.elm");
    assert_holds(&text, "List.filter (\\user -> isOld user 65) users");

    // What is so already is told, and not as a change
    let nothing = "There is nothing left to do for this";
    assert_eq!(
        call("elm_change_arguments", arguments(json!([1, 2]))),
        format!("{nothing}: change the arguments of isOld. No file was changed.\n")
    );
    assert_eq!(
        call(
            "elm_change_field",
            with(name, json!({ "field_type": "Name" }))
        ),
        format!("{nothing}: change field name of User. No file was changed.\n")
    );
    assert_eq!(project.read("src/User.elm"), text);
}

#[test]
fn a_name_or_code_needs_no_json_where_a_flag_takes_either() {
    let user = "module User exposing (..)\n\n\ntype alias User =\n    { name : String }\n\n\nann : User\nann =\n    { name = \"Ann\" }\n\n\nbob : User\nbob =\n    { name = \"Bob\" }\n";
    let project = Dir::with(&[("src/User.elm", user)]);
    let path = project.path("src/User.elm");
    for (index, (value, of_ann, of_bob)) in [
        ("Nothing", "Nothing", "Nothing"),
        ("[]", "[]", "[]"),
        ("\"\"", "\"\"", "\"\""),
        (r#"{ "ann": "[ 1 ]", "_": "[]" }"#, "[ 1 ]", "[]"),
    ]
    .into_iter()
    .enumerate()
    {
        let field = format!("field{index}");
        let place = ["elm_add_field", "--file_path", &path, "--type_name", "User"];
        let what = [
            "--field_name",
            &field,
            "--field_type",
            "a",
            "--value",
            value,
        ];
        let added = cli(&[&place[..], &what].concat());
        assert_eq!(added.code, 0, "{}", added.stderr);
        let text = project.read("src/User.elm");
        for (name, code) in [("Ann", of_ann), ("Bob", of_bob)] {
            let record = text
                .lines()
                .find(|line| line.contains(&format!("{name:?}")));
            assert_holds(record.unwrap(), &format!("{field} = {code}"));
        }
    }

    let show = |names: &str| {
        let shown = cli(&["elm_show", "--file_path", &path, "--names", names]);
        assert_eq!(shown.code, 0, "{}", shown.stderr);
        shown.stdout
    };
    assert_holds(&show("ann"), "ann : User\n");
    let both = show(r#"["ann", "bob"]"#);
    for name in ["ann", "bob"] {
        assert_holds(&both, &format!("{name} : User\n"));
    }
}

#[test]
fn a_tool_that_fails_says_why_in_one_line() {
    let dir = Dir::new();
    dir.write("Stray.elm", "module Stray exposing (x)\n");
    let stray = dir.path("Stray.elm");
    let place = ["--line", "0", "--character", "0"];
    let mut outside = program(&["definition", "--file_path", &stray]);
    assert_eq!(
        run(outside.args(place)),
        failed(format!(
            "No elm.json found in the parent directories of {stray}"
        ))
    );

    // The most likely mistake from a shell is a mistyped path
    let symbols = |path: &str| cli(&["symbols", "--file_path", path]);
    let why_not = |path: &str, why: &str| failed(format!("Cannot read {path}: {why}"));
    let mistyped = dir.path("Starry.elm");
    assert_eq!(symbols(&mistyped), why_not(&mistyped, "it does not exist"));
    let directory = dir.path("");
    let directory = directory.trim_end_matches('/');
    assert_eq!(symbols(directory), why_not(directory, "it is not a file"));

    // A path that cannot be looked at, with the reason that the system gives
    let looped = dir.path("Loop.elm");
    symlink(&looped, &looped).unwrap();
    let why = "too many levels of symbolic links";
    assert_eq!(symbols(&looped), why_not(&looped, why));
    let long = dir.path(&format!("{}.elm", "A".repeat(296)));
    let format = cli(&["format", "--file_path", &long]);
    assert_eq!(format, why_not(&long, "file name too long"));
}

#[test]
fn a_file_below_a_directory_without_search_permission_is_told_as_such() {
    if as_root() {
        return;
    }
    let dir = Dir::new();
    dir.write("locked/Hidden.elm", "module Hidden exposing (x)\n");
    let (locked, hidden) = (dir.root().join("locked"), dir.path("locked/Hidden.elm"));
    let allow = |mode: u32| fs::set_permissions(&locked, Permissions::from_mode(mode)).unwrap();
    allow(0o600);
    let denied = cli(&["symbols", "--file_path", &hidden]);
    // Searchable again, or the directory cannot be removed
    allow(0o755);
    assert_eq!(
        denied,
        failed(format!("Cannot read {hidden}: permission denied"))
    );
}

#[test]
fn project_tools_lets_the_tools_in_node_modules_run() {
    let (project, global) = (Dir::fixture(), Dir::new());
    let mark = r#"echo formatted > "$(dirname "$0")/ran"; cat"#;
    install_local_tool(project.root(), "elm-format", mark);
    install_tool(global.root(), "elm-format", "cat");
    let path = format!("{}:/usr/bin:/bin", global.root().display());
    let main = project.path("src/Main.elm");
    let format = |more: &[&str]| {
        let mut format = program(&["elm_format", "--file_path", &main]);
        run(format.args(more).env("PATH", &path)).code
    };

    assert_eq!(format(&[]), 0);
    assert!(!project.has("node_modules/.bin/ran"), "the global one ran");
    // The flag may stand before or after the command
    assert_eq!(format(&["--project-tools"]), 0);
    assert!(project.has("node_modules/.bin/ran"), "the project's ran");
}

#[test]
fn a_wrong_command_line_exits_2_and_says_what_is_wrong() {
    let place = |line: &'static str, character: &'static str| {
        let file = ["definition", "--file_path", "a.elm"];
        [&file[..], &["--line", line, "--character", character]].concat()
    };
    let cases: [(Vec<&str>, &str); 13] = [
        (vec!["nope"], r#"Unknown command "nope""#),
        (
            vec!["config", "emacs"],
            r#"Unknown harness "emacs"\. Known: claude-code, codex, "#,
        ),
        (
            vec!["symbols", "--wat", "1"],
            r"elm_symbols has no argument --wat\. It takes: file_path, offset, limit",
        ),
        (
            vec!["symbols", "src/Main.elm"],
            r#"Expected --<argument>, got "src/Main\.elm""#,
        ),
        (vec!["symbols", "--file_path"], "--file_path needs a value"),
        (place("x", "0"), r#"--line takes a whole number, got "x""#),
        // A number to some, 16 and 100
        (
            place("0x10", "0"),
            r#"--line takes a whole number, got "0x10""#,
        ),
        (
            place("1e2", "0"),
            r#"--line takes a whole number, got "1e2""#,
        ),
        (
            place("1", "2.5"),
            r#"--character takes a whole number, got "2\.5""#,
        ),
        (
            vec![
                "definition",
                "--args",
                r#"{"file_path":"a.elm","line":-1,"character":2.5}"#,
            ],
            r"Invalid arguments for elm_definition:\n  line: .*\n  character: Invalid input: expected int, received number",
        ),
        (
            vec!["definition", "--file_path", "a.elm"],
            r"Invalid arguments for elm_definition:\n  line: Invalid input: expected number, received undefined\n  character: Invalid input: expected number, received undefined",
        ),
        (
            vec!["symbols", "--args", "[1]"],
            "--args takes a JSON object",
        ),
        (
            vec!["add_variant", "--branches", "{oops"],
            "--branches takes JSON",
        ),
    ];
    for (arguments, message) in cases {
        let ran = cli(&arguments);
        assert_eq!((ran.code, ran.stdout.as_str()), (2, ""), "{arguments:?}");
        assert_has(&ran.stderr, message);
    }
}

#[test]
fn help_describes_the_commands_and_the_arguments_of_each_tool() {
    for arguments in [&[][..], &["--help"]] {
        let usage = cli(arguments);
        assert_eq!(usage.code, 0);
        let start = format!("Usage: {PROGRAM} <command>");
        assert!(usage.stdout.starts_with(&start), "{}", usage.stdout);
        assert_has(
            &usage.stdout,
            r"Lines and characters are 0-indexed, and a\s+character counts UTF-8 bytes on a line with non-ASCII text before it\.",
        );
    }

    let help = cli(&["rename_function", "--help"]);
    assert_eq!(help.code, 0);
    assert_has(
        &help.stdout,
        r"^elm_rename_function: Rename a function across the entire project\.",
    );
    assert_has(
        &help.stdout,
        r"--newName <string>\n\s+The new name for the function",
    );
    assert_has(
        &cli(&["definition", "--help"]).stdout,
        r"--character <number>\n\s+Character position \(0-indexed\), counted in UTF-8 bytes on a line with non-ASCII text before it",
    );
}

#[test]
fn doctor_tells_of_the_programs_that_the_tools_use() {
    let bin = Dir::new();
    install_tool(bin.root(), "lamdera", "exit 0");
    let ran = run(program(&["doctor"]).env("PATH", bin.root()));
    assert_eq!(ran.code, 0, "{}", ran.stdout);
    let lines: Vec<&str> = ran.stdout.lines().collect();
    let [own, compiler, format] = lines[..] else {
        panic!("{}", ran.stdout)
    };
    assert_has(
        own,
        r"^ok    elm_lsp       .*elm_lsp, version \d+\.\d+\.\d+$",
    );
    assert_eq!(
        compiler,
        format!("ok    elm compiler  {}", bin.path("lamdera"))
    );
    assert_has(
        format,
        r"^warn  elm-format    not on PATH\. elm_format needs it there, or in the project's node_modules",
    );
}

#[test]
fn a_harness_is_told_how_to_register_this_program() {
    let harnesses = cli(&["config"]);
    assert_eq!(harnesses.code, 0);
    assert_has(&harnesses.stdout, r"(?m)^  claude-code\s+Claude Code$");
    let codex = cli(&["config", "codex"]).stdout;
    assert_holds(
        &codex,
        &format!("command = \"{PROGRAM}\"\nargs = [\"mcp\"]"),
    );

    let skill = cli(&["skill"]).stdout;
    let source = fs::read_to_string(format!("{REPO}/skills/elm-refactoring/SKILL.md")).unwrap();
    assert_eq!(skill, source);
}

#[test]
fn guard_answers_a_call_that_edits_elm_code() {
    let project = Dir::with(&[]);
    let guard = |file: &str| {
        let call = json!({ "cwd": project.root(), "tool_input": { "file_path": file } });
        run_with(&mut program(&["guard"]), &call.to_string())
    };
    let refused = guard("src/Main.elm");
    assert_eq!(refused.code, 0);
    let refused: Value = serde_json::from_str(&refused.stdout).unwrap();
    let decision = &refused["hookSpecificOutput"]["permissionDecision"];
    assert_eq!(decision, "deny");
    let passed = guard("README.md");
    assert_eq!((passed.code, passed.stdout.as_str()), (0, ""));
}

#[test]
fn a_commit_waits_for_every_test() {
    let bin = Dir::new();
    let say = r#"echo "cargo $* in '$GIT_DIR'"; exit 3"#;
    install_tool(bin.root(), "cargo", say);
    let mut hook = Command::new(format!("{REPO}/scripts/pre-commit"));
    // Git says there which repository it works in, and the tests make some of their own
    hook.env("GIT_DIR", bin.path(".git"));
    let ran = run(hook.env("PATH", first_on_path(bin.root())));
    let expected = "cargo test --release --locked --workspace in ''\n";
    assert_eq!(ran.stdout, expected);
    assert_eq!(ran.code, 3);
}
