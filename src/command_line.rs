//! The command line: the tools for an agent or a script that has a shell and no client of
//! the Model Context Protocol, the server for one that has, and how to set that up

use serde::Serialize;
use serde_json::{Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::calls::{line_up, run_in_turn};
use crate::client::Client;
use crate::files;
use crate::guard;
use crate::harnesses;
use crate::mcp;
use crate::parallel::on_deep_stack;
use crate::programs::Programs;
use crate::service::{end_after, Call, Options, Service};
use crate::system::{is_program, when_told_to_end};
use crate::tools::shape::{problems_in, unknown_arguments, Arguments};
use crate::tools::{self, Tool};

/// What an agent should know of the tools, for a harness that reads skills
const SKILL: &str = include_str!("../skills/elm-refactoring/SKILL.md");

const PROJECT_TOOLS: &str = "--project-tools";

/// Why a command came to nothing
enum Failed {
    /// The command line makes no sense
    Mistake(String),
    /// The tool that it asked for did not do it
    Tool(String),
}

fn mistake<T>(reason: impl Into<String>) -> Result<T, Failed> {
    Err(Failed::Mistake(reason.into()))
}

/// Where this program is, by the name that it was called by: a link stays where an update puts
/// another program behind it. That can happen while this one runs, so the path is as it was at
/// the start.
pub(crate) fn own_path() -> &'static PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let called = std::env::args().next().unwrap_or_default();
        let path = match Path::new(&called).components().count() {
            0 | 1 => Programs::on_path(&called),
            _ => Some(files::absolute(&called)),
        };
        let path = path.filter(|path| is_program(path));
        let path = path.or_else(|| std::env::current_exe().ok());
        path.unwrap_or_else(|| PathBuf::from("elm_lsp"))
    })
}

/// The commands that are no tools. The usage says all that there is to know of them.
const OWN_COMMANDS: [&str; 5] = ["tools", "config", "skill", "doctor", "guard"];

fn usage(program: &str) -> String {
    format!(
        "Usage: {program} <command>

  mcp [<options>]              Serve the tools to a harness over MCP (mcp --help)
  tools [--json]               List the tools
  <tool> --<argument> <value>  Run one tool, for example:
                                 elm_references --file_path src/Main.elm --line 10 --character 4
  <tool> --args '<json>'       Run one tool with all arguments as a JSON object
  <tool> --help                Describe one tool and its arguments
  config [<harness>]           Show how to register the MCP server with a harness
  skill                        Print what an agent should know of the tools
  doctor                       Check that the programs are there which the tools use
  guard                        Refuse an edit of an Elm file by any other tool, as a hook of
                               Claude Code for a server with --ask

  --project-tools              With any tool: take the compiler and elm-format from the
                               project's node_modules/.bin when they are there. Only for
                               projects you trust.

The elm_ prefix of a tool name is optional. Lines and characters are 0-indexed, and a
character counts UTF-8 bytes on a line with non-ASCII text before it.
Exit status: 0 on success, 1 when the tool fails, 2 when the command line is wrong."
    )
}

#[derive(Serialize)]
struct Parameter<'t> {
    name: &'t str,
    #[serde(rename = "type")]
    kind: &'static str,
    required: bool,
    description: &'t str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Described<'t> {
    name: &'t str,
    description: &'t str,
    read_only: bool,
    parameters: Vec<Parameter<'t>>,
}

impl<'t> Described<'t> {
    fn of(tool: &'t Tool) -> Self {
        let parameters = tool.input.iter().map(|field| Parameter {
            name: field.name,
            kind: field.shape.kind(),
            required: field.is_required,
            description: &field.about,
        });
        Self {
            name: tool.name,
            description: &tool.description,
            read_only: tool.reads,
            parameters: parameters.collect(),
        }
    }

    fn as_help(&self) -> String {
        let parameters = self.parameters.iter().map(|it| {
            let optional = if it.required { "" } else { " (optional)" };
            let Parameter {
                name,
                kind,
                description,
                ..
            } = it;
            format!("\n  --{name} <{kind}>{optional}\n      {description}")
        });
        let parameters: String = parameters.collect();
        format!("{}: {}\n{parameters}", self.name, self.description)
    }
}

