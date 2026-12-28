//! Claude Code: how a session is started, apart from the setup of whoever runs the benchmark,
//! and what its events tell

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use crate::files::at;
use crate::processes::{run, Ended};

pub const TOOLS: [&str; 6] = ["Bash", "Read", "Edit", "Write", "Grep", "Glob"];

/// What a session calls the server
const SERVER: &str = "elm-lsp";

/// How the server is started, with the compiler that each project has for itself, which the
/// check command runs as well
const SERVER_ARGUMENTS: [&str; 2] = ["mcp", "--project-tools"];

/// What an API error says where the session itself asked for too much. It is a failure of the
/// session, unlike any other error of the API.
const TOO_MUCH: &str =
    "is too long|too large|too_large|token count|context window|context length|context limit";

/// The two conditions. They differ in one thing: whether the session has the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Arm {
    Baseline,
    Lsp,
}

impl Arm {
    pub const ALL: [Self; 2] = [Self::Baseline, Self::Lsp];

    pub fn name(self) -> &'static str {
        ["baseline", "lsp"][self as usize]
    }
}

/// What all sessions of a run have in common
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub model: String,
    /// Empty for the model's own
    pub effort: String,
    pub max_budget_usd: f64,
    pub timeout_min: f64,
}

pub struct Claude {
    pub program: PathBuf,
    /// The program of the server
    pub server: PathBuf,
    pub settings: Settings,
    /// What the first session tells of itself. The others have to be the same.
    pub version: OnceLock<String>,
}

/// What a session took. Its end tells the cost and the tokens, so one that was cut off has none.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Figures {
    pub seconds: f64,
    pub cost_usd: Option<f64>,
    /// Cached or not
    pub input_tokens: Option<f64>,
    pub output_tokens: Option<f64>,
    pub tool_calls: BTreeMap<String, usize>,
}

/// What a session did, as its events tell
#[derive(Debug, Default)]
pub struct Session {
    /// The event that tells what it was given
    init: Value,
    /// The event that it ends with
    result: Value,
    has_answered: bool,
    is_waiting: bool,
    tool_calls: BTreeMap<String, usize>,
    ended: Ended,
}

fn items(list: &Value) -> impl Iterator<Item = &Value> {
    list.as_array().into_iter().flatten()
}

fn name(item: &Value) -> &str {
    let name = item.as_str().or(item["name"].as_str());
    name.unwrap_or("something")
}

impl Session {
    fn hear(&mut self, line: &str) {
        let event: Value = serde_json::from_str(line).unwrap_or_default();
        // Claude Code words what goes wrong as a message of its own
        let is_error = event["is_api_error_message"] == true;
        let is_reply = !is_error && event["message"]["model"] != "<synthetic>";
        match (event["type"].as_str(), event["subtype"].as_str()) {
            (Some("system"), Some("init")) => self.init = event,
            (Some("system"), Some("api_retry")) => self.is_waiting = true,
            (Some("result"), _) => self.result = event,
            (Some("assistant"), _) if is_reply => {
                (self.has_answered, self.is_waiting) = (true, false);
                let blocks = items(&event["message"]["content"]);
                for call in blocks.filter(|block| block["type"] == "tool_use") {
                    *self.tool_calls.entry(name(call).to_string()).or_default() += 1;
                }
            }
            _ => {}
        }
    }

    /// What the session had otherwise than its arm says, so that it would tell nothing about it
    fn wrong_setup(&self, arm: Arm, tools: &[&str]) -> Option<String> {
        if self.init.is_null() {
            let problem = "it did not say what it was given";
            return self.has_answered.then(|| problem.to_string());
        }
        let lists = ["tools", "mcp_servers", "plugins"].map(|list| items(&self.init[list]));
        let lists = lists.into_iter().flatten();
        let own = lists.filter(|item| item["path"] != "builtin");
        let memory = self.init["memory_paths"].as_object().into_iter();
        let memory = memory.flat_map(|paths| paths.keys().map(String::as_str));
        let mut given: Vec<&str> = own.map(name).chain(memory).collect();
        given.retain(|name| !tools.contains(name));
        if arm == Arm::Lsp {
            let tool = format!("mcp__{SERVER}__");
            let has_tool = given.iter().any(|name| name.starts_with(&tool));
            let servers = &self.init["mcp_servers"];
            let is_connected = |it: &Value| it["name"] == SERVER && it["status"] == "connected";
            if !has_tool || !items(servers).any(is_connected) {
                return Some(format!("it had no server: {servers}"));
            }
            given.retain(|name| *name != SERVER && !name.starts_with(&tool));
        }
        let problem = format!("it was given what its arm has not: {}", given.join(", "));
        (!given.is_empty()).then_some(problem)
    }

