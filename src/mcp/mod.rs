//! The server that a harness speaks to, by the Model Context Protocol

use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

mod definitions;
mod http;
mod meaning;
mod options;
mod place;
mod stdio;

use crate::asking::tools as asking;
use crate::calls::{line_up, run_in_turn};
use crate::client::Client;
use crate::failure::Outcome;
use crate::files;
use crate::parallel::{locked, Tallied, Tally, STACK_SIZE};
use crate::service::{end_after, Call, Service};
use crate::system;
use crate::tools::shape::{problems_in, Arguments};
use crate::tools::work::Work;
use crate::tools::{self, Tool};
use crate::turns::Turn;
use definitions::Definition;
use meaning::{arguments_of, meaning_of, Meaning};
use options::Options;
use place::{is_found, Declaration};

/// The versions of the protocol that a client can ask for, the latest first
const VERSIONS: [&str; 5] = [
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

/// What JSON-RPC calls a method that there is not, parameters that are none, and a fault
/// of the server
const NO_METHOD: i32 = -32601;
const NO_PARAMETERS: i32 = -32602;
const FAULT: i32 = -32603;

/// How long the calls that run may take to end once the server is told to leave
const GRACE: Duration = Duration::from_secs(60);

/// How long the index of a project is kept that no call is for. That of a large one takes
/// hundreds of megabytes.
const INDEX_LIFE: Duration = Duration::from_secs(10 * 60);

/// How often the server looks after what it holds
const ROUND: Duration = Duration::from_secs(5);

pub(crate) struct Server {
    reads_only: bool,
    asks: bool,
    tools: Vec<Tool>,
    listed: Vec<Definition>,
    instructions: &'static str,
    service: Service,
    /// The calls that run now, and the answers that go out
    running: Arc<Tally>,
    is_leaving: AtomicBool,
}

/// A client with those of its calls that run, by the ids of its requests
pub(crate) struct Session {
    client: Client,
    calls: Mutex<HashMap<String, Arc<Call>>>,
}

impl Session {
    fn new() -> Self {
        let directory = std::env::current_dir();
        Self {
            client: Client::new(directory.unwrap_or_else(|_| PathBuf::from("/"))),
            calls: Mutex::default(),
        }
    }
}

/// What a message of a client comes to
enum Taken {
    /// Nothing is to be said to it
    Noted,
    Answer(String),
    Call(Pending),
}

/// A call of a tool that has its place among those of its project. It answers once the
/// tool has run, on whatever thread that is.
struct Pending {
    server: Arc<Server>,
    _running: Tallied,
    session: Arc<Session>,
    id: Value,
    call: Arc<Call>,
    turn: Option<Turn>,
    asked: Asked,
}

/// A tool with what it is called with
struct Asked {
    /// Its number among the tools of the server
    tool: usize,
    arguments: Arguments,
    declaration: Option<Declaration>,
}

#[derive(Serialize)]
struct Text {
    #[serde(rename = "type")]
    kind: &'static str,
    text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Said {
    content: [Text; 1],
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    is_error: bool,
}

impl From<Result<String, String>> for Said {
    fn from(said: Result<String, String>) -> Self {
        let is_error = said.is_err();
        let text = said.unwrap_or_else(|reason| reason);
        let kind = "text";
        Said {
            content: [Text { kind, text }],
            is_error,
        }
    }
}

/// The answer to a request, as the text of its JSON
fn result(id: &Value, result: impl Serialize) -> String {
    #[derive(Serialize)]
    struct Response<'i, R> {
        jsonrpc: &'static str,
        id: &'i Value,
        result: R,
    }
    let jsonrpc = "2.0";
    let response = Response {
        jsonrpc,
        id,
        result,
    };
    serde_json::to_string(&response).expect("nothing in it that JSON lacks")
}

fn error(id: &Value, code: i32, message: &str) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }).to_string()
}

/// Whether a value is a message of JSON-RPC
fn is_message(value: &Value) -> bool {
    let has = |name: &str| value.get(name).is_some();
    let is_id = |id: &Value| id.is_string() || id.is_i64() || id.is_u64();
    value.get("jsonrpc") == Some(&json!("2.0"))
        && value.get("id").is_none_or(is_id)
        && match value.get("method") {
            Some(method) => method.is_string() && value.get("params").is_none_or(Value::is_object),
            None => has("error") || has("result") && has("id"),
        }
}