fn list(in_json: bool) -> String {
    let tools = tools::all();
    let described: Vec<Described> = tools.iter().map(Described::of).collect();
    if in_json {
        let text = serde_json::to_string_pretty(&described);
        return text.expect("nothing in it that JSON lacks");
    }
    let width = described
        .iter()
        .map(|tool| tool.name.len())
        .max()
        .unwrap_or(0);
    let lines = described
        .iter()
        .map(|tool| format!("{:width$}  {}", tool.name, tool.description));
    lines.collect::<Vec<_>>().join("\n")
}

fn config(program: &str, rest: &[String]) -> Result<String, Failed> {
    let known = harnesses::all();
    match rest.first().map(String::as_str) {
        None => {
            let width = known.iter().map(|(id, _)| id.len()).max().unwrap_or(0);
            let rows = known
                .iter()
                .map(|(id, name)| format!("\n  {id:width$}  {name}"));
            Ok(format!(
                "Usage: {program} config <harness>\n{}",
                rows.collect::<String>()
            ))
        }
        Some("--markdown") => Ok(harnesses::markdown()),
        Some(id) => harnesses::config(id, own_path()).ok_or_else(|| {
            let ids: Vec<&str> = known.iter().map(|(id, _)| *id).collect();
            Failed::Mistake(format!(
                "Unknown harness \"{id}\". Known: {}",
                ids.join(", ")
            ))
        }),
    }
}

/// What the tools use, and whether it is there. They go to a definition and refactor without
/// any other program.
fn doctor() -> String {
    let found = |names: &[&str]| names.iter().find_map(|name| Programs::on_path(name));
    let elsewhere = format!("in the project's node_modules/.bin with {PROJECT_TOOLS}");
    let other = |name: &str, names: &[&str], tool: &str| {
        let (state, what) = match found(names) {
            Some(path) => ("ok", path.display().to_string()),
            None => {
                let needed = format!("not on PATH. {tool} needs it there, or {elsewhere}.");
                ("warn", needed)
            }
        };
        (state, name.to_string(), what)
    };
    let (own, version) = (own_path().display(), env!("CARGO_PKG_VERSION"));
    let checks = [
        (
            "ok",
            "elm_lsp".to_string(),
            format!("{own}, version {version}"),
        ),
        other("elm compiler", &["lamdera", "elm"], "elm_diagnostics"),
        other("elm-format", &["elm-format"], "elm_format"),
    ];
    let width = checks
        .iter()
        .map(|(_, name, _)| name.len())
        .max()
        .unwrap_or(0);
    let lines = checks.map(|(state, name, what)| format!("{state:4}  {name:width$}  {what}"));
    lines.join("\n")
}

/// The value of an argument as a command line gives it
fn value(name: &str, kind: &str, given: &str) -> Result<Value, Failed> {
    match kind {
        // The shape of the argument reads the JSON of a list or an object from the text
        "string" | "string or json" => Ok(given.into()),
        "number" => {
            let is_count = !given.is_empty() && given.bytes().all(|digit| digit.is_ascii_digit());
            let number = given.parse::<u64>().ok().filter(|_| is_count);
            number.map(Value::from).ok_or_else(|| {
                Failed::Mistake(format!("--{name} takes a whole number, got \"{given}\""))
            })
        }
        _ => serde_json::from_str(given)
            .or_else(|_| mistake(format!("--{name} takes JSON, got \"{given}\""))),
    }
}

