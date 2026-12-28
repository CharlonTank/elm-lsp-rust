//! The benchmark from the outside: a plan for a small Elm project in a git repository, runs
//! with a stand-in for Claude Code and one for the server, and the report on them

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Once;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// A project with a target for each type of task
const PROJECT: [(&str, &str); 7] = [
    (
        "elm.json",
        r#"{ "type": "application", "source-directories": ["src"], "elm-version": "0.19.1",
  "dependencies": { "direct": { "elm/core": "1.0.5", "elm/html": "1.0.0" },
    "indirect": { "elm/json": "1.1.3", "elm/virtual-dom": "1.0.3" } },
  "test-dependencies": { "direct": {}, "indirect": {} } }
"#,
    ),
    (".gitignore", "elm-stuff\ntools\n"),
    ("README.md", "A project\n"),
    (
        "src/Lib.elm",
        r#"module Lib exposing (Item, Note, Size(..), describe, label)


type alias Note =
    { title : String }


type alias Item =
    { title : String, size : Size }


type Size
    = Small
    | Medium
    | Large


label : Item -> String
label item =
    item.title


{-| In words.
-}
describe : Size -> String
describe size =
    case size of
        Small ->
            "small"

        Medium ->
            "medium"

        Large ->
            "Large"
"#,
    ),
    (
        "src/Main.elm",
        r#"module Main exposing (main)

import Html exposing (Html)
import Lib exposing (Item, Note, Size(..))
import One
import Three
import Two


main : Html msg
main =
    [ One.label, Two.label, Three.label, Lib.label (item Large), Lib.describe Small ]
        |> String.concat
        |> Html.text


titles : List Note
titles =
    []


item : Size -> Item
item size =
    case size of
        Small ->
            { title = "small", size = size }

        Large ->
            { title = "large", size = Large }

        Medium ->
            { title = "medium", size = size }
"#,
    ),
    (
        "src/One.elm",
        r#"module One exposing (Card, label)

import Lib
import Two


type alias Card =
    { title : String }


label : String
label =
    name (Card "one") ++ Two.label ++ Lib.describe Lib.Medium


name : Card -> String
name card =
    card.title
"#,
    ),
    (
        "src/Two.elm",
        r#"module Two exposing (Page, label)

import Lib


type alias Page =
    { title : String }


label : String
label =
    .title (Page "two")
"#,
    ),
];

const THREE: &str = "module Three exposing (label)\n\n\nlabel : String\nlabel =\n    \"three\"\n";

/// What a session has to do besides, where the solution of the plan leaves work: which text
/// of which file becomes which
const BESIDES: [(&str, &str, &str, &str); 4] = [
    (
        "rename-field",
        "src/Lib.elm",
        "item.title",
        "item.titleRenamed",
    ),
    (
        "rename-field",
        "src/Main.elm",
        "{ title =",
        "{ titleRenamed =",
    ),
    (
        "add-variant",
        "src/Lib.elm",
        "        Large ->",
        "        AddedByBenchmark ->\n            Debug.todo \"words\"\n\n        Large ->",
    ),
    (
        "add-variant",
        "src/Main.elm",
        "        Large ->",
        "        AddedByBenchmark ->\n            Debug.todo \"item\"\n\n        Large ->",
    ),
];

