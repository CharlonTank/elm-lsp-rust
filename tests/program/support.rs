//! What the tests share: directories and projects that they can change, clients that have a
//! server of their own, and stand-ins for the tools that the program runs

use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use walkdir::WalkDir;

/// The program as cargo built it for the tests
pub const PROGRAM: &str = env!("CARGO_BIN_EXE_elm_lsp");

/// The directory of the repository
pub const REPO: &str = env!("CARGO_MANIFEST_DIR");

/// How long a test waits for something before it fails. A build takes most of a minute on a
/// busy machine.
pub const PATIENCE: Duration = Duration::from_secs(240);

/// Wait until something is so
#[track_caller]
pub fn wait_until(what: &str, mut is_so: impl FnMut() -> bool) {
    let begun = Instant::now();
    while !is_so() {
        assert!(begun.elapsed() < PATIENCE, "waited in vain: {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Check that a text has what the expression describes, and show the text where it has not
#[track_caller]
pub fn assert_has(text: &str, expression: &str) {
    let is_there = Regex::new(expression).unwrap().is_match(text);
    assert!(is_there, "no {expression} in\n{text}");
}

#[track_caller]
pub fn assert_lacks(text: &str, expression: &str) {
    let is_there = Regex::new(expression).unwrap().is_match(text);
    assert!(!is_there, "{expression} is in\n{text}");
}

/// Check that a text has some code or words, as they are
#[track_caller]
pub fn assert_holds(text: &str, part: &str) {
    assert!(text.contains(part), "no\n{part}\nin\n{text}");
}

/// Check that a text has some lines, each of them whole
#[track_caller]
pub fn assert_lines(text: &str, lines: &str) {
    let is_there = format!("\n{text}\n").contains(&format!("\n{lines}\n"));
    assert!(is_there, "no\n{lines}\nin\n{text}");
}

/// The line and the character where some code stands first in a text, both counted from 0
#[track_caller]
pub fn place_of(text: &str, code: &str) -> (usize, usize) {
    assert_holds(text, code);
    let above = text.split(code).next().unwrap();
    let (line, start) = (above.matches('\n').count(), above.rfind('\n'));
    (line, above.len() - start.map_or(0, |end| end + 1))
}

/// A directory that is gone when the test ends
pub struct Dir {
    root: PathBuf,
    /// Removes the directory
    _kept: TempDir,
}

impl Dir {
    pub fn new() -> Self {
        let kept = tempfile::Builder::new()
            .prefix("elm-lsp-test-")
            .tempdir()
            .unwrap();
        // The server tells paths without the links in them, and macOS has its temporary
        // files behind one
        let root = kept.path().canonicalize().unwrap();
        Self { root, _kept: kept }
    }

    /// A copy of a project of tests/, in a directory called `name`
    pub fn copy_of(source: &str, name: &str) -> Self {
        let mut dir = Self::new();
        dir.root.push(name);
        let from = Path::new(REPO).join("tests").join(source);
        let entries = WalkDir::new(&from).into_iter();
        for entry in entries.filter_entry(|entry| entry.file_name() != "elm-stuff") {
            let entry = entry.unwrap();
            let to = dir.root.join(entry.path().strip_prefix(&from).unwrap());
            if entry.file_type().is_dir() {
                fs::create_dir_all(to).unwrap();
                continue;
            }
            fs::copy(entry.path(), &to).unwrap();
            // The program reads a file again while it is only moments old. The files of a
            // project rarely are, and neither are these with their old dates.
            let written = entry.metadata().unwrap().modified().unwrap();
            let copy = File::options().write(true).open(to).unwrap();
            copy.set_modified(written).unwrap();
        }
        dir
    }

    /// The project that most tests work on
    pub fn fixture() -> Self {
        Self::copy_of("fixture", "fixture")
    }

    /// A project of its own with these files, by their paths below its root
    pub fn with(files: &[(&str, &str)]) -> Self {
        let dir = Self::new();
        dir.write("elm.json", elm_json());
        for (path, text) in files {
            dir.write(path, text);
        }
        dir
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The whole path of a file, as a call names it and an answer tells it
    pub fn path(&self, path: &str) -> String {
        let path = self.root.join(path);
        path.to_str().unwrap().to_string()
    }

    #[track_caller]
    pub fn read(&self, path: &str) -> String {
        let text = fs::read_to_string(self.root.join(path));
        text.unwrap_or_else(|error| panic!("{path}: {error}"))
    }

    pub fn has(&self, path: &str) -> bool {
        self.root.join(path).exists()
    }

    /// Write a file, in directories that are made where there are none
    #[track_caller]
    pub fn write(&self, path: &str, text: impl AsRef<[u8]>) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// Put other code in the place of some that a file has
    #[track_caller]
    pub fn replace(&self, path: &str, code: &str, by: &str) {
        let text = self.read(path);
        assert_holds(&text, code);
        self.write(path, text.replacen(code, by, 1));
    }

    /// Have Main.elm import more modules, which a build of it then compiles too
    #[track_caller]
    pub fn import_in_main(&self, modules: &[&str]) {
        let imports = modules.iter().map(|name| format!("import {name}\n"));
        let imports = format!("import Browser\n{}", imports.collect::<String>());
        self.replace("src/Main.elm", "import Browser\n", &imports);
    }

    /// List one more directory of sources in elm.json
    pub fn add_source_directory(&self, directory: &str) {
        let mut elm_json: Value = serde_json::from_str(&self.read("elm.json")).unwrap();
        let listed = elm_json["source-directories"].as_array_mut().unwrap();
        listed.push(json!(directory));
        self.write("elm.json", elm_json.to_string());
    }

    /// The text of each Elm file below src/
    pub fn sources(&self) -> BTreeMap<String, String> {
        let entries = WalkDir::new(self.root.join("src")).into_iter();
        let paths = entries.map(|entry| entry.unwrap().into_path());
        let elm = paths.filter(|path| path.extension().is_some_and(|it| it == "elm"));
        let read = elm.map(|path| {
            let name = path.strip_prefix(&self.root).unwrap().to_str().unwrap();
            (name.to_string(), self.read(name))
        });
        read.collect()
    }
}

/// The elm.json of the project that most tests work on
pub fn elm_json() -> String {
    fs::read_to_string(Path::new(REPO).join("tests/fixture/elm.json")).unwrap()
}

/// The elm.json of a Lamdera project with the same packages
pub fn lamdera_elm_json() -> String {
    let mut elm_json: Value = serde_json::from_str(&elm_json()).unwrap();
    elm_json["dependencies"]["direct"]["lamdera/core"] = "1.0.0".into();
    elm_json.to_string()
}

/// What a program left behind
#[derive(Debug, PartialEq, Eq)]
pub struct Ran {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// A program that compiles, itself or through another one. Several tests do so at once, and
/// the compiler takes a gigabyte where nobody tells it to do with less.
pub fn frugal(program: &str) -> Command {
    static PACKAGES: Once = Once::new();
    PACKAGES.call_once(fetch_packages);
    with_little_memory(program)
}

fn with_little_memory(program: &str) -> Command {
    let mut command = Command::new(program);
    command.env("GHCRTS", "-N2 -A32m");
    command
}

/// Have elm fetch and build the packages of the projects here, which it keeps for all
/// projects. Compilers that do so at the same time get into each other's way.
fn fetch_packages() {
    let project = Dir::with(&[(
        "src/One.elm",
        "module One exposing (..)\n\n\none =\n    1\n",
    )]);
    let mut elm = with_little_memory("elm");
    let make = elm.args(["make", "src/One.elm", "--output=/dev/null"]);
    // The tests that need it say what is wrong with elm
    let _ = make.current_dir(project.root()).output();
}

/// The program with some arguments
pub fn program(arguments: &[&str]) -> Command {
    let mut command = frugal(PROGRAM);
    command.args(arguments);
    command
}

/// Run a program to its end. Its input gets a text, and is closed.
pub fn run_with(command: &mut Command, input: &str) -> Ran {
    let piped = command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = piped.stderr(Stdio::piped()).spawn().unwrap();
    // One that ends early leaves its input unread
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    let output = child.wait_with_output().unwrap();
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
    Ran {
        code: output.status.code().unwrap_or(-1),
        stdout: text(output.stdout),
        stderr: text(output.stderr),
    }
}

pub fn run(command: &mut Command) -> Ran {
    run_with(command, "")
}

/// Run the program from the command line, in the directory where the tests run
pub fn cli(arguments: &[&str]) -> Ran {
    run(&mut program(arguments))
}

/// Tell a program to end, as whoever has started it can at any time
pub fn tell_to_end(child: &Child) {
    send_signal(child, "TERM");
}

pub fn send_signal(child: &Child, name: &str) {
    let kill = format!("kill -{name} {}", child.id());
    assert_eq!(run(Command::new("sh").args(["-c", &kill])).code, 0);
}

/// How a program ends that is about to
#[track_caller]
pub fn end_of(child: &mut Child) -> ExitStatus {
    let mut ended = None;
    wait_until("the end of a program", || {
        ended = child.try_wait().unwrap();
        ended.is_some()
    });
    ended.unwrap()
}

/// Put a shell script called `name` into a directory of programs
pub fn install_tool(bin: &Path, name: &str, script: &str) {
    fs::create_dir_all(bin).unwrap();
    let path = bin.join(name);
    fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Put a shell script where npm puts the tools of a project
pub fn install_local_tool(project: &Path, name: &str, script: &str) {
    install_tool(&project.join("node_modules/.bin"), name, script);
}

/// The value of PATH with a directory of programs before all others
pub fn first_on_path(bin: &Path) -> String {
    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())
}

/// The shell script of a tool that runs until the file `done` is there. A test that fails
/// before it writes the file removes the directory at its end, and the tool ends with it.
pub fn runs_until(done: &Path) -> String {
    let (directory, done) = (done.parent().unwrap().display(), done.display());
    format!("while [ -d '{directory}' ] && ! [ -e '{done}' ]; do sleep 0.05; done")
}

/// Wait until a file is there, as the one by which such a tool tells that it runs
#[track_caller]
pub fn wait_for(file: &Path) {
    wait_until(&file.display().to_string(), || file.exists());
}

/// Whether root runs the tests, who reads and writes every file whatever its permissions say
pub fn as_root() -> bool {
    let is_root = unsafe { libc::geteuid() } == 0;
    if is_root {
        eprintln!("not tried: permissions do not hold root back");
    }
    is_root
}

/// Build some files of a project with elm, or the package that it is
pub fn elm_make(project: &Path, files: &[&str]) -> Ran {
    let mut left = 3;
    loop {
        let mut elm = frugal("elm");
        let elm = elm.arg("make").args(files).arg("--output=/dev/null");
        let ran = run(elm.current_dir(project));
        left -= 1;
        // On a busy machine a thread of elm can find a file of the cache locked by another
        // one, which says nothing about the code
        if left == 0 || !ran.stderr.contains("resource busy (file is locked)") {
            return ran;
        }
        let _ = fs::remove_dir_all(project.join("elm-stuff"));
    }
}

#[track_caller]
pub fn assert_builds(project: &Path, file: &str) {
    let ran = elm_make(project, &[file]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
}

/// What a tool answered
#[derive(Debug, PartialEq, Eq)]
pub struct Answer {
    pub text: String,
    pub is_error: bool,
}

impl Answer {
    /// The text of a call that did what it was asked for
    #[track_caller]
    pub fn done(self) -> String {
        assert!(!self.is_error, "{}", self.text);
        self.text
    }

    /// Why a call was refused
    #[track_caller]
    pub fn refused(self) -> String {
        assert!(self.is_error, "{}", self.text);
        self.text
    }
}

type Waiting = Arc<Mutex<HashMap<u64, Sender<Value>>>>;

/// A client of the Model Context Protocol, which has started a server for itself
pub struct Client {
    child: Child,
    input: Mutex<ChildStdin>,
    waiting: Waiting,
    last: AtomicU64,
    /// What the server said of itself
    pub server: Value,
}

/// A request that has not been answered yet
pub struct Pending<'c> {
    client: &'c Client,
    id: u64,
    answer: Receiver<Value>,
}

/// The message that opens a session, from a client for a version of the protocol
pub fn initialize(version: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": version,
            "capabilities": {},
            "clientInfo": { "name": "elm-lsp-test", "version": "1" },
        },
    })
}

/// The server as a harness starts it on its input and output, with some options
pub fn server(options: &[&str]) -> Command {
    let mut command = program(&["mcp"]);
    command.args(options);
    command
}

/// The tools that a server lists, which a client calls by name. The others are actions of
/// elm_query or elm_edit.
const LISTED: [&str; 14] = [
    "elm",
    "elm_add_field",
    "elm_add_variant",
    "elm_answer",
    "elm_change",
    "elm_change_arguments",
    "elm_change_field",
    "elm_edit",
    "elm_move_function",
    "elm_query",
    "elm_remove_field",
    "elm_remove_variant",
    "elm_rename",
    "elm_show",
];

const READING: [&str; 9] = [
    "elm_code_actions",
    "elm_definition",
    "elm_diagnostics",
    "elm_notify_file_changed",
    "elm_prepare_add_variant",
    "elm_prepare_remove_field",
    "elm_prepare_remove_variant",
    "elm_references",
    "elm_symbols",
];

/// What a request says that calls a tool
fn call_of(tool: &str, arguments: Value) -> Value {
    if LISTED.contains(&tool) {
        return json!({ "name": tool, "arguments": arguments });
    }
    let name = match READING.contains(&tool) {
        true => "elm_query",
        false => "elm_edit",
    };
    json!({ "name": name, "arguments": { "action": tool, "params": arguments } })
}

/// The message that calls a tool, for whoever speaks to a server without a `Client`
pub fn calling(id: u64, tool: &str, arguments: Value) -> Value {
    let params = call_of(tool, arguments);
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params })
}

