//! What the server offers: its options, its instructions, the tools that it lists and those
//! that go by an older name, and how it answers a call that makes no sense

use serde_json::{json, Value};

use crate::support::{
    assert_has, assert_lacks, assert_lines, cli, renaming, run, server, Answer, Client, Dir, Ran,
};

/// The tools that a server lists
fn tools_of(client: &Client) -> Vec<Value> {
    let listed = client.request("tools/list", json!({}));
    listed["result"]["tools"].as_array().unwrap().clone()
}

fn names_of(tools: &[Value]) -> Vec<&str> {
    let names = tools.iter().map(|tool| tool["name"].as_str().unwrap());
    names.collect()
}

fn description_of(tool: &Value) -> &str {
    tool["description"].as_str().unwrap()
}

/// Call a tool by its own name, whether the server lists it or not
#[track_caller]
fn call_by_name(client: &Client, tool: &str, arguments: Value) -> Answer {
    let call = json!({ "name": tool, "arguments": arguments });
    let said = client.request("tools/call", call);
    let text = said["result"]["content"][0]["text"].as_str();
    Answer {
        text: text.unwrap_or_else(|| panic!("{said}")).to_string(),
        is_error: said["result"]["isError"] == true,
    }
}

/// What a harness is told of the tool that only reads
fn reads() -> Value {
    json!({ "readOnlyHint": true, "destructiveHint": false, "openWorldHint": true })
}

#[test]
fn an_option_that_the_server_does_not_know_stops_it_with_the_usage_text() {
    let cases: [(&[&str], &str); 10] = [
        // A typo of --read-only must not start a server that offers every tool
        (
            &["--readonly"],
            r#"^Unknown option "--readonly"\n\nUsage: elm_lsp mcp \[options\]"#,
        ),
        (&["--http", "--stdio"], "^Choose either --http or --stdio"),
        (&["--http", "--port"], "^--port needs a value"),
        (&["--http", "--port", "seventy"], "^Invalid port: seventy"),
        (&["--http", "--port", "3333abc"], "^Invalid port: 3333abc"),
        (
            &["--build-memory", "much"],
            "^Invalid number of gigabytes: much",
        ),
        // An option in the place of a value must not be swallowed as the value, least of all
        // --read-only
        (&["--host", "--read-only"], "^--host needs a value"),
        (
            &["--http", "--port", "--read-only"],
            "^--port needs a value",
        ),
        // Over stdio these two would be ignored without a word
        (&["--port", "4000"], "^--port can only be used with --http"),
        (
            &["--stdio", "--host", "0.0.0.0", "--port", "4000"],
            "^--host and --port can only be used with --http",
        ),
    ];
    for (options, message) in cases {
        let ran = run(&mut server(options));
        assert_eq!((ran.code, ran.stdout.as_str()), (2, ""), "{options:?}");
        assert_has(&ran.stderr, message);
    }

    let help = run(&mut server(&["--help"]));
    assert_eq!(help.code, 0);
    assert_has(&help.stdout, r"^Usage: elm_lsp mcp \[options\]");
}

#[test]
fn a_server_for_elm_projects_only_ends_quietly_elsewhere() {
    let elsewhere = Dir::new();
    let mut server = server(&["--elm-projects-only"]);
    let ran = run(server.current_dir(elsewhere.root()));
    assert_eq!((ran.code, ran.stdout.as_str()), (0, ""));
}

#[test]
fn a_server_for_elm_projects_only_says_why_nobody_listens_over_http() {
    // Whoever typed the command needs to know
    let elsewhere = Dir::new();
    let mut server = server(&["--elm-projects-only", "--http"]);
    let reason = format!(
        "No server started: --elm-projects-only was given, and neither {} nor a direct child \
         of it holds an elm.json.\n",
        elsewhere.root().display()
    );
    let expected = Ran {
        code: 1,
        stdout: String::new(),
        stderr: reason,
    };
    assert_eq!(run(server.current_dir(elsewhere.root())), expected);
}

#[test]
fn a_server_for_elm_projects_only_serves_one_and_a_repository_that_holds_one() {
    let project = Dir::fixture();
    // elm.json one level down, as in repo/client/elm.json
    let below = Dir::copy_of("fixture", "client");
    let repository = below.root().parent().unwrap();
    for directory in [project.root(), repository] {
        let mut server = server(&["--elm-projects-only"]);
        let client = Client::start(server.current_dir(directory));
        assert_eq!(tools_of(&client).len(), 7);
    }
}