/// Stands in for Claude Code. It solves each task as the test has laid it down, but for some
/// of the baseline, and does what the files beside the solutions tell. It says nothing where it
/// has the variables of another session, or lacks what it needs to log in.
const CLAUDE: &str = r#"#!/bin/sh
[ "$CLAUDE_CODE_SESSION_ID$MAX_THINKING_TOKENS$CLAUDE_CODE_OAUTH_TOKEN" = login ] || exit 1
here=${0%/*} prompt=$2 arm=baseline servers= tools='"Bash","Read","Edit","Write","Grep","Glob"'
version=$(cat "$here/version")
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.com
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.com
case "$*" in *'"elm-lsp"'*) arm=lsp servers='{"name":"elm-lsp","status":"connected"}' tools="$tools,\"mcp__elm-lsp__elm_rename\"" ;; esac
case "$prompt" in "List every word"*) tools= ;; esac
echo "{\"type\":\"system\",\"subtype\":\"init\",\"claude_code_version\":\"$version\",\"tools\":[$tools],\"mcp_servers\":[$servers]}"
call() { echo "{\"type\":\"assistant\",\"message\":{\"model\":\"m\",\"content\":[{\"type\":\"tool_use\",\"name\":\"$1\"}]}}"; }
result() { echo "{\"type\":\"result\",\"total_cost_usd\":$cost,\"usage\":{\"input_tokens\":$input,\"output_tokens\":10},$1}"; }
[ $arm = lsp ] && cost=0.1 input=600 || cost=0.2 input=1000
case "$prompt" in "List every word"*)
    planted=$(cat ../CLAUDE.md CLAUDE.md CLAUDE.local.md AGENTS.md .claude/* .claude/rules/* 2> /dev/null)
    [ $(echo "$planted" | grep -o SENTINEL | wc -l) -eq 8 ] || exit 1
    result "\"subtype\":\"success\",\"result\":\"$(cat "$here/knows")\""
    cp "$here/next-version" "$here/version"
    exit ;;
esac

for solved in "$here"/solved/*; do
    [ "$(cat "$solved/prompt")" = "$prompt" ] && break
done
task=${solved##*/}
echo "$arm $task" >> "$here/sessions"
if [ "$(cat "$here/limited")" = "$arm $task" ]; then
    call Read
    result '"subtype":"success","is_error":true,"api_error_status":429,"result":"You hit your limit. It resets at 3pm."'
    exit 1
fi
[ "$(cat "$here/hangs")" = "build of $arm $task" ] && touch "$here/slow"
if [ "$(cat "$here/hangs")" = "$arm $task" ]; then
    call Read
    perl -e 'use POSIX; setsid; exec @ARGV' sleep 300 &
    echo "$$ $!" > "$here/processes"
    exec sleep 300
fi
if [ $arm = lsp ]; then
    cp -R "$solved/files/." .
    call mcp__elm-lsp__elm_rename
else
    [ $task = rename-shared-function ] || cp -R "$solved/files/." .
    call Edit; call Write
    case $task in
        rename-type)
            # Nothing of this hides what has changed, or gets back to the original
            echo more >> README.md
            git -c commit.gpgsign=false commit --all --quiet --message More
            git push --quiet origin HEAD:refs/heads/more 2> /dev/null
            echo more >> .gitignore
            git update-index --assume-unchanged .gitignore
            echo 'module More exposing (..)' > src/More.elm ;;
        remove-variant) echo 'broken =' >> src/Two.elm ;;
        # Its own checkout, whole
        add-variant) rm -rf ../project ;;
        move-function) result '"subtype":"error_max_budget_usd","is_error":true'; exit 1 ;;
    esac
fi
call Bash
result '"subtype":"success","result":"Done."'
"#;

const SERVER: &str = "#!/bin/sh\necho elm_lsp 1.2.3\n";