/// The arguments of a tool, as in --file_path src/Main.elm --line 3
fn arguments_of(tool: &Tool, given: &[String]) -> Result<Arguments, Failed> {
    let mut arguments = Map::new();
    let mut rest = given.iter();
    while let Some(flag) = rest.next() {
        let Some(name) = flag.strip_prefix("--") else {
            return mistake(format!("Expected --<argument>, got \"{flag}\""));
        };
        let Some(given) = rest.next() else {
            return mistake(format!("{flag} needs a value"));
        };
        if name == "args" {
            match value(name, "json", given)? {
                Value::Object(several) => arguments.extend(several),
                _ => return mistake("--args takes a JSON object"),
            }
            continue;
        }
        // --file-path names the same argument as --file_path
        let name = name.replace('-', "_");
        let Some(field) = tool.input.iter().find(|field| field.name == name) else {
            let names: Vec<&str> = tool.input.iter().map(|field| field.name).collect();
            let (tool, names) = (tool.name, names.join(", "));
            return mistake(format!("{tool} has no argument {flag}. It takes: {names}"));
        };
        let value = value(&name, field.shape.kind(), given)?;
        arguments.insert(name, value);
    }
    let problems = problems_in(&tool.input, &mut arguments).into_iter();
    let problems = problems.map(|(at, what)| format!("\n  {}: {what}", at.join(".")));
    let unknown = unknown_arguments(&tool.input, &arguments);
    let unknown = unknown.map(|what| format!("\n  arguments: {what}"));
    let problems: String = problems.chain(unknown).collect();
    match problems.is_empty() {
        true => Ok(arguments),
        false => mistake(format!("Invalid arguments for {}:{problems}", tool.name)),
    }
}

fn run_tool(
    program: &str,
    name: &str,
    rest: &[String],
    project_tools: bool,
) -> Result<String, Failed> {
    let tools = tools::all();
    let is_meant = |tool: &&Tool| tool.name == name || tool.name.strip_prefix("elm_") == Some(name);
    let Some(tool) = tools.iter().find(is_meant) else {
        return mistake(format!(
            "Unknown command \"{name}\". Run \"{program} tools\" to list the tools."
        ));
    };
    if rest.iter().any(|argument| argument == "--help") {
        return Ok(Described::of(tool).as_help());
    }
    let arguments = arguments_of(tool, rest)?;
    let here = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let arguments = Client::new(here).in_full(&tool.input, arguments, None);
    let service = Service::new(Options {
        project_tools,
        ends_with_the_call: true,
        ..Options::default()
    });
    let changes = Arc::clone(&service.changes);
    // It ends at once where the signals are not heard
    let _ = when_told_to_end(move || end_after(&changes, 1));
    let call = Call::default();
    let turn = line_up(&service, tool.reads, &arguments);
    let run = || run_in_turn(&service, &call, turn, |work| tool.run(work, &arguments));
    on_deep_stack(run).map_err(|failure| Failed::Tool(failure.to_string()))
}

fn answer(program: &str, arguments: &[String]) -> Result<String, Failed> {
    let project_tools = arguments.iter().any(|argument| argument == PROJECT_TOOLS);
    let rest = arguments
        .iter()
        .filter(|argument| *argument != PROJECT_TOOLS);
    let rest: Vec<String> = rest.cloned().collect();
    let Some((command, rest)) = rest.split_first() else {
        return Ok(usage(program));
    };
    let is_own = OWN_COMMANDS.contains(&command.as_str());
    if is_own && rest.iter().any(|argument| argument == "--help") {
        return Ok(usage(program));
    }
    match command.as_str() {
        "help" | "--help" | "-h" => Ok(usage(program)),
        "--version" => Ok(format!("elm_lsp {}", env!("CARGO_PKG_VERSION"))),
        "tools" => Ok(list(rest.iter().any(|argument| argument == "--json"))),
        "config" => config(program, rest),
        "skill" => Ok(SKILL.trim_end().to_string()),
        "doctor" => Ok(doctor()),
        "guard" => std::io::read_to_string(std::io::stdin())
            .map_err(|error| error.to_string())
            .and_then(|call| guard::answer(&call))
            .map_err(Failed::Tool),
        name => run_tool(program, name, rest, project_tools),
    }
}