    /// What it came to, or how it failed
    pub fn answer(&self) -> Result<&str, &'static str> {
        let how = self.result["subtype"].as_str().unwrap_or("error");
        let is_error = self.result["is_error"] == true || how.starts_with("error");
        match (self.ended.is_late, is_error) {
            (true, _) => Err("time-limit"),
            (_, true) if how.contains("budget") => Err("budget-limit"),
            (_, true) => Err("error"),
            _ => Ok(self.result["result"].as_str().unwrap_or_default()),
        }
    }

    /// Why the session says nothing about its arm: it had no answer from the API, or lost it to
    /// an error or to a limit of the account
    pub fn lost(&self) -> Option<String> {
        self.answer().err()?;
        // Without a result, what it printed beside its events
        let last = self.ended.said.iter().rfind(|line| !line.starts_with('{'));
        let told = self.result["result"].as_str().or(last.map(String::as_str));
        let (told, status) = (told.unwrap_or_default(), &self.result["api_error_status"]);
        let is_of_api = self.result["terminal_reason"] == "api_error" || !status.is_null();
        let asked = told.to_lowercase();
        let is_too_much = *status == 413 || TOO_MUCH.split('|').any(|text| asked.contains(text));
        let is_lost = !self.has_answered
            || self.ended.is_late && self.is_waiting
            || is_of_api && !is_too_much;
        is_lost.then(|| format!("a session lost the API, and has no record: {told}"))
    }

    pub fn figures(self) -> Figures {
        let usage = &self.result["usage"];
        let cached = ["cache_creation_input_tokens", "cache_read_input_tokens"];
        let cached: f64 = cached.iter().filter_map(|name| usage[name].as_f64()).sum();
        Figures {
            seconds: self.ended.seconds,
            cost_usd: self.result["total_cost_usd"].as_f64(),
            input_tokens: usage["input_tokens"].as_f64().map(|sent| sent + cached),
            output_tokens: usage["output_tokens"].as_f64(),
            tool_calls: self.tool_calls,
        }
    }
}

impl Claude {
    fn command(&self, arm: Arm, tools: &[&str], prompt: &str) -> Command {
        let (mut servers, mut allowed) = (json!({}), tools.join(","));
        if arm == Arm::Lsp {
            servers[SERVER] = json!({ "command": self.server, "args": SERVER_ARGUMENTS });
            allowed += &format!(",mcp__{SERVER}");
        }
        let servers = json!({ "mcpServers": servers }).to_string();
        let budget = self.settings.max_budget_usd.to_string();
        let mut command = Command::new(&self.program);
        command.args(["--print", prompt, "--output-format", "stream-json"]);
        command.args(["--verbose", "--no-session-persistence"]);
        // Nothing of the user's settings, nor of the project's
        command.args(["--setting-sources", "", "--strict-mcp-config"]);
        command.args(["--mcp-config", &servers, "--tools", &tools.join(",")]);
        if !allowed.is_empty() {
            command.args(["--allowedTools", &allowed]);
        }
        command.args(["--model", &self.settings.model, "--max-budget-usd", &budget]);
        if !self.settings.effort.is_empty() {
            command.args(["--effort", &self.settings.effort]);
        }
        command.env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1");
        command.env("DISABLE_AUTOUPDATER", "1");
        command
    }