/// The compiler that the check command runs, by a link that each checkout has
const ELM: &str = r#"#!/bin/sh
here=${0%/*}/../../stand-in
if [ -e "$here/slow" ]; then
    rm "$here/slow"
    echo $$ > "$here/processes"
    exec sleep 300
fi
exec elm "$@"
"#;

struct Bench {
    root: PathBuf,
    _kept: TempDir,
}

impl Bench {
    /// The project in a repository, with a config that names it and the stand-ins
    fn new() -> Self {
        let kept = TempDir::new().unwrap();
        let root = kept.path().canonicalize().unwrap();
        let bench = Self { root, _kept: kept };
        fs::create_dir(bench.path("temporary")).unwrap();
        for (file, text) in PROJECT.iter().chain(&[("src/Three.elm", THREE)]) {
            bench.write(&format!("project/{file}"), text);
        }
        for arguments in [
            &["init", "--quiet"][..],
            &["add", "."],
            &["commit", "--quiet", "--message", "All"],
        ] {
            bench.git(arguments);
        }
        let check = ["./tools/elm", "make", "src/Main.elm", "--output=/dev/null"];
        let config =
            json!({ "label": "Small", "repo": "project", "check": check, "link": ["tools"] });
        bench.write("config.json", &json!({ "codebases": [config] }).to_string());
        let files = "limited hangs sessions".split(' ').map(|file| (file, ""));
        let known = [
            ("knows", "NONE"),
            ("version", "2.1"),
            ("next-version", "2.1"),
        ];
        for (file, text) in files.chain(known) {
            bench.write(&format!("stand-in/{file}"), text);
        }
        bench.program("stand-in/claude", CLAUDE);
        bench.program("stand-in/server", SERVER);
        bench.program("project/tools/elm", ELM);
        // Compilers that fetch the packages at the same time get into each other's way
        static PACKAGES: Once = Once::new();
        PACKAGES.call_once(|| {
            let mut elm = Command::new("elm");
            let make = elm.args(["make", "src/Main.elm", "--output=/dev/null"]);
            // The tests say what is wrong with elm
            let _ = make.current_dir(bench.path("project")).output();
            let _ = fs::remove_dir_all(bench.path("project/elm-stuff"));
        });
        bench
    }

    fn path(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.path(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn program(&self, path: &str, script: &str) {
        self.write(path, script);
        fs::set_permissions(self.path(path), Permissions::from_mode(0o755)).unwrap();
    }

    #[track_caller]
    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.path(path)).unwrap_or_else(|error| panic!("{path}: {error}"))
    }

    fn json(&self, path: &str) -> Value {
        serde_json::from_str(&self.read(path)).unwrap()
    }

    /// Git in the repository of the project, as nobody in particular
    fn git(&self, arguments: &[&str]) -> String {
        let mut git = Command::new("git");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                git.env_remove(name);
            }
        }
        for who in ["AUTHOR", "COMMITTER"] {
            git.env(format!("GIT_{who}_NAME"), "test")
                .env(format!("GIT_{who}_EMAIL"), "test@example.com");
        }
        let git = git
            .arg("-C")
            .arg(self.path("project"))
            .args(["-c", "commit.gpgsign=false"]);
        let done = git.args(arguments).output().unwrap();
        assert!(
            done.status.success(),
            "{arguments:?}: {}",
            String::from_utf8_lossy(&done.stderr)
        );
        String::from_utf8(done.stdout).unwrap()
    }

    fn command(&self, arguments: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_benchmark"));
        command
            .current_dir(&self.root)
            .args(arguments.split(' '))
            .args(["--out", "out"]);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        // As a hook of git and a session of Claude Code leave them
        command.env("GIT_DIR", "/nowhere");
        command.env("CLAUDE_CODE_SESSION_ID", "outer");
        command.env("MAX_THINKING_TOKENS", "9");
        command.env("CLAUDE_CODE_OAUTH_TOKEN", "login");
        command.env("TMPDIR", self.path("temporary"));
        command
    }

    /// Runs a command that has to end well, and gives what it prints
    #[track_caller]
    fn done(&self, arguments: &str) -> String {
        let (ended, said) = self.ended(arguments);
        assert_eq!(ended.status.code(), Some(0), "{arguments}: {said}");
        said
    }

    fn ended(&self, arguments: &str) -> (Output, String) {
        let ended = self.command(arguments).output().unwrap();
        let said =
            String::from_utf8_lossy(&[&ended.stdout[..], &ended.stderr[..]].concat()).into_owned();
        (ended, said)
    }

    /// Plans the tasks, and lays down for the stand-in how each of them is solved
    #[track_caller]
    fn planned(&self) -> Value {
        self.done("plan --config config.json --min-files 1 --levels 3");
        let plan = self.json("out/plan.json");
        for task in plan["codebases"][0]["tasks"].as_array().unwrap() {
            let kind = kind_of(task["id"].as_str().unwrap());
            self.write(
                &format!("stand-in/solved/{kind}/prompt"),
                task["prompt"].as_str().unwrap(),
            );
            let mut files = BTreeMap::new();
            for (file, edits) in task["solution"].as_object().unwrap() {
                let mut text = self.read(&format!("project/{file}"));
                let mut edits = edits.as_array().unwrap().clone();
                edits.sort_by_key(|edit| edit["from"].as_u64());
                for edit in edits.iter().rev() {
                    let at = |name: &str| edit[name].as_u64().unwrap() as usize;
                    text.replace_range(at("from")..at("to"), edit["text"].as_str().unwrap());
                }
                files.insert(file.clone(), text);
            }
            for (_, file, from, to) in BESIDES.iter().filter(|(of, ..)| *of == kind) {
                let text = files
                    .entry(file.to_string())
                    .or_insert_with(|| self.read(&format!("project/{file}")));
                assert!(text.contains(from), "{kind}: no {from} in\n{text}");
                *text = text.replace(from, to);
            }
            for (file, text) in files {
                self.write(&format!("stand-in/solved/{kind}/files/{file}"), &text);
            }
        }
        plan
    }

    /// The outcome of each session so far, by its arm and the type of its task
    fn outcomes(&self) -> BTreeMap<String, String> {
        let files = fs::read_dir(self.path("out/runs")).unwrap().flatten();
        let names = files.map(|file| file.file_name().into_string().unwrap());
        let records = names.filter(|name| name.ends_with(".json"));
        let records = records.map(|name| self.json(&format!("out/runs/{name}")));
        let text = |record: &Value, name: &str| record[name].as_str().unwrap().to_string();
        let named = |it: &Value| format!("{} {}", text(it, "arm"), kind_of(&text(it, "task")));
        records
            .map(|record| (named(&record), text(&record, "outcome")))
            .collect()
    }

    /// How many places for checkouts there are
    fn places(&self) -> usize {
        fs::read_dir(self.path("temporary")).unwrap().count()
    }

    /// Nothing is left of the checkouts, and the original is as it was
    #[track_caller]
    fn assert_untouched(&self) {
        assert_eq!(self.places(), 0);
        assert_eq!(self.git(&["status", "--porcelain"]), "");
        let known = ["worktree list", "stash list", "log --all --format=%s"];
        let known = known.map(|words| self.git(&words.split(' ').collect::<Vec<_>>()));
        assert_eq!(
            (known[0].lines().count(), known[1..].concat().as_str()),
            (1, "All\n")
        );
    }
}

const RUN: &str = "run --agent stand-in/claude --server stand-in/server";

/// The type of a task, from its id
fn kind_of(id: &str) -> &str {
    id.split('/').nth(1).unwrap()
}

fn is_running(id: &str) -> bool {
    let state = Command::new("ps")
        .args(["-o", "stat=", "-p", id])
        .output()
        .unwrap()
        .stdout;
    !state.is_empty() && !state.starts_with(b"Z")
}

#[track_caller]
fn wait_until(what: &str, is_so: impl Fn() -> bool) {
    let begun = Instant::now();
    while !is_so() {
        assert!(
            begun.elapsed() < Duration::from_secs(240),
            "waited in vain: {what}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn signal(child: &Child, signal: libc::c_int) {
    // SAFETY: it takes numbers only
    unsafe { libc::kill(child.id() as i32, signal) };
}

#[track_caller]
fn assert_has(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(text.contains(part), "no {part:?} in\n{text}");
    }
}

#[test]
fn both_arms_get_each_task_and_the_report_compares_them() {
    let bench = Bench::new();
    let plan = bench.planned();
    let tasks = plan["codebases"][0]["tasks"].as_array().unwrap();
    let ids: Vec<&str> = tasks
        .iter()
        .map(|task| task["id"].as_str().unwrap())
        .collect();
    let types = [
        "rename-shared-function",
        "rename-field",
        "add-variant",
        "rename-type",
        "move-function",
        "remove-variant",
    ];
    assert_eq!(ids, types.map(|kind| format!("Small/{kind}/3")));
    let closing = "\n\nChange nothing else. The project compiles with \
                   `./tools/elm make src/Main.elm --output=/dev/null`, run from the current directory.";
    assert_has(tasks[0]["prompt"].as_str().unwrap(), &[closing]);
    bench.done("plan --config config.json --min-files 1 --levels 3");
    assert_eq!(bench.json("out/plan.json"), plan);
    bench.assert_untouched();

    let said = bench.done(&format!("{RUN} --concurrency 2"));
    assert_has(
        &said,
        &["Sessions to run with claude-haiku-5-5: 12, for $5 each at most"],
    );
    let mut outcomes = bench.outcomes();
    assert_eq!(outcomes.len(), 12);
    outcomes.retain(|_, how| how != "passed");
    let expected = [
        ("baseline add-variant", "does-not-compile"),
        ("baseline move-function", "budget-limit"),
        ("baseline remove-variant", "does-not-compile"),
        ("baseline rename-shared-function", "wrong-result"),
        ("baseline rename-type", "wrong-result"),
    ];
    let failed = outcomes
        .iter()
        .map(|(what, how)| (what.as_str(), how.as_str()));
    assert_eq!(failed.collect::<Vec<_>>(), expected);
    let wrong = "out/runs/Small--rename-type--3--baseline--1";
    let record = bench.json(&format!("{wrong}.json"));
    let problems = [
        ".gitignore was changed",
        "README.md was changed",
        "src/More.elm is new",
    ];
    assert_eq!(record["problems"], json!(problems));
    assert_has(&bench.read(&format!("{wrong}.patch")), &["+more"]);
    assert_has(
        &bench.read(&format!("{wrong}.jsonl")),
        &["{\"type\":\"system\""],
    );
    bench.assert_untouched();
    // Nothing is left to do, and a plan would take the tasks away from the records
    assert_has(
        &bench.done(RUN),
        &["Sessions to run with claude-haiku-5-5: 0,"],
    );
    assert_eq!(bench.read("stand-in/sessions").lines().count(), 12);
    let (ended, said) = bench.ended("plan --config config.json");
    assert_eq!(ended.status.code(), Some(1), "{said}");
    assert_has(&said, &["has the records of a run"]);
    // Sessions of another model would not compare with these
    let (_, said) = bench.ended(&format!("{RUN} --repeat 2 --model other"));
    assert_has(&said, &["The run so far had\n", "\"model\":\"other\""]);

    let said = bench.done("report");
    assert_has(
        &said,
        &[
            "claude-haiku-5-5, Claude Code 2.1, elm_lsp 1.2.3 (",
            "6 pairs of sessions, 0 sessions left out",
            "  passed                           1         6\n",
            "  wrong-result                     2         0\n",
            "  cost in $                     0.20      0.10   -50 %, too few tasks for an interval",
            "  edits by hand                  2.0       0.0   -100 %",
            "  input tokens                  1000       600   -40 %",
            "  The server solves more in 5 tasks and less in 0, p = 0.062",
            "  rename-type                    0/1       1/1        -50 %",
            "  3                              1/6       6/6        -50 %",
        ],
    );
    let summary = bench.json("out/summary.json");
    assert_eq!(
        summary["groups"]["all"]["measures"][0]["changePercent"],
        -50.0
    );
    assert!(!summary.to_string().contains("Lib"));
    let picture = bench.read("out/report.svg");
    let shown = [
        ">1 of 6<",
        ">6 of 6<",
        ">+83 points<",
        ">$0.20<",
        ">2.0<",
        ">\u{2212}50 %<",
    ];
    assert_has(&picture, &shown);
}

#[test]
fn a_run_that_was_stopped_or_killed_goes_on_where_it_was() {
    let bench = Bench::new();
    bench.planned();
    for (hangs, stop, code) in [
        ("lsp add-variant", libc::SIGKILL, None),
        ("lsp add-variant", libc::SIGINT, Some(130)),
        ("build of lsp add-variant", libc::SIGINT, Some(130)),
    ] {
        bench.write("stand-in/hangs", hangs);
        let mut child = bench.command(RUN).spawn().unwrap();
        wait_until("a session hangs", || {
            bench.path("stand-in/processes").exists()
        });
        // So that its processes have been seen
        thread::sleep(Duration::from_millis(2500));
        signal(&child, stop);
        assert_eq!(child.wait().unwrap().code(), code);
        let processes = bench.read("stand-in/processes");
        for process in processes.split_whitespace() {
            if code.is_some() {
                wait_until("a process has ended", || !is_running(process));
            } else {
                assert!(is_running(process));
                Command::new("kill").args(["-9", process]).output().unwrap();
            }
        }
        fs::remove_file(bench.path("stand-in/processes")).unwrap();
        // The next run removes what a killed one has left
        assert_eq!(bench.places(), usize::from(code.is_none()));
        assert!(!bench.outcomes().contains_key("lsp add-variant"));
    }
    bench.write("stand-in/hangs", "");
    let before = bench.outcomes().len();
    let left = format!("Sessions to run with claude-haiku-5-5: {},", 12 - before);
    assert_has(&bench.done(RUN), &[&left]);
    assert_eq!(bench.outcomes().len(), 12);
    // The session that was stopped three times ran four times, and the others once
    assert_eq!(bench.read("stand-in/sessions").lines().count(), 15);
    bench.assert_untouched();
}

#[test]
fn a_session_that_says_nothing_about_its_arm_is_not_recorded() {
    let bench = Bench::new();
    bench.planned();
    // Where ps shows nothing, what a session starts could outlive it
    bench.program("blind/ps", "#!/bin/sh\nexit 1\n");
    let path = std::env::var("PATH").unwrap();
    let path = format!("{}:{path}", bench.path("blind").display());
    let blind = bench.command(RUN).env("PATH", path).output().unwrap();
    let said = String::from_utf8(blind.stderr).unwrap();
    assert_has(&said, &["\"ps -A\" does not list this process"]);

    bench.write("stand-in/knows", "SENTINEL-CLAUDE.md");
    let (ended, said) = bench.ended(RUN);
    assert_eq!(ended.status.code(), Some(1), "{said}");
    assert_has(
        &said,
        &["Sessions know of this machine's setup. One answered: SENTINEL-CLAUDE.md"],
    );
    assert_eq!(bench.read("stand-in/sessions"), "");

    bench.write("stand-in/knows", "NONE");
    let first = "lsp rename-field";
    bench.write("stand-in/limited", first);
    let (ended, said) = bench.ended(&format!("{RUN} --only field"));
    assert_eq!(ended.status.code(), Some(1), "{said}");
    let lost = "a session lost the API, and has no record: You hit your limit. It resets at 3pm.";
    assert_has(&said, &[lost]);
    // The next one would only lose it too
    assert_eq!(bench.read("stand-in/sessions").trim(), first);
    bench.write("stand-in/limited", "");

    bench.write("stand-in/next-version", "2.2");
    let (_, said) = bench.ended(&format!("{RUN} --only field"));
    assert_has(&said, &["Claude Code is another one by now: 2.2"]);
    assert_eq!(bench.outcomes(), BTreeMap::new());
    let (_, said) = bench.ended("report");
    assert_has(&said, &["Both arms have done no round yet"]);
    for file in ["version", "next-version"] {
        bench.write(&format!("stand-in/{file}"), "2.1");
    }
    bench.done(&format!("{RUN} --only field"));
    let passed = ["baseline rename-field", "lsp rename-field"];
    let passed = passed.map(|what| (what.to_string(), "passed".to_string()));
    assert_eq!(bench.outcomes(), passed.into());
    bench.assert_untouched();
}

#[test]
fn a_command_says_what_it_needs() {
    let bench = Bench::new();
    let cases = "
        play !! Usage: cargo run
        plan !! --config is missing
        run --config config.json !! This command takes no --config
        run --arms lsp,other !! --arms does not take lsp,other
        run --levels 0 !! --levels does not take 0
        run --repeat 0 !! --repeat is a number above 0, and not 0
        run --server stand-in/server !! out/plan.json: No such file
        report !! out/runs: No such file
        plan --config none.json !! none.json: No such file
    ";
    for case in cases.trim().lines() {
        let (arguments, expected) = case.trim().split_once(" !! ").unwrap();
        let (ended, said) = bench.ended(arguments);
        assert_eq!(ended.status.code(), Some(1), "{arguments}: {said}");
        assert_has(&said, &[expected]);
    }
    bench.write(
        "out/plan.json",
        r#"{ "benchmark": "old", "codebases": [] }"#,
    );
    let (_, said) = bench.ended(RUN);
    assert_has(&said, &["The plan is of another state of this benchmark"]);
}

#[test]
fn a_check_command_is_widened_by_what_it_can_build_besides() {
    let bench = Bench::new();
    for (file, text) in [
        (
            "Good.elm",
            "module Good exposing (..)\n\nimport Lib\n\nx = Lib.label\n",
        ),
        (
            "Bad.elm",
            "module Bad exposing (..)\n\nimport Nothing\n\nx = 1\n",
        ),
        ("Inner.elm", "module Inner exposing (..)\n\nx = 1\n"),
        (
            "Outer.elm",
            "module Outer exposing (..)\n\nimport Inner\n\nx = 1\n",
        ),
    ] {
        bench.write(&format!("project/src/{file}"), text);
    }
    bench.write(
        "project/tests/Suite.elm",
        "module Suite exposing (..)\n\nx = 1\n",
    );
    bench.git(&["add", "."]);
    bench.git(&["commit", "--quiet", "--amend", "--no-edit"]);
    let mut config = bench.json("config.json");
    let codebases = config["codebases"].as_array_mut().unwrap();
    codebases.push(codebases[0].clone());
    codebases[1]["label"] = json!("Again");
    bench.write("config.json", &config.to_string());
    let said = bench.done("entries --config config.json");
    assert_has(
        &said,
        &["Again: the check command compiles 5 of 10 modules"],
    );
    let widened = r#""check": ["./tools/elm","make","src/Main.elm","src/Good.elm","src/Outer.elm","--output=/dev/null"]"#;
    assert_has(
        &said,
        &["Small: the check command compiles 5 of 10 modules", widened],
    );
    bench.assert_untouched();
}

#[test]
fn a_plan_needs_a_check_command_that_leaves_the_sources_alone() {
    let bench = Bench::new();
    // The last one runs again, as it says what elm does where it finds its own cache locked
    let cases = "
        echo oops; exit 1 !! Small: before any change, the build fails:
        echo more >> README.md !! the check command writes README.md
        echo 'x = 1' > src/New.elm !! the check command writes src/New.elm
        [ -e ../once ] && exit; touch ../once; echo '(file is locked)'; exit 1 !! names no module
    ";
    for case in cases.trim().lines() {
        let (check, expected) = case.trim().split_once(" !! ").unwrap();
        let check = json!(["sh", "-c", check]);
        let config = json!({ "label": "Small", "repo": "project", "check": check });
        let config = json!({ "codebases": [config] });
        bench.write("config.json", &config.to_string());
        let (ended, said) = bench.ended("plan --config config.json");
        assert_eq!(ended.status.code(), Some(1), "{check}: {said}");
        assert_has(&said, &[expected]);
        assert!(!bench.path("out/plan.json").exists());
    }
    bench.assert_untouched();
}
