//! Measures whether Claude Code solves Elm refactorings more reliably, faster or cheaper with
//! the server than without it. See README.md.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::{env, path};

use checkout::Workplace;
use claude::{Arm, Settings};
use run::Request;

mod checkout;
mod claude;
mod config;
mod elm;
mod entries;
mod files;
mod isolation;
mod judge;
mod picture;
mod plan;
mod processes;
mod project;
mod report;
mod run;
mod server;
mod stats;
mod tasks;

const USAGE: &str = "Usage: cargo run --release -p benchmark -- <command> --out <dir> [options]

  plan      Pick a target for each task type and level in each codebase, and write plan.json
  run       Give each task to each arm in Claude Code, and write records to runs/
  report    Print the summary of the records, and write summary.json and report.svg
  entries   Find the modules that the check command of a codebase can compile besides

Options
  --out <dir>           Where the plan, the records and the report go
  --config <file>       The codebases to work on (plan, entries)
  --min-files <n>       The fewest files that a target involves (plan, default 5)
  --levels <list>       How many files the targets involve (plan, default 10,50), or which of
                        the planned levels to run (run)
  --only <text>         Only the tasks with this text in their id (run)
  --arms <list>         baseline, lsp or both (run, default both)
  --repeat <n>          Sessions for each task and arm (run, default 1)
  --concurrency <n>     Sessions at the same time (run, default 1)
  --model <id>          The model of every session (run, default claude-haiku-5-5)
  --effort <level>      How much the model thinks (run, default its own)
  --max-budget-usd <n>  What a session can spend (run, default 5)
  --timeout-min <n>     How long a session can take (run, default 20)
  --agent <path>        The program of Claude Code (run, default claude)
  --server <path>       The program of the server (run, default what cargo build --release made)

A run that was stopped with Ctrl-C goes on where it was when it is started again.";

/// The options of a command by their names, as they are given or with their defaults
struct Options(BTreeMap<String, String>);

impl Options {
    /// Reads the words behind a command that takes these options, some with a default
    fn read(words: &[String], known: &str) -> Result<Self, String> {
        let mut options = BTreeMap::new();
        for option in known.split(' ') {
            let (name, default) = option.split_once('=').unwrap_or((option, ""));
            options.insert(name.to_string(), default.to_string());
        }
        for pair in words.chunks(2) {
            let option = options.get_mut(&pair[0]);
            let option = option.ok_or(format!("This command takes no {}", pair[0]))?;
            let given = pair.get(1).ok_or(format!("{} needs a value", pair[0]))?;
            option.clone_from(given);
        }
        Ok(Self(options))
    }

    fn text(&self, name: &str) -> &str {
        self.0.get(name).map_or("", String::as_str)
    }

    fn path(&self, name: &str) -> Result<PathBuf, String> {
        path::absolute(self.text(name)).map_err(|_| format!("{name} is missing"))
    }

    fn number<T: FromStr + PartialOrd + Default>(&self, name: &str) -> Result<T, String> {
        let given = self.text(name);
        let number = given.parse().ok().filter(|it| *it > T::default());
        number.ok_or(format!("{name} is a number above 0, and not {given}"))
    }

    /// The items of a list, each of them once and in their order
    fn list<T: Ord>(&self, name: &str, read: impl Fn(&str) -> Option<T>) -> Result<Vec<T>, String> {
        let given = self.text(name);
        let words = given.split(',').filter(|word| !word.is_empty());
        let items: Option<BTreeSet<T>> = words.map(read).collect();
        let items = items.ok_or(format!("{name} does not take {given}"))?;
        Ok(items.into_iter().collect())
    }

    fn levels(&self) -> Result<Vec<usize>, String> {
        let level = |given: &str| given.parse().ok().filter(|level| *level > 0);
        self.list("--levels", level)
    }
}

fn plan(words: &[String]) -> Result<(), String> {
    let known = "--out --config --min-files=5 --levels=10,50";
    let options = Options::read(words, known)?;
    let (levels, least) = (options.levels()?, options.number("--min-files")?);
    let codebases = config::load(&options.path("--config")?)?;
    plan::write(&options.path("--out")?, &codebases, least, &levels)
}

fn entries(words: &[String]) -> Result<(), String> {
    let options = Options::read(words, "--out --config")?;
    let codebases = config::load(&options.path("--config")?)?;
    let workplace = Workplace::take(&options.path("--out")?)?;
    workplace.in_each(&codebases, entries::find).map(drop)
}

fn run(words: &[String]) -> Result<(), String> {
    let known = "--out --only --levels --arms=baseline,lsp --repeat=1 --concurrency=1 \
                 --model=claude-haiku-5-5 --effort --max-budget-usd=5 --timeout-min=20 \
                 --agent=claude --server";
    let options = Options::read(words, known)?;
    let arm = |name: &str| Arm::ALL.into_iter().find(|arm| arm.name() == name);
    let request = Request {
        arms: options.list("--arms", arm)?,
        repeat: options.number("--repeat")?,
        concurrency: options.number("--concurrency")?,
        only: options.text("--only").to_string(),
        levels: options.levels()?,
        agent: match options.text("--agent") {
            path if path.contains('/') => options.path("--agent")?,
            // A bare name is looked for on PATH
            name => name.into(),
        },
        server: match options.text("--server") {
            "" => server::built()?,
            _ => options.path("--server")?,
        },
        settings: Settings {
            model: options.text("--model").to_string(),
            effort: options.text("--effort").to_string(),
            max_budget_usd: options.number("--max-budget-usd")?,
            timeout_min: options.number("--timeout-min")?,
        },
    };
    run::run(&options.path("--out")?, &request)
}

fn report(words: &[String]) -> Result<(), String> {
    report::report(&Options::read(words, "--out")?.path("--out")?)
}

/// Takes out what would lead git to another repository, and all settings of Claude Code but
/// what it needs to log in
fn clean_environment() {
    let login = ["CONFIG_DIR", "OAUTH", "_USE_", "_AUTH", "_CLIENT_"];
    let is_kept = |name: &str| match name.split('_').next() {
        Some("GIT") => name.starts_with("GIT_CONFIG"),
        Some("CLAUDE" | "CLAUDECODE") => login.iter().any(|part| name.contains(part)),
        _ => !name.contains("THINKING"),
    };
    for (name, _) in env::vars_os() {
        if name.to_str().is_some_and(|name| !is_kept(name)) {
            env::remove_var(name);
        }
    }
}

fn main() -> ExitCode {
    clean_environment();
    processes::stop_on_signals();
    let words: Vec<String> = env::args().skip(1).collect();
    let done = match words.first().map(String::as_str) {
        Some("plan") => plan(&words[1..]),
        Some("run") => run(&words[1..]),
        Some("report") => report(&words[1..]),
        Some("entries") => entries(&words[1..]),
        _ => Err(USAGE.to_string()),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) if processes::is_stopped() => {
            eprintln!("Interrupted, with all that ran. The same command goes on from here.");
            ExitCode::from(130)
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