    /// Runs a session in a directory, and writes its events to a file. One that is not set up
    /// as its arm says is ended at once.
    pub fn session(
        &self,
        (arm, tools, prompt): (Arm, &[&str], &str),
        directory: &Path,
        transcript: &Path,
    ) -> Result<Session, String> {
        let mut file = File::create(transcript).map_err(at(transcript))?;
        let (mut session, mut written) = (Session::default(), Ok(()));
        let mut command = self.command(arm, tools, prompt);
        let limit = Duration::try_from_secs_f64(60.0 * self.settings.timeout_min);
        let limit = limit.unwrap_or(Duration::MAX);
        let ended = run(command.current_dir(directory), limit, |line| {
            written = writeln!(file, "{line}");
            session.hear(line);
            written.is_ok() && session.wrong_setup(arm, tools).is_none()
        });
        session.ended = ended?;
        written.map_err(at(transcript))?;
        if let Some(why) = session.wrong_setup(arm, tools) {
            return Err(format!("a session was not set up as its arm asks: {why}"));
        }
        let version = session.init["claude_code_version"].as_str();
        let version = version.unwrap_or_default();
        match self.version.get_or_init(|| version.to_string()) == version {
            true => Ok(session),
            false => Err(format!("Claude Code is another one by now: {version}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session that prints these events, one in each line
    fn session(events: &str) -> Session {
        let mut session = Session::default();
        events.lines().for_each(|event| session.hear(event));
        session
    }

    #[test]
    fn events_add_up_to_the_figures_of_a_session() {
        let session = session(
            r#"{"type":"system","subtype":"init","claude_code_version":"2.1"}
            {"type":"assistant","message":{"content":[{"type":"text"},{"type":"tool_use","name":"Edit"},{"type":"tool_use","name":"Edit"}]}}
            {"type":"user","message":{"content":[{"type":"tool_use","name":"Edit"}]}}
            not an event
            {"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}
            {"type":"assistant","message":{"model":"<synthetic>","content":[{"type":"tool_use","name":"Edit"}]}}
            {"type":"result","subtype":"success","result":"Done.","total_cost_usd":0.25,"usage":{"input_tokens":1,"cache_creation_input_tokens":20,"cache_read_input_tokens":300,"output_tokens":5}}"#,
        );
        assert_eq!(session.answer(), Ok("Done."));
        assert_eq!(session.lost(), None);
        let calls = [("Bash".to_string(), 1), ("Edit".to_string(), 2)];
        let expected = Figures {
            seconds: 0.0,
            cost_usd: Some(0.25),
            input_tokens: Some(321.0),
            output_tokens: Some(5.0),
            tool_calls: calls.into(),
        };
        assert_eq!(session.figures(), expected);
    }

    #[test]
    fn a_session_has_what_its_arm_says_and_nothing_else() {
        let cases = r#"
            baseline "tools": ["Bash", "Read"], "plugins": [{"name": "own", "path": "builtin"}], "memory_paths": {}
            baseline "plugins": [{"name": "mine", "path": "/x"}] !! has not: mine
            baseline "memory_paths": {"auto": "/x"} !! has not: auto
            baseline "tools": ["Bash", "WebFetch"] !! has not: WebFetch
            baseline "tools": ["mcp__elm-lsp__elm_rename"], "mcp_servers": [{"name": "elm-lsp", "status": "connected"}] !! has not: mcp__elm-lsp__elm_rename, elm-lsp
            lsp "tools": ["Bash", "mcp__elm-lsp__elm_rename"], "mcp_servers": [{"name": "elm-lsp", "status": "connected"}]
            lsp "tools": ["Bash"], "mcp_servers": [{"name": "elm-lsp", "status": "connected"}] !! it had no server
            lsp "tools": ["mcp__elm-lsp__elm_rename"], "mcp_servers": [{"name": "elm-lsp", "status": "failed"}] !! it had no server
            lsp "tools": ["Bash"] !! it had no server
            lsp "tools": ["mcp__elm-lsp__elm_rename"], "mcp_servers": [{"name": "elm-lsp", "status": "connected"}, {"name": "mail"}] !! has not: mail
        "#;
        for case in cases.trim().lines() {
            let (given, expected) = case.split_once(" !! ").unwrap_or((case, ""));
            let (arm, given) = given.trim().split_once(' ').unwrap();
            let arm = if arm == "lsp" {
                Arm::Lsp
            } else {
                Arm::Baseline
            };
            let init = format!(r#"{{"type": "system", "subtype": "init", {given}}}"#);
            let found = session(&init).wrong_setup(arm, &TOOLS).unwrap_or_default();
            assert_eq!(found.is_empty(), expected.is_empty(), "{case}: {found}");
            assert!(found.contains(expected), "{case}: {found}");
        }
        assert_eq!(session("").wrong_setup(Arm::Lsp, &TOOLS), None);
        let silent = session(r#"{"type":"assistant","message":{}}"#);
        assert!(silent.wrong_setup(Arm::Baseline, &TOOLS).is_some());
    }

    #[test]
    fn a_session_that_lost_the_api_is_told_from_one_that_failed() {
        let cases = r#"
            says, "result": "Done." !!
            "is_error": true, "api_error_status": 429, "result": "You've hit your limit." !! error, lost
            says, "is_error": true, "api_error_status": 429, "result": "You've hit your limit." !! error, lost
            says, "is_error": true, "terminal_reason": "api_error" !! error, lost
            says, retry, late !! time-limit, lost
            late !! time-limit, lost
            says, "is_error": true, "api_error_status": 413 !! error
            says, "is_error": true, "api_error_status": 400, "result": "Prompt is too long" !! error
            says, "is_error": true, "api_error_status": 504, "result": "Context deadline exceeded" !! error, lost
            says, "is_error": true, "api_error_status": 504, "result": "It took too long" !! error, lost
            says, "subtype": "error_max_budget_usd" !! budget-limit
            says, "subtype": "error_during_execution" !! error
            retry, says, late !! time-limit
            fails, late !! time-limit, lost
            says, late, "is_error": true, "terminal_reason": "api_error" !! time-limit, lost
        "#;
        for case in cases.trim().lines() {
            let (events, expected) = case.trim().split_once(" !!").unwrap();
            let mut session = Session::default();
            let mut result = String::new();
            for event in events.split(", ") {
                match event {
                    "says" => session.hear(r#"{"type":"assistant","message":{}}"#),
                    "fails" => session
                        .hear(r#"{"type":"assistant","message":{},"is_api_error_message":true}"#),
                    "retry" => session.hear(r#"{"type":"system","subtype":"api_retry"}"#),
                    "late" => session.ended.is_late = true,
                    of_the_result => result += &format!(", {of_the_result}"),
                }
            }
            if !result.is_empty() {
                // Of two subtypes, the last one counts
                let begin = r#"{"type": "result", "subtype": "success""#;
                session.hear(&format!("{begin}{result}}}"));
            }
            session.ended.said = vec!["not logged in".to_string(), "{}".to_string()];
            let failure = session.answer().err().unwrap_or_default();
            let lost = if session.lost().is_some() {
                ", lost"
            } else {
                ""
            };
            assert_eq!(format!("{failure}{lost}"), expected.trim(), "{case}");
        }
        let silent = session("");
        assert_eq!(silent.answer(), Err("error"));
        assert!(silent.lost().is_some());
    }

    #[test]
    fn the_arms_differ_in_the_server_alone() {
        let settings = Settings {
            model: "small".to_string(),
            effort: "low".to_string(),
            max_budget_usd: 5.0,
            timeout_min: 20.0,
        };
        let (program, server) = ("claude".into(), "/bin/elm_lsp".into());
        let version = OnceLock::new();
        let claude = Claude {
            program,
            server,
            settings,
            version,
        };
        let words = |arm: Arm, tools: &[&str]| -> Vec<String> {
            let command = claude.command(arm, tools, "Rename it.");
            command
                .get_args()
                .map(|word| word.to_string_lossy().into_owned())
                .collect()
        };
        let (baseline, lsp) = (words(Arm::Baseline, &TOOLS), words(Arm::Lsp, &TOOLS));
        let differing = baseline
            .iter()
            .zip(&lsp)
            .filter(|(one, other)| one != other);
        let server = r#"{"mcpServers":{"elm-lsp":{"args":["mcp","--project-tools"],"command":"/bin/elm_lsp"}}}"#;
        let allowed = "Bash,Read,Edit,Write,Grep,Glob";
        let expected = [
            (r#"{"mcpServers":{}}"#, server),
            (allowed, &*format!("{allowed},mcp__elm-lsp")),
        ];
        let differing = differing.map(|(one, other)| (one.as_str(), other.as_str()));
        assert_eq!(differing.collect::<Vec<_>>(), expected);
        assert_eq!(baseline.len(), lsp.len());
        let shown = format!(" {} ", baseline.join(" "));
        for part in [
            "--print Rename it.",
            "--setting-sources  ",
            "--max-budget-usd 5 ",
            "--effort low ",
        ] {
            assert!(shown.contains(part), "{part}: not in {shown}");
        }
        assert!(!words(Arm::Baseline, &[]).contains(&"--allowedTools".to_string()));
    }
}