impl Client {
    /// A client of a server that runs in a directory
    pub fn of(directory: &Path) -> Self {
        Self::start(server(&[]).current_dir(directory))
    }

    pub fn start(command: &mut Command) -> Self {
        let piped = command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = piped.stderr(Stdio::null()).spawn().unwrap();
        let waiting = Waiting::default();
        let (output, answers) = (child.stdout.take().unwrap(), waiting.clone());
        thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let answer: Value = serde_json::from_str(&line.unwrap()).unwrap();
                let id = answer["id"].as_u64();
                if let Some(asked) = id.and_then(|id| answers.lock().unwrap().remove(&id)) {
                    let _ = asked.send(answer);
                }
            }
            // Whoever still waits hears of it by the end of the channel
            answers.lock().unwrap().clear();
        });
        let mut client = Self {
            input: Mutex::new(child.stdin.take().unwrap()),
            child,
            waiting,
            last: AtomicU64::new(0),
            server: Value::Null,
        };
        let about = initialize("2025-06-18")["params"].take();
        client.server = client.request("initialize", about)["result"].take();
        client.notify("notifications/initialized", json!({}));
        client
    }

    fn write(&self, message: Value) {
        let mut input = self.input.lock().unwrap();
        input.write_all(format!("{message}\n").as_bytes()).unwrap();
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.write(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn send(&self, method: &str, params: Value) -> Pending<'_> {
        let id = self.last.fetch_add(1, Ordering::Relaxed) + 1;
        let (asked, answer) = channel();
        self.waiting.lock().unwrap().insert(id, asked);
        self.write(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let client = self;
        Pending { client, id, answer }
    }

    /// The whole answer to a request
    #[track_caller]
    pub fn request(&self, method: &str, params: Value) -> Value {
        self.send(method, params).message()
    }

    /// Begin a call of a tool, whose answer can wait
    pub fn begin(&self, tool: &str, arguments: Value) -> Pending<'_> {
        self.send("tools/call", call_of(tool, arguments))
    }

    #[track_caller]
    pub fn call(&self, tool: &str, arguments: Value) -> Answer {
        self.begin(tool, arguments).answer()
    }
}