#[test]
fn the_server_says_at_the_start_how_its_tools_are_used_and_how_places_are_counted() {
    let elsewhere = Dir::new();
    let client = Client::of(elsewhere.root());
    let instructions = client.server["instructions"].as_str().unwrap();
    assert_has(instructions, "elm_rename");
    let tools = tools_of(&client);
    let query = tools.iter().find(|tool| tool["name"] == "elm_query");
    let query = description_of(query.unwrap());
    assert_has(query, "0-indexed");
    assert_has(query, "UTF-8");
    let help = client.call("elm_query", json!({ "action": "help" }));
    assert_has(&help.done(), "0-indexed");
}

#[test]
fn every_tool_takes_a_path_that_tells_its_project() {
    // A call waits its turn among the calls for its project, which is found from one of these
    let paths = ["file_path", "new_path", "old_path"];
    let described = cli(&["tools", "--json"]).stdout;
    let described: Vec<Value> = serde_json::from_str(&described).unwrap();
    for tool in described {
        let parameters = tool["parameters"].as_array().unwrap();
        let mut names = parameters.iter().map(|one| one["name"].as_str().unwrap());
        assert!(names.any(|name| paths.contains(&name)), "{tool}");
    }
}

#[test]
fn seven_tools_are_listed_in_few_words() {
    let project = Dir::fixture();
    let client = Client::of(project.root());
    let mut listed = client.request("tools/list", json!({}));
    let listed = listed["result"].take();
    let tools = listed["tools"].as_array().unwrap();
    let names = [
        "elm_rename",
        "elm_move_function",
        "elm_add_variant",
        "elm_remove_variant",
        "elm_remove_field",
        "elm_query",
        "elm_edit",
    ];
    assert_eq!(names_of(tools), names);
    // An agent reads all of this before its first call, whether it needs a tool or not
    let instructions = client.server["instructions"].as_str().unwrap();
    let text = listed.to_string();
    let bytes = text.len() + instructions.len();
    assert!(bytes <= 2900, "{bytes} bytes of tools and instructions");
    assert_lacks(&text, r"\$schema|additionalProperties|taskSupport");

    let [rename, .., query, edit] = &tools[..] else {
        panic!("{listed}")
    };
    assert_eq!(rename.get("annotations"), None);
    assert_eq!(query["annotations"], reads());
    assert_lacks(description_of(query), "dry_run");
    assert_eq!(edit["annotations"], json!({ "destructiveHint": false }));
}

#[test]
fn an_action_is_asked_for_by_its_name_with_its_arguments_in_params_or_beside_it() {
    let project = Dir::fixture();
    let client = Client::of(project.root());
    let types = project.path("src/Types.elm");
    let query = |arguments: Value| client.call("elm_query", arguments);

    // The tool that reads refuses to write, and says which one does
    let format = query(json!({ "action": "format", "file": types }));
    assert_has(&format.refused(), "call elm_edit");
    let diagram = json!({ "action": "erd", "file": types, "type": "User" });
    client.call("elm_edit", diagram).done();

    let all = query(json!({ "action": "help" })).done();
    assert_has(&all, "AddCodeWithImports");
    let of_one = json!({ "action": "add_variant" });
    let one = query(json!({ "action": "help", "params": of_one })).done();
    assert!(one.len() < all.len());

    let symbols = query(json!({ "action": "symbols", "params": { "file": types } }));
    assert!(!symbols.is_error);
    assert_has(&symbols.text, "Found 4 symbols");
    let beside = query(json!({ "action": "symbols", "file": types }));
    assert_eq!(beside, symbols);
}