impl Server {
    fn new(options: &Options) -> Self {
        let mut tools = tools::all();
        tools.push(tools::rename());
        tools.extend(asking::own());
        if options.asks {
            tools = tools.into_iter().map(asking::asking).collect();
        }
        let (listed, instructions) = match (options.reads_only, options.asks) {
            (true, _) => (definitions::reading(), definitions::INSTRUCTIONS_READ_ONLY),
            (_, true) => (definitions::asking(), definitions::INSTRUCTIONS_ASK),
            _ => (definitions::all(), definitions::INSTRUCTIONS),
        };
        Self {
            reads_only: options.reads_only,
            asks: options.asks,
            tools,
            listed,
            instructions,
            service: Service::new(options.service.clone()),
            running: Arc::default(),
            is_leaving: AtomicBool::new(false),
        }
    }

    /// Take a message of a client. The calls of tools get their places as they come, so
    /// messages are to be taken in their order.
    fn take(self: &Arc<Self>, session: &Arc<Session>, message: &Value) -> Taken {
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            // The answer to something that this server never asks
            return Taken::Noted;
        };
        let nothing = Value::Null;
        let given = message.get("params").unwrap_or(&nothing);
        let Some(id) = message.get("id") else {
            if method == "notifications/cancelled" {
                let calls = locked(&session.calls);
                let call = given
                    .get("requestId")
                    .and_then(|id| calls.get(&id.to_string()));
                call.inspect(|call| call.cancel());
            }
            return Taken::Noted;
        };
        Taken::Answer(match method {
            "initialize" => {
                let asked = given.get("protocolVersion").and_then(Value::as_str);
                let known = VERSIONS.iter().find(|version| Some(**version) == asked);
                let about = json!({
                    "protocolVersion": known.unwrap_or(&VERSIONS[0]),
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "elr", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": self.instructions,
                });
                result(id, about)
            }
            "ping" => result(id, json!({})),
            "tools/list" => {
                #[derive(Serialize)]
                struct Listed<'d> {
                    tools: &'d [Definition],
                }
                let tools = &self.listed;
                result(id, Listed { tools })
            }
            "tools/call" if self.is_leaving.load(Ordering::Relaxed) => {
                let ending = "elm-lsp-rust is about to end, so this call did nothing. Repeat it once the server runs again.";
                result(id, Said::from(Err(ending.to_string())))
            }
            "tools/call" => {
                let Some(name) = given.get("name").and_then(Value::as_str) else {
                    return Taken::Answer(error(id, NO_PARAMETERS, "Give the name of a tool"));
                };
                match self.asked(session, name, given.get("arguments")) {
                    Ok(Ok(asked)) => return Taken::Call(self.pending(session, id, asked)),
                    Ok(Err(help)) => result(id, Said::from(Ok(help))),
                    Err(reason) => result(id, Said::from(Err(reason))),
                }
            }
            _ => error(id, NO_METHOD, "Method not found"),
        })
    }

    /// What a client asks for: a call of a tool, or the help for one
    fn asked(
        &self,
        session: &Session,
        name: &str,
        given: Option<&Value>,
    ) -> Result<Result<Asked, String>, String> {
        if self.reads_only && name == "elm_edit" {
            return Err("Tool \"elm_edit\" is disabled in --read-only mode".to_string());
        }
        let numbers: Vec<usize> = (0..self.tools.len()).collect();
        let named = |name: &str| {
            numbers
                .iter()
                .find(|number| self.tools[**number].name == name)
        };
        let (number, action, given) = match meaning_of(name, given, self.reads_only, named)? {
            Meaning::Help(text) => return Ok(Err(text)),
            Meaning::Tool {
                tool,
                action,
                given,
            } => (*tool, action, given),
        };
        let tool = &self.tools[number];
        if self.reads_only && !tool.reads {
            return Err(format!(
                "Action \"{action}\" is disabled in --read-only mode"
            ));
        }
        if name == "elm_query" && !tool.reads {
            return Err(format!(
                "Action \"{action}\" edits files; call elm_edit (or its direct tool) instead of read-only elm_query"
            ));
        }
        let mut arguments = arguments_of(tool, &given);
        // The place can be left out that the name of the declaration tells
        let is_placed = |name: &str| !is_found(tool.name) || !["line", "character"].contains(&name);
        check(tool, &mut arguments, is_placed)?;
        let draft = arguments.get("draft").and_then(Value::as_str);
        let drafted = draft.and_then(|id| self.service.drafts.root_of(id));
        let arguments = session.client.in_full(&tool.input, arguments, drafted);
        Ok(Ok(Asked {
            tool: number,
            declaration: Declaration::of(tool.name, &arguments, &given),
            arguments,
        }))
    }

    fn pending(self: &Arc<Self>, session: &Arc<Session>, id: &Value, asked: Asked) -> Pending {
        let call = Arc::new(Call::of(&session.client.told));
        locked(&session.calls).insert(id.to_string(), Arc::clone(&call));
        let reads = self.tools[asked.tool].reads;
        Pending {
            turn: line_up(&self.service, reads, &asked.arguments),
            server: Arc::clone(self),
            _running: self.running.begin(),
            session: Arc::clone(session),
            id: id.clone(),
            call,
            asked,
        }
    }

    /// Leave once the calls that run have ended, or have had `GRACE` for it
    fn leave(&self) -> ! {
        self.is_leaving.store(true, Ordering::Relaxed);
        drop(self.running.wait(GRACE));
        end_after(&self.service.changes, 0)
    }

    /// Leave as whoever started the program wants it: once the calls that run have ended,
    /// or at once where it is told again
    fn told_to_leave(self: &Arc<Self>) {
        let server = Arc::clone(self);
        let is_told_again = self.is_leaving.swap(true, Ordering::Relaxed);
        if is_told_again || beside(move || server.leave()).is_err() {
            end_after(&self.service.changes, 0);
        }
    }

    /// Let go of what nobody has needed for some time
    fn tidy(&self) {
        if self.service.forget_after(INDEX_LIFE) {
            system::give_memory_back();
        }
    }
}