/// The arguments to rename a function of Utils.elm, in a project that most tests work on
pub fn renaming(project: &Path, line: u32, old_name: &str, new_name: &str) -> Value {
    json!({
        "file_path": project.join("src/Utils.elm"),
        "line": line,
        "character": 0,
        "old_name": old_name,
        "newName": new_name,
    })
}

/// What many tests do with a module, which they name by the path of its file
impl Client {
    pub fn rename_file(&self, path: &str, new_name: &str) -> Answer {
        let arguments = json!({ "file_path": path, "new_name": new_name });
        self.call("elm_rename_file", arguments)
    }

    pub fn move_file(&self, path: &str, target: &str) -> Answer {
        let arguments = json!({ "file_path": path, "target_path": target });
        self.call("elm_move_file", arguments)
    }

    /// Check how many symbols the index has of a module
    #[track_caller]
    pub fn assert_symbols(&self, path: &str, count: usize) {
        let found = self.call("elm_symbols", json!({ "file_path": path }));
        assert_has(&found.done(), &format!("^Found {count} symbols"));
    }

    /// Check that a module compiles, with all that it imports
    #[track_caller]
    pub fn assert_compiles(&self, path: &str) {
        let problems = self.call("elm_diagnostics", json!({ "file_path": path }));
        assert_eq!(problems.done(), "No errors or warnings");
    }

