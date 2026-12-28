//! Gives each task to each arm, and records what came of it

use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::thread;

use crate::checkout::{Checkout, Workplace};
use crate::claude::{Arm, Claude, Figures, Settings, TOOLS};
use crate::config::Codebase;
use crate::files::{at, read, write, write_json};
use crate::judge::verdict;
use crate::plan::{own_state, Plan, Task};
use crate::processes::{check_that_processes_are_seen, is_stopped};
use crate::{isolation, server};

/// What all sessions of a run have in common. The figures of others cannot stand beside them,
/// so a run that goes on has to have the same.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Kept {
    #[serde(flatten)]
    pub settings: Settings,
    /// The state of this program
    benchmark: String,
    /// The version of Claude Code
    pub agent: String,
    pub server: String,
}

pub const PASSED: &str = "passed";

#[derive(Debug, Serialize, Deserialize)]
pub struct Record {
    /// Its id
    pub task: String,
    pub arm: Arm,
    pub repetition: usize,
    /// "passed", or how the session failed
    pub outcome: String,
    pub problems: Vec<String>,
    #[serde(flatten)]
    pub figures: Figures,
}

/// What a run is asked for
pub struct Request {
    pub settings: Settings,
    /// The programs of Claude Code and of the server
    pub agent: PathBuf,
    pub server: PathBuf,
    pub arms: Vec<Arm>,
    pub repeat: usize,
    pub concurrency: usize,
    /// A part of the ids of the tasks
    pub only: String,
    /// None for all of the plan
    pub levels: Vec<usize>,
}

struct Job<'p> {
    codebase: &'p Codebase,
    task: &'p Task,
    arm: Arm,
    repetition: usize,
}

impl Job<'_> {
    fn name(&self) -> String {
        let (task, arm) = (self.task.id.replace('/', "--"), self.arm.name());
        format!("{task}--{arm}--{}", self.repetition)
    }

    /// Its record, its transcript or its patch
    fn file(&self, out: &Path, kind: &str) -> PathBuf {
        out.join(format!("runs/{}.{kind}", self.name()))
    }
}

/// The sessions to run, round by round, with the arms in turn: what slows a machine or the API
/// down for a while must not fall on one of them alone
fn jobs<'p>(plan: &'p Plan, request: &Request) -> Vec<Job<'p>> {
    let of = |level: &usize| request.levels.is_empty() || request.levels.contains(level);
    let is_asked = |task: &Task| task.id.contains(&request.only) && of(&task.level);
    let all = plan.codebases.iter();
    let all = all.flat_map(|it| it.tasks.iter().map(|task| (&it.codebase, task)));
    let tasks: Vec<_> = all.filter(|(_, task)| is_asked(task)).collect();
    let mut jobs = Vec::new();
    for repetition in 1..=request.repeat {
        for (at, (codebase, task)) in tasks.iter().enumerate() {
            for turn in 0..request.arms.len() {
                let arm = request.arms[(turn + at + repetition) % request.arms.len()];
                jobs.push(Job {
                    codebase,
                    task,
                    arm,
                    repetition,
                });
            }
        }
    }
    jobs
}

/// The records of the sessions so far
pub fn records(out: &Path) -> Result<Vec<Record>, String> {
    let runs = out.join("runs");
    let files = fs::read_dir(&runs).map_err(at(&runs))?.flatten();
    let mut paths: Vec<_> = files.map(|file| file.path()).collect();
    paths.retain(|path| path.extension().is_some_and(|it| it == "json"));
    paths.sort();
    paths.iter().map(|path| read(path)).collect()
}

/// Runs one session in a checkout of its own, and records it. Fails where it says nothing about
/// its arm.
fn record(job: &Job, claude: &Claude, out: &Path, place: &Path) -> Result<(), String> {
    let (codebase, task) = (job.codebase, job.task);
    let checkout = Checkout::open(codebase, place)?;
    if let Some(problem) = checkout.build(&codebase.check)?.problem() {
        return Err(format!("before the session, {problem}"));
    }
    let asked = (job.arm, &TOOLS[..], &*task.change.prompt);
    let session = claude.session(asked, &checkout.root(), &job.file(out, "jsonl"))?;
    if let Some(why) = session.lost() {
        return Err(why);
    }
    // What cannot be judged or built was broken by the session, as the plan did both
    let found = verdict(&checkout, &task.change).unwrap_or_else(|error| vec![error]);
    let built = checkout.build(&codebase.check);
    let built = built.map_or_else(Some, |built| built.problem());
    if is_stopped() {
        return Err("interrupted".to_string());
    }
    let patch = checkout.patch().unwrap_or_default();
    write(&job.file(out, "patch"), &patch)?;
    let outcome = match session.answer() {
        Err(failure) => failure,
        Ok(_) if built.is_some() => "does-not-compile",
        Ok(_) if !found.is_empty() => "wrong-result",
        Ok(_) => PASSED,
    };
    let record = Record {
        task: task.id.clone(),
        arm: job.arm,
        repetition: job.repetition,
        outcome: outcome.to_string(),
        problems: built.into_iter().chain(found).collect(),
        figures: session.figures(),
    };
    write_json(&job.file(out, "json"), &record)?;
    println!("{}  {outcome}  {:.0} s", job.name(), record.figures.seconds);
    Ok(())
}