/// Check the arguments of a tool, but not whether those are missing that `must_be` lets go
fn check(
    tool: &Tool,
    arguments: &mut Arguments,
    must_be: impl Fn(&str) -> bool,
) -> Result<(), String> {
    let problems = problems_in(&tool.input, arguments).into_iter();
    let is_missing = |at: &[String]| at.len() == 1 && !arguments.contains_key(&at[0]);
    let problems = problems.filter(|(at, _)| !is_missing(at) || must_be(&at[0]));
    let problems = problems.map(|(at, what)| format!("{}: {what}", at.join(".")));
    let problems: Vec<String> = problems.collect();
    match problems.is_empty() {
        true => Ok(()),
        false => Err(format!(
            "Input validation error: Invalid arguments for {}: {}",
            tool.name,
            problems.join("; ")
        )),
    }
}

impl Asked {
    fn run(&self, tool: &Tool, work: &Work, asks: bool) -> Outcome<String> {
        let run = |work: &Work, given: &Arguments| self.run_with(tool, work, given);
        match asks {
            true => asking::run(tool, work, &self.arguments, run),
            false => run(work, &self.arguments),
        }
    }

    fn run_with(&self, tool: &Tool, work: &Work, given: &Arguments) -> Outcome<String> {
        let mut arguments = given.clone();
        if let Some(declaration) = &self.declaration {
            declaration.place(work, &mut arguments)?;
        }
        check(tool, &mut arguments, |_| true)?;
        let path = arguments.get("file_path").and_then(Value::as_str);
        let uri = path.and_then(|path| crate::project::uri_of(path.as_ref()).ok());
        if let (Some(uri), Some(about)) = (uri, tool.what_it_is_about(&arguments)) {
            locked(&work.call.told).works_on(&uri, &[about?]);
        }
        tool.run(work, &arguments)
    }
}

impl Pending {
    /// Run the call beside the rest and `send` its answer
    fn start(self, send: impl Fn(String) + Clone + Send + 'static) {
        let (id, answer) = (self.id.clone(), send.clone());
        if let Err(reason) = beside(move || self.run(answer)) {
            let reason = format!(
                "The call could not be started: {}",
                system::reason_of(&reason)
            );
            send(error(&id, FAULT, &reason));
        }
    }

    /// Run the call and `send` its answer. The client hears nothing of one that it has
    /// cancelled.
    fn run(mut self, send: impl FnOnce(String)) {
        let tool = &self.server.tools[self.asked.tool];
        let (service, turn) = (&self.server.service, self.turn.take());
        let asks = self.server.asks;
        let run = |work: &Work| self.asked.run(tool, work, asks);
        let said = run_in_turn(service, &self.call, turn, run);
        if self.call.is_cancelled() {
            return;
        }
        if let Ok(text) = &said {
            locked(&self.call.told).note(text);
        }
        let said = said.map_err(|failure| failure.to_string());
        send(result(&self.id, Said::from(said)));
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        locked(&self.session.calls).remove(&self.id.to_string());
    }
}