    /// Rename formatName, which stands on line 7 of Utils.elm in the project that most tests
    /// work on. Main.elm imports it by name and calls it.
    pub fn rename_format_name(&self, project: &Path, old_name: &str, new_name: &str) -> Answer {
        let place = renaming(project, 6, old_name, new_name);
        self.call("elm_rename_function", place)
    }

    /// Move formatName to another file below src/
    pub fn move_format_name(&self, project: &Path, target: &str) -> Answer {
        let place = json!({
            "file_path": project.join("src/Utils.elm"),
            "line": 6,
            "character": 0,
            "function_name": "formatName",
            "target_module": project.join("src").join(target),
        });
        self.call("elm_move_function", place)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Pending<'_> {
    #[track_caller]
    fn message(self) -> Value {
        let answer = self.answer.recv_timeout(PATIENCE);
        answer.unwrap_or_else(|error| panic!("no answer to request {}: {error}", self.id))
    }

    #[track_caller]
    pub fn answer(self) -> Answer {
        let mut message = self.message();
        let result = message["result"].take();
        let text = result["content"][0]["text"].as_str();
        Answer {
            text: text.unwrap_or_else(|| panic!("{message}")).to_string(),
            is_error: result["isError"] == true,
        }
    }

    /// Whether the answer is there by now
    pub fn is_answered(&self) -> bool {
        !self.client.waiting.lock().unwrap().contains_key(&self.id)
    }

    /// Give the call up, as a harness does whose user stops it
    pub fn cancel(self) {
        let given_up = json!({ "requestId": self.id, "reason": "given up" });
        self.client.notify("notifications/cancelled", given_up);
    }
}

/// A server over HTTP, on a port of its own
pub struct HttpServer {
    pub child: Child,
    pub port: u16,
}

/// What a server answered to one request
pub struct Reply {
    pub status: u16,
    /// By their names in lower case
    pub headers: HashMap<String, String>,
    pub body: String,
}

impl HttpServer {
    pub fn start(options: &[&str]) -> Self {
        let mut trials = (0..5).filter_map(|_| Self::on_a_free_port(options));
        trials.next().expect("the server did not start")
    }