/// Claude Code as every session of the run has it. Fails where the run so far had something else,
/// or where sessions know of this machine's setup.
fn prepared(request: &Request, out: &Path, place: &Path) -> Result<Claude, String> {
    // A copy of the server, so that a build in the meantime changes nothing
    let server = place.join("elm_lsp");
    fs::copy(&request.server, &server).map_err(at(&request.server))?;
    let claude = Claude {
        program: request.agent.clone(),
        server,
        settings: request.settings.clone(),
        version: OnceLock::new(),
    };
    let now = Kept {
        settings: request.settings.clone(),
        benchmark: own_state()?,
        agent: isolation::check(&claude, &place.join("isolation"))?,
        server: server::version(&claude.server)?,
    };
    let kept = out.join("run.json");
    if kept.exists() {
        let before: Kept = read(&kept)?;
        if before != now {
            let (before, now) = (json!(before), json!(now));
            let problem = format!("The run so far had\n{before}\nand not\n{now}");
            return Err(problem + "\nUse another --out.");
        }
    }
    write_json(&kept, &now)?;
    Ok(claude)
}

/// Runs the sessions of a plan that have no record yet
pub fn run(out: &Path, request: &Request) -> Result<(), String> {
    let plan: Plan = read(&out.join("plan.json"))?;
    if plan.benchmark != own_state()? {
        let problem = "The plan is of another state of this benchmark, which may judge otherwise.";
        return Err(format!("{problem} Plan again, in another --out."));
    }
    let workplace = Workplace::take(out)?;
    let mut jobs = jobs(&plan, request);
    jobs.retain(|job| !job.file(out, "json").exists());
    let settings = &request.settings;
    let (count, model, budget) = (jobs.len(), &settings.model, settings.max_budget_usd);
    println!("Sessions to run with {model}: {count}, for ${budget} each at most");
    if jobs.is_empty() {
        return Ok(());
    }
    check_that_processes_are_seen()?;
    let claude = prepared(request, out, &workplace.directory)?;
    let (next, failure) = (AtomicUsize::new(0), OnceLock::new());
    let work = || loop {
        let at = next.fetch_add(1, Ordering::Relaxed);
        let Some(job) = jobs.get(at) else { return };
        let place = workplace.directory.join(at.to_string());
        if let Err(error) = record(job, &claude, out, &place) {
            // The other workers finish the sessions that they are at
            next.store(jobs.len(), Ordering::Relaxed);
            failure.get_or_init(|| format!("{}: {error}", job.name()));
        }
    };
    let workers = request.concurrency.min(jobs.len());
    thread::scope(|scope| (0..workers).for_each(|_| drop(scope.spawn(work))));
    failure.into_inner().map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::judge::Freedom;
    use crate::plan::Planned;
    use crate::tasks::{Change, Edits};

    fn plan(ids: &[&str]) -> Plan {
        let task = |id: &&str| {
            let level = id.rsplit('/').next().unwrap().parse().unwrap();
            let (id, change) = (
                id.to_string(),
                Change::new(String::new(), Edits::new(), Freedom::None),
            );
            Task {
                id,
                level,
                files: level,
                change,
            }
        };
        let codebase = r#"{ "label": "App", "repo": "/app", "check": ["elm"] }"#;
        let codebase = serde_json::from_str(codebase).unwrap();
        let tasks = ids.iter().map(task).collect();
        let codebases = vec![Planned { codebase, tasks }];
        Plan {
            benchmark: String::new(),
            codebases,
        }
    }

    /// The names of the sessions that a run is about
    fn names(
        plan: &Plan,
        arms: &[Arm],
        repeat: usize,
        only: &str,
        levels: &[usize],
    ) -> Vec<String> {
        let request = Request {
            settings: Settings::default(),
            agent: PathBuf::new(),
            server: PathBuf::new(),
            arms: arms.to_vec(),
            repeat,
            concurrency: 1,
            only: only.to_string(),
            levels: levels.to_vec(),
        };
        jobs(plan, &request).iter().map(Job::name).collect()
    }

    #[test]
    fn each_arm_comes_first_as_often_as_the_other() {
        let plan = plan(&["App/one/10", "App/two/10"]);
        let expected = "
            App--one--10--lsp--1
            App--one--10--baseline--1
            App--two--10--baseline--1
            App--two--10--lsp--1
            App--one--10--baseline--2
            App--one--10--lsp--2
            App--two--10--lsp--2
            App--two--10--baseline--2
        ";
        let expected: Vec<&str> = expected.split_whitespace().collect();
        assert_eq!(names(&plan, &Arm::ALL, 2, "", &[]), expected);
        assert_eq!(names(&plan, &[Arm::Lsp], 2, "", &[]).len(), 4);
    }

    #[test]
    fn a_part_of_the_plan_can_be_asked_for() {
        let plan = plan(&["App/one/10", "App/one/50", "App/two/50"]);
        let count = |only, levels: &[usize]| names(&plan, &[Arm::Lsp], 1, only, levels).len();
        assert_eq!(count("", &[]), 3);
        assert_eq!(count("one", &[]), 2);
        assert_eq!(count("one", &[50]), 1);
        assert_eq!(count("three", &[]), 0);
    }
}