/// Do something beside the rest, with room for the recursion over a syntax tree
fn beside(work: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    let thread = thread::Builder::new().stack_size(STACK_SIZE);
    thread.spawn(work).map(|_| ())
}

/// The root of the Elm project in the working directory, or in a directory of that
fn project_here() -> Option<PathBuf> {
    let here = std::env::current_dir().ok()?;
    let is_project = |directory: &PathBuf| directory.join("elm.json").exists();
    if is_project(&here) {
        return Some(here);
    }
    let below = std::fs::read_dir(&here).ok()?.flatten();
    let mut below = below.map(|entry| entry.path());
    below.find(|path| path.is_dir() && is_project(path))
}

/// Serve as a command line says. Returns the code that the program ends with.
pub(crate) fn main(arguments: &[String]) -> i32 {
    let options = match Options::read(arguments, |name| std::env::var(name).ok()) {
        Ok(Some(options)) => options,
        Ok(None) => {
            println!("{}", options::usage());
            return 0;
        }
        Err(reason) => {
            eprintln!("{reason}\n\n{}", options::usage());
            return 2;
        }
    };
    let project = project_here();
    if options.needs_project && project.is_none() {
        if options.http.is_none() {
            return 0;
        }
        let here = std::env::current_dir().unwrap_or_default();
        eprintln!(
            "No server started: --elm-projects-only was given, and neither {} nor a direct child of it holds an elm.json.",
            here.display()
        );
        return 1;
    }

    let server = Arc::new(Server::new(&options));
    let leaving = Arc::clone(&server);
    if let Err(reason) = system::when_told_to_end(move || leaving.told_to_leave()) {
        // It ends at once then, whatever runs
        eprintln!(
            "The signals to end are not heard: {}",
            system::reason_of(&reason)
        );
    }
    match &options.http {
        Some(address) => {
            let reason = http::serve(&server, address);
            eprintln!("{reason}");
            1
        }
        None => {
            // The index is read in the background, so that the first call does not wait for
            // all of it
            if let Some(root) = project {
                let server = Arc::clone(&server);
                let _ = beside(move || {
                    let _ = server
                        .service
                        .project(&files::as_spelled(&root))
                        .sync(false);
                });
            }
            let looked_after = Arc::clone(&server);
            let _ = beside(move || loop {
                thread::sleep(ROUND);
                looked_after.tidy();
            });
            stdio::serve(&server)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{real_place, write};
    use tempfile::TempDir;

    fn server(reads_only: bool) -> (Arc<Server>, Arc<Session>) {
        let options = Options {
            reads_only,
            ..Options::default()
        };
        (Arc::new(Server::new(&options)), Arc::new(Session::new()))
    }

    /// The answer to a request, once a call has run
    fn answer(taken: Taken) -> Option<Value> {
        let mut said = None;
        match taken {
            Taken::Noted => {}
            Taken::Answer(text) => said = Some(text),
            Taken::Call(pending) => pending.run(|text| said = Some(text)),
        }
        said.map(|text| serde_json::from_str(&text).unwrap())
    }

    fn text_of(answer: &Value) -> (&str, bool) {
        let result = &answer["result"];
        let text = result["content"][0]["text"].as_str().unwrap();
        (text, result["isError"] == json!(true))
    }

    #[test]
    fn a_message_is_told_from_other_json() {
        for text in [
            r#"{"jsonrpc":"2.0","method":"a"}"#,
            r#"{"jsonrpc":"2.0","method":"a","id":0,"params":{}}"#,
            r#"{"jsonrpc":"2.0","id":"b","result":{}}"#,
            r#"{"jsonrpc":"2.0","error":{}}"#,
        ] {
            assert!(is_message(&serde_json::from_str(text).unwrap()), "{text}");
        }
        for text in [
            r#"{"method":"a"}"#,
            r#"{"jsonrpc":"2.0","method":1}"#,
            r#"{"jsonrpc":"2.0","method":"a","id":null}"#,
            r#"{"jsonrpc":"2.0","method":"a","params":[]}"#,
            r#"{"jsonrpc":"2.0","result":{}}"#,
            r#"{"jsonrpc":"2.0"}"#,
            "[]",
            "1",
        ] {
            assert!(!is_message(&serde_json::from_str(text).unwrap()), "{text}");
        }
    }

    #[test]
    fn a_client_introduces_itself_and_hears_of_the_tools() {
        let (server, session) = server(false);
        let ask = |message: Value| answer(server.take(&session, &message));
        let hello = |version: &str| {
            let params = json!({ "protocolVersion": version });
            let said = ask(json!({ "id": 0, "method": "initialize", "params": params }));
            said.unwrap()["result"]["protocolVersion"].clone()
        };
        assert_eq!(hello("2025-03-26"), json!("2025-03-26"));
        assert_eq!(hello("1999-01-01"), json!("2025-11-25"));
        assert!(ask(json!({ "method": "notifications/initialized" })).is_none());
        assert!(ask(json!({ "id": 7, "result": {} })).is_none());
        assert_eq!(
            ask(json!({ "id": "a", "method": "ping" })),
            Some(json!({ "jsonrpc": "2.0", "id": "a", "result": {} }))
        );
        let listed = ask(json!({ "id": 1, "method": "tools/list" })).unwrap();
        let tools = listed["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 7);
        let none = ask(json!({ "id": 2, "method": "resources/list" })).unwrap();
        assert_eq!(none["error"]["code"], json!(-32601));
    }

    #[test]
    fn a_call_runs_a_tool_on_the_project_of_its_file() {
        let directory = TempDir::new().unwrap();
        let at = real_place(directory.path());
        let file = at.join("src/A.elm");
        write(&at.join("elm.json"), r#"{ "source-directories": ["src"] }"#);
        write(
            &file,
            "module A exposing (..)\n\n\none =\n    two\n\n\ntwo =\n    2\n",
        );
        let (server, session) = server(false);
        let call = |name: &str, given: Value| {
            let params = json!({ "name": name, "arguments": given });
            let message = json!({ "id": 1, "method": "tools/call", "params": params });
            answer(server.take(&session, &message)).unwrap()
        };
        let said = call(
            "elm_rename",
            json!({ "file": file, "old_name": "two", "new_name": "deux" }),
        );
        let (text, is_error) = text_of(&said);
        assert!(
            !is_error && text.starts_with("Renamed function \"two\" to \"deux\""),
            "{text}"
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "module A exposing (..)\n\n\none =\n    deux\n\n\ndeux =\n    2\n"
        );
        // The project is known by now
        let given = json!({ "action": "references", "file": "src/A.elm", "line": 7, "char": 0 });
        let said = call("elm_query", given);
        assert!(
            text_of(&said).0.starts_with("Found 2 references:"),
            "{said}"
        );

        for (name, given, reason) in [
            (
                "elm_rename",
                json!({ "file": file, "old_name": "three", "new_name": "trois" }),
                "Could not find declaration of 'three' in ",
            ),
            (
                "elm_rename",
                json!({ "file": file, "old_name": 3 }),
                "Input validation error: Invalid arguments for elm_rename: old_name: Invalid input: expected string, received number; newName: Invalid input: expected string, received undefined",
            ),
            (
                "elm_query",
                json!({ "action": "format", "file": file }),
                "Action \"format\" edits files; call elm_edit (or its direct tool) instead of read-only elm_query",
            ),
        ] {
            let said = call(name, given);
            let (text, is_error) = text_of(&said);
            assert!(is_error && text.starts_with(reason), "{text}");
        }
        assert_eq!(*server.running.wait(Duration::ZERO), 0);
        assert!(locked(&session.calls).is_empty());
    }

    #[test]
    fn a_call_that_is_cancelled_has_no_answer() {
        let (server, session) = server(true);
        let call = |name: &str, given: Value| {
            let params = json!({ "name": name, "arguments": given });
            let message = json!({ "id": 4, "method": "tools/call", "params": params });
            server.take(&session, &message)
        };
        let taken = call(
            "elm_query",
            json!({ "action": "symbols", "file": "/none/A.elm" }),
        );
        let cancel = json!({ "method": "notifications/cancelled", "params": { "requestId": 4 } });
        assert!(answer(server.take(&session, &cancel)).is_none());
        assert!(answer(taken).is_none());
        // A server that only reads has the same call for the preview of a change alone
        let said = answer(call(
            "elm_remove_field",
            json!({ "file": "A.elm", "name": "f" }),
        ))
        .unwrap();
        assert_eq!(
            text_of(&said),
            (
                "Action \"remove_field\" is disabled in --read-only mode",
                true
            )
        );
    }
}