    /// `None` where the server ends at once, as it does when another test has got the port
    fn on_a_free_port(options: &[&str]) -> Option<Self> {
        // It is free again by then
        let free = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let mut command = server(&["--http", "--port", &port.to_string()]);
        let command = command.args(options).stdin(Stdio::null());
        let command = command.stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = command.spawn().unwrap();
        // It prints its address once it accepts connections
        let mut output = BufReader::new(child.stdout.as_mut().unwrap());
        let length = output.read_line(&mut String::new()).unwrap();
        if length == 0 {
            child.wait().unwrap();
            return None;
        }
        Some(Self { child, port })
    }

    /// Send one request with some headers besides the usual ones, or in their place. Its
    /// answer comes on the connection.
    #[track_caller]
    pub fn open(&self, method: &str, headers: &[(&str, &str)], body: &str) -> TcpStream {
        let mut socket = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        socket.set_read_timeout(Some(PATIENCE)).unwrap();
        let (host, length) = (format!("127.0.0.1:{}", self.port), body.len().to_string());
        let usual = [
            ("Host", host.as_str()),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
            ("Content-Length", &length),
            ("Connection", "close"),
        ];
        let is_kept = |(name, _): &&(&str, &str)| headers.iter().all(|(own, _)| own != name);
        let all = usual.iter().filter(is_kept).chain(headers);
        let all: String = all.map(|(name, it)| format!("{name}: {it}\r\n")).collect();
        let request = format!("{method} /mcp HTTP/1.1\r\n{all}\r\n{body}");
        socket.write_all(request.as_bytes()).unwrap();
        socket
    }