/// Do what a command line says. The first of its words is how the program was called.
/// Returns the code that the program ends with.
pub fn run(line: &[String]) -> i32 {
    own_path();
    let program = line.first().map_or("elm_lsp", String::as_str);
    let arguments = line.get(1..).unwrap_or_default();
    if arguments.first().is_some_and(|command| command == "mcp") {
        return mcp::main(&arguments[1..]);
    }
    // Whoever reads this can stop at any time, as "head" does
    match answer(program, arguments) {
        Ok(text) => {
            if !text.is_empty() {
                let _ = writeln!(std::io::stdout(), "{text}");
            }
            0
        }
        Err(failed) => {
            let (text, code) = match failed {
                Failed::Tool(text) => (text, 1),
                Failed::Mistake(text) => (text, 2),
            };
            let _ = writeln!(std::io::stderr(), "{text}");
            code
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// What a command prints, or why it is a mistake
    fn told(line: &[&str]) -> Result<String, String> {
        let line: Vec<String> = line.iter().map(|word| word.to_string()).collect();
        answer("elm_lsp", &line).map_err(|failed| match failed {
            Failed::Mistake(reason) => reason,
            Failed::Tool(reason) => panic!("It ran: {reason}"),
        })
    }

    #[test]
    fn the_tools_are_listed_with_their_arguments() {
        let listed = told(&["tools"]).unwrap();
        assert_eq!(listed.lines().count(), 26);
        assert!(listed.contains("\nelm_references "), "{listed}");
        let described = told(&["tools", "--json"]).unwrap();
        let described: Vec<Value> = serde_json::from_str(&described).unwrap();
        let symbols = described
            .iter()
            .find(|tool| tool["name"] == "elm_symbols")
            .unwrap();
        assert_eq!(symbols["readOnly"], json!(true));
        assert_eq!(
            symbols["parameters"][0],
            json!({ "name": "file_path", "type": "string", "required": true, "description": "Path to the Elm file" })
        );
        let help = told(&["rename_function", "--help"]).unwrap();
        assert!(
            help.starts_with("elm_rename_function: Rename a function across the entire project."),
            "{help}"
        );
        assert!(help.contains("\n\n  --file_path <string>\n"), "{help}");
        assert!(
            help.contains("  --newName <string>\n      The new name for the function"),
            "{help}"
        );
        assert!(told(&["doctor"]).unwrap().starts_with("ok    elm_lsp"));
        assert!(told(&["skill"])
            .unwrap()
            .starts_with("---\nname: elm-refactoring\n"));
        assert!(told(&["config"])
            .unwrap()
            .contains("\n  codex        OpenAI Codex\n"));
        assert!(told(&[]).unwrap().starts_with("Usage: elm_lsp <command>\n"));
        for command in OWN_COMMANDS {
            assert_eq!(told(&[command, "--help"]).unwrap(), told(&[]).unwrap());
        }
    }

    #[test]
    fn a_command_line_that_makes_no_sense_says_why() {
        for (line, reason) in [
            (&["nope"][..], "Unknown command \"nope\". Run \"elm_lsp tools\" to list the tools."),
            (&["config", "emacs"], "Unknown harness \"emacs\". Known: claude-code, codex, "),
            (&["symbols", "--wat", "1"], "elm_symbols has no argument --wat. It takes: file_path, offset, limit"),
            (&["symbols", "src/Main.elm"], "Expected --<argument>, got \"src/Main.elm\""),
            (&["symbols", "--file_path"], "--file_path needs a value"),
            (&["definition", "--line", "x"], "--line takes a whole number, got \"x\""),
            (&["definition", "--line", "0x10"], "--line takes a whole number, got \"0x10\""),
            (&["definition", "--line", "+1"], "--line takes a whole number, got \"+1\""),
            (&["definition", "--character", "2.5"], "--character takes a whole number, got \"2.5\""),
            (
                &["definition", "--args", r#"{"file_path":"a.elm","line":-1,"character":2.5}"#],
                "Invalid arguments for elm_definition:\n  line: Too small: expected number to be >=0\n  character: Invalid input: expected int, received number",
            ),
            (
                &["definition", "--file-path", "a.elm"],
                "Invalid arguments for elm_definition:\n  line: Invalid input: expected number, received undefined\n  character: Invalid input: expected number, received undefined",
            ),
            (&["symbols", "--args", r#"{"file_path":"a","of":1}"#], "Invalid arguments for elm_symbols:\n  arguments: Unrecognized key: \"of\""),
            (&["symbols", "--args", "[1]"], "--args takes a JSON object"),
            (&["add_variant", "--branches", "{oops"], "--branches takes JSON, got \"{oops\""),
            (&["move_function", "--also", "greet"], "--also takes JSON, got \"greet\""),
        ] {
            let told = told(line).unwrap_err();
            assert!(told.starts_with(reason), "{line:?}\n{told}");
        }
    }
}