#[test]
fn a_declaration_is_found_by_its_name_alone() {
    let project = Dir::fixture();
    let client = Client::of(project.root());
    let rename = |file: &str, old_name: &str, new_name: &str| {
        let file = project.path(file);
        let name = json!({ "file": file, "old_name": old_name, "new_name": new_name });
        client.call("elm_rename", name).done()
    };

    // The answer tells what is left of the name
    let renamed = rename("src/Utils.elm", "helper", "assist");
    assert_has(&renamed, "All Elm references updated");
    assert_has(&renamed, r#"Remaining "helper" in Elm files: 0\."#);
    assert_lines(&project.read("src/Utils.elm"), "assist name =");

    // A type, a variant and a field are told apart without a word about which it is
    let all = "src/AutoAll.elm";
    let text = "\
module AutoAll exposing (..)

type Color = Red | Blue

type alias Boxed = { weight : Int }
";
    project.write(all, text);
    rename(all, "Color", "Hue");
    rename(all, "Red", "Crimson");
    rename(all, "weight", "mass");
    assert_has(&project.read(all), r"type Hue = Crimson \| Blue");
    assert_has(&project.read(all), r"\{ mass : Int \}");

    // A place that is that of the module, which has the same name, does not mislead
    let same = "src/SameName.elm";
    let text = "\
module SameName exposing (SameName)

-- type SameName = Fake

type alias SameName =
    { count : Int }
";
    project.write(same, text);
    let new_name = json!({
        "file": project.path(same),
        "line": 0,
        "char": 7,
        "old_name": "SameName",
        "new_name": "SameNameNew",
        "kind": "type",
    });
    client.call("elm_rename", new_name).done();
    assert_lines(&project.read(same), "type alias SameNameNew =");

    // No branches are the same as none given: each case gets one with Debug.todo
    let variants = "src/TestRemoveVariant.elm";
    let archived = json!({
        "file": project.path(variants),
        "type": "Status",
        "variant": "Archived",
        "branches": [],
    });
    client.call("elm_add_variant", archived).done();
    assert_has(&project.read(variants), "Archived");
    let active = json!({ "file": project.path(variants), "name": "Active" });
    let removed = client.call("elm_remove_variant", active).done();
    assert_has(&removed, "Variant and matching/redundant branches removed");

    // A type whose name is on a line of its own
    let lines = "src/MultilineType.elm";
    let text = "\
module MultilineType exposing (Kind(..))

type
    Kind
    = Alpha
    | Beta
";
    project.write(lines, text);
    let alpha = json!({ "file": project.path(lines), "name": "Alpha" });
    client.call("elm_remove_variant", alpha).done();
    assert_lacks(&project.read(lines), "Alpha");

    let target = "src/MovedTarget.elm";
    project.write(target, "module MovedTarget exposing (..)\n");
    let (utils, to) = (project.path("src/Utils.elm"), project.path(target));
    let greet = json!({ "file": utils, "name": "greet", "target": to });
    client.call("elm_move_function", greet).done();
    assert_lines(&project.read(target), "greet user =");
}

#[test]
fn a_name_that_several_declarations_have_needs_a_type_or_a_kind() {
    let project = Dir::fixture();
    let client = Client::of(project.root());
    let rename = |arguments: Value| client.call("elm_rename", arguments);

    let records = "src/TwoRecords.elm";
    let text = "\
module TwoRecords exposing (..)

type alias First =
    { count : Int }

type alias Second =
    { count : String }

-- count in comment
readFirst : First -> Int
readFirst f =
    f.count
";
    project.write(records, text);
    let mut total = json!({
        "file": project.path(records),
        "old_name": "count",
        "new_name": "total",
        "kind": "field",
    });
    let either = rename(total.clone()).refused();
    assert_has(&either, r#"Pass type \("First" or "Second"\)"#);
    total["type"] = "First".into();
    let renamed = rename(total).done();
    assert_has(
        &renamed,
        r#"Untouched "count" in Elm files: \d+ unrelated symbol\(s\) in other scopes \(intentionally kept\); 1 comment\(s\) \(intentionally kept\)"#,
    );
    assert_lacks(&renamed, r"src/TwoRecords\.elm:7");
    let text = project.read(records);
    assert_has(&text, r"\{ total : Int \}");
    assert_has(&text, r"\{ count : String \}");

    // A type and its variant
    let both = "src/Ambig.elm";
    project.write(
        both,
        "module Ambig exposing (Box(..))\n\ntype Box = Box Int\n",
    );
    let mut name = json!({
        "file": project.path(both),
        "old_name": "Box",
        "new_name": "Crate",
    });
    let either = rename(name.clone()).refused();
    assert_has(&either, "Multiple declarations of 'Box'");
    name["kind"] = "type".into();
    rename(name).done();
    assert_lines(&project.read(both), "type Crate = Box Int");
}

#[test]
fn a_server_that_only_reads_lists_one_tool_and_refuses_every_change() {
    let project = Dir::fixture();
    let mut server = server(&["--read-only"]);
    let client = Client::start(server.current_dir(project.root()));
    let [types, utils, variants] = [
        "src/Types.elm",
        "src/Utils.elm",
        "src/TestRemoveVariant.elm",
    ]
    .map(|file| project.path(file));

    let tools = tools_of(&client);
    assert_eq!(names_of(&tools), ["elm_query"]);
    assert_eq!(tools[0]["annotations"], reads());
    assert_has(description_of(&tools[0]), "dry_run:true");

    let disabled = "disabled in --read-only mode";
    let assist = json!({ "file": utils, "old_name": "helper", "new_name": "assist" });
    let rename = client.call("elm_rename", assist);
    assert_has(&rename.refused(), disabled);
    let format = client.call("elm_edit", json!({ "action": "format", "file": utils }));
    assert_has(&format.refused(), disabled);
    // Before its arguments are checked
    let short = json!({ "action": "rename_function", "params": { "file": utils } });
    let rename = client.call("elm_query", short);
    assert_has(&rename.refused(), disabled);
    // The preview of a change is none
    let pending =
        json!({ "file": variants, "type": "Status", "variant": "Pending", "dry_run": true });
    let preview = json!({ "action": "add_variant", "params": pending });
    client.call("elm_query", preview).done();

    // The same goes for the tools that go by their own names
    let symbols = call_by_name(&client, "elm_symbols", json!({ "file_path": types }));
    assert_has(&symbols.done(), "Found 4 symbols");
    let name = json!({ "file_path": types, "field_name": "name", "type_name": "User" });
    let preview = call_by_name(&client, "elm_prepare_remove_field", name);
    assert_has(&preview.done(), r"\*\*Field:\*\* name");
    for tool in [
        "elm_format",
        "elm_rename_field",
        "elm_rename_function",
        "elm_apply_code_action",
        "elm_rename_file",
        "elm_generate_erd",
    ] {
        let change = call_by_name(&client, tool, json!({ "file_path": types }));
        assert_has(&change.refused(), disabled);
    }
}

#[test]
fn every_tool_is_called_by_its_own_name_though_few_are_listed() {
    let project = Dir::fixture();
    let client = Client::of(project.root());
    let [types, utils, main, variants] = [
        "src/Types.elm",
        "src/Utils.elm",
        "src/Main.elm",
        "src/TestRemoveVariant.elm",
    ]
    .map(|file| project.path(file));
    assert_eq!(tools_of(&client).len(), 7);
    let call = |tool: &str, arguments: Value| call_by_name(&client, tool, arguments).done();

    // Those that read
    call("elm_symbols", json!({ "file_path": types }));
    let default_user = json!({ "file_path": main, "line": 30, "character": 13 });
    let definition = call("elm_definition", default_user);
    assert_has(&definition, r"Types\.elm:12:0");
    let format_name = json!({ "file_path": utils, "line": 6, "character": 0 });
    let references = call("elm_references", format_name);
    assert_has(&references, r"Found \d+ references");
    call("elm_diagnostics", json!({ "file_path": main }));
    let mut start = json!({
        "file_path": main,
        "start_line": 0,
        "start_char": 0,
        "end_line": 0,
        "end_char": 0,
    });
    call("elm_code_actions", start.clone());
    let paused =
        json!({ "file_path": variants, "type_name": "Status", "new_variant_name": "Paused" });
    call("elm_prepare_add_variant", paused);
    let active = json!({ "file_path": variants, "variant_name": "Active" });
    call("elm_prepare_remove_variant", active);
    let name = json!({ "file_path": types, "field_name": "name", "type_name": "User" });
    call("elm_prepare_remove_field", name);
    let moved = json!({ "old_path": utils, "new_path": utils });
    call("elm_notify_file_changed", moved);

    // Those that write, which find a declaration without its place too
    let full_name = json!({
        "file_path": types,
        "old_name": "name",
        "newName": "fullName",
        "type_name": "User",
    });
    let renamed = call("elm_rename_field", full_name);
    assert_has(&renamed, r#"Renamed field "name" to "fullName""#);
    for (tool, file, from, to) in [
        ("elm_rename_function", &utils, "helper", "assist"),
        ("elm_rename_type", &types, "Guest", "Visitor"),
        ("elm_rename_variant", &variants, "Inactive", "Disabled"),
    ] {
        let name = json!({ "file_path": file, "old_name": from, "newName": to });
        call(tool, name);
    }
    call("elm_format", json!({ "file_path": types }));
    let user = json!({ "file_path": types, "type_name": "User" });
    call("elm_generate_erd", user);
    // This one says that there is no such action
    start["action_title"] = "NoSuchAction".into();
    let applied = call_by_name(&client, "elm_apply_code_action", start);
    assert_lacks(&applied.text, "Tool elm_apply_code_action not found");
    let helpers = json!({ "file_path": utils, "new_name": "Helpers.elm" });
    call("elm_rename_file", helpers);
    let helpers = project.path("src/Helpers.elm");
    let below = json!({ "file_path": helpers, "target_path": "src/Sub/Helpers.elm" });
    call("elm_move_file", below);
}

#[test]
fn a_request_that_cannot_be_carried_out_is_an_error_of_the_tool() {
    let (project, elsewhere) = (Dir::fixture(), Dir::new());
    let client = Client::of(project.root());
    elsewhere.write("Stray.elm", "module Stray exposing (x)\n");
    let stray = elsewhere.path("Stray.elm");
    let start = json!({ "file_path": stray, "line": 0, "character": 0 });
    let reason = format!("No elm.json found in the parent directories of {stray}");
    assert_eq!(client.call("elm_definition", start).refused(), reason);

    let [missing, directory] = ["src/Missing.elm", "src"].map(|path| project.path(path));
    for (tool, path, why) in [
        ("elm_symbols", &missing, "it does not exist"),
        ("elm_diagnostics", &missing, "it does not exist"),
        ("elm_symbols", &directory, "it is not a file"),
    ] {
        let refused = client.call(tool, json!({ "file_path": path })).refused();
        assert_eq!(refused, format!("Cannot read {path}: {why}"));
    }

    // Line 16 of Utils.elm has helper, which is not the function that is expected there
    let stale = renaming(project.root(), 16, "greet", "welcome");
    assert_has(
        &client.call("elm_rename_function", stale).refused(),
        "Safety check failed: Expected function 'greet' but found 'helper'",
    );

    // The server is told of a move to a place where no file is
    let nowhere = json!({ "old_path": stray, "new_path": project.path("src/Nowhere.elm") });
    let told = client.call("elm_notify_file_changed", nowhere).refused();
    assert_has(&told, "^Error: No such file or directory");
}

#[test]
fn a_call_that_makes_no_sense_is_an_error_of_the_tool() {
    let project = Dir::fixture();
    let client = Client::of(project.root());
    let types = project.path("src/Types.elm");
    let action = |action: &str, params: Value| {
        client.call("elm", json!({ "action": action, "params": params }))
    };

    let no_new_name =
        json!({ "file": types, "line": 0, "char": 0, "old_name": "x", "kind": "function" });
    assert_has(
        &action("rename", no_new_name).refused(),
        "Invalid arguments for elm_rename_function",
    );
    let between_lines = json!({ "file": types, "line": 1.5, "char": 0 });
    assert_has(
        &action("definition", between_lines).refused(),
        "Invalid input: expected int, received number",
    );
    let unknown = action("nope", json!({ "file": types }));
    assert_has(&unknown.refused(), r#"Unknown action "nope""#);
    let unknown = call_by_name(&client, "elm_nope", json!({}));
    assert_has(&unknown.refused(), "Tool elm_nope not found");
    let bare = client.request("tools/call", json!({ "name": "elm" }));
    assert_eq!(bare["result"]["isError"], true);
    let reason = bare["result"]["content"][0]["text"].as_str().unwrap();
    assert_has(reason, "Arguments must be an object");

    // An argument that the tool does not have is ignored
    let more = action("symbols", json!({ "file": types, "extra": 1 }));
    assert_eq!(more, action("symbols", json!({ "file": types })));
}

#[test]
fn a_rename_at_a_place_without_a_symbol_says_so() {
    let project = Dir::fixture();
    let client = Client::of(project.root());
    // Line 3 of Utils.elm is blank
    let blank = renaming(project.root(), 3, "helper", "assist");
    assert_has(
        &client.call("elm_rename_function", blank).refused(),
        "Position is not on a function",
    );
}

#[test]
fn an_answer_that_finds_nothing_is_a_result_and_no_error() {
    let project = Dir::fixture();
    let client = Client::of(project.root());
    // Line 1 of Main.elm is blank
    let main = project.path("src/Main.elm");
    let blank = json!({ "file_path": main, "line": 1, "character": 0 });
    let nothing = client.call("elm_definition", blank);
    assert_eq!(nothing.done(), "No definition found");
}