    /// Send such a request, and read the answer to its end
    #[track_caller]
    pub fn send(&self, method: &str, headers: &[(&str, &str)], body: &str) -> Reply {
        let mut answer = BufReader::new(self.open(method, headers, body));
        let mut lines = answer.by_ref().lines().map(Result::unwrap);
        let status = lines.next().unwrap();
        let status = status.split(' ').nth(1).unwrap().parse().unwrap();
        let headers = lines.take_while(|line| !line.is_empty()).map(|line| {
            let (name, value) = line.split_once(": ").unwrap();
            (name.to_lowercase(), value.to_string())
        });
        let headers: HashMap<String, String> = headers.collect();
        // The server ends the connection with its answer, unless the client wants to keep it
        let length = headers.get("content-length");
        let length = length.map_or(u64::MAX, |length| length.parse().unwrap());
        let mut body = String::new();
        answer.take(length).read_to_string(&mut body).unwrap();
        Reply {
            status,
            headers,
            body,
        }
    }

    /// Send some messages of the protocol, in the session `of` once there is one
    #[track_caller]
    pub fn post(&self, of: Option<&str>, messages: &Value) -> Reply {
        let session = of.map(|id| ("Mcp-Session-Id", id));
        let headers: Vec<_> = session.into_iter().collect();
        self.send("POST", &headers, &messages.to_string())
    }
}

impl Reply {
    /// The messages in it, by the ids that they answer
    pub fn messages(&self) -> BTreeMap<u64, Value> {
        let lines = self.body.lines().filter_map(|it| it.strip_prefix("data: "));
        let events: Vec<&str> = lines.collect();
        let texts = match events.is_empty() {
            true => vec![self.body.as_str()],
            false => events,
        };
        let messages = texts.into_iter().map(serde_json::from_str);
        let messages = messages.flat_map(|message| match message.unwrap() {
            Value::Array(all) => all,
            one => vec![one],
        });
        let by_id = messages.map(|message| (message["id"].as_u64().unwrap(), message));
        by_id.collect()
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
