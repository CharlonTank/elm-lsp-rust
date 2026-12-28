//! Sums the records of a run up over its pairs: the sessions of both arms that did the same task
//! in the same round. File names, symbols and prompts stay out, so that the report of a private
//! codebase can be shown.

use serde::Serialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;

use crate::claude::Arm;
use crate::files::{read, write, write_json};
use crate::picture::drawn;
use crate::run::{records, Kept, Record, PASSED};
use crate::stats::{chance, change, interval, total, Sums};

type Figure = fn(&Record) -> Option<f64>;

/// What a session takes, in each way that counts, with the digits that tell something
const MEASURES: [(&str, usize, Figure); 5] = [
    ("cost in $", 2, |it| it.figures.cost_usd),
    ("seconds", 0, |it| Some(it.figures.seconds)),
    ("edits by hand", 1, |it| Some(edits(it))),
    ("input tokens", 0, |it| it.figures.input_tokens),
    ("output tokens", 0, |it| it.figures.output_tokens),
];

fn edits(record: &Record) -> f64 {
    let calls = ["Edit", "Write"].map(|tool| record.figures.tool_calls.get(tool));
    calls.into_iter().flatten().sum::<usize>() as f64
}

/// What a session takes on average, over the pairs where both have the figure
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Measure {
    name: &'static str,
    #[serde(skip)]
    digits: usize,
    pairs: usize,
    /// Of the baseline and of the other arm
    pub means: Sums,
    change_percent: Option<f64>,
    /// Where the change lies with a certainty of 95 %
    interval: Option<[f64; 2]>,
}

/// What some of the pairs came to. The first of two figures is that of the baseline.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Group {
    name: String,
    pub tasks: usize,
    pub pairs: usize,
    pub solved: [usize; 2],
    /// In how many tasks an arm solved more of its sessions than the other one
    pub solved_more: [usize; 2],
    /// How likely a split like that is where the arms are alike
    chance: f64,
    /// How many of all its sessions ended in which way
    outcomes: BTreeMap<String, [usize; 2]>,
    pub measures: Vec<Measure>,
}

type Pair<'r> = [&'r Record; 2];

/// The rounds that both arms have done. The others would weigh on one of them alone.
fn pairs(records: &[Record]) -> Vec<Pair<'_>> {
    let mut rounds: BTreeMap<_, [Option<&Record>; 2]> = BTreeMap::new();
    for record in records {
        let round = rounds.entry((&record.task, record.repetition));
        round.or_default()[record.arm as usize] = Some(record);
    }
    let pair = |[one, other]: [Option<_>; 2]| Some([one?, other?]);
    rounds.into_values().filter_map(pair).collect()
}

/// What each task took in both arms, over its pairs where both have the figure, and the number
/// of those pairs
fn by_task(pairs: &[Pair], figure: impl Fn(&Record) -> Option<f64>) -> (Vec<Sums>, usize) {
    let (mut tasks, mut count) = (BTreeMap::new(), 0);
    for [one, other] in pairs {
        if let (Some(without), Some(with)) = (figure(one), figure(other)) {
            let sums: &mut Sums = tasks.entry(&one.task).or_default();
            *sums = [sums[0] + without, sums[1] + with];
            count += 1;
        }
    }
    (tasks.into_values().collect(), count)
}

impl Measure {
    fn of(pairs: &[Pair], (name, digits, figure): (&'static str, usize, Figure)) -> Self {
        let (tasks, pairs) = by_task(pairs, figure);
        let total = total(tasks.iter().copied());
        Self {
            name,
            digits,
            pairs,
            means: total.map(|sum| sum / pairs.max(1) as f64),
            change_percent: change(total),
            interval: interval(&tasks),
        }
    }

    pub fn shown(&self) -> [String; 2] {
        self.means.map(|mean| format!("{mean:.*}", self.digits))
    }

    pub fn change(&self) -> String {
        let change = self.change_percent.map(|change| format!("{change:+.0} %"));
        change.unwrap_or("n/a".to_string())
    }

    pub fn certainty(&self) -> String {
        let interval = self.interval;
        let interval =
            interval.map(|[low, high]| format!("95 % interval {low:+.0} to {high:+.0} %"));
        interval.unwrap_or("too few tasks for an interval".to_string())
    }
}

impl Group {
    fn of(name: &str, pairs: &[Pair]) -> Self {
        let mut outcomes: BTreeMap<String, [usize; 2]> = BTreeMap::new();
        for (arm, record) in pairs.iter().flat_map(|pair| pair.iter().enumerate()) {
            outcomes.entry(record.outcome.clone()).or_default()[arm] += 1;
        }
        let (tasks, _) = by_task(pairs, |it| Some(f64::from(it.outcome == PASSED)));
        let more = |one: usize, other: usize| tasks.iter().filter(|it| it[one] > it[other]).count();
        let solved_more = [more(0, 1), more(1, 0)];
        Self {
            name: name.to_string(),
            tasks: tasks.len(),
            pairs: pairs.len(),
            solved: outcomes.get(PASSED).copied().unwrap_or_default(),
            solved_more,
            chance: chance(solved_more[0], solved_more[1]),
            outcomes,
            measures: MEASURES.map(|measure| Measure::of(pairs, measure)).into(),
        }
    }

    fn print(&self) {
        row("", Arm::ALL.map(Arm::name), "");
        for (outcome, sessions) in &self.outcomes {
            row(outcome, sessions.map(|count| count.to_string()), "");
        }
        for it in &self.measures {
            let note = format!("{}, {}", it.change(), it.certainty());
            row(it.name, it.shown(), &note);
        }
        let ([less, more], chance) = (self.solved_more, self.chance);
        println!("\n  The server solves more in {more} tasks and less in {less}, p = {chance:.3}");
    }

    /// The most important figures alone
    fn print_line(&self) {
        let changes = self.measures.iter().take(3);
        let changes = changes.map(|it| format!("{:>10}", it.change()));
        let solved = self.solved.map(|solved| format!("{solved}/{}", self.pairs));
        row(&self.name, solved, &changes.collect::<String>());
    }
}

fn row<T: std::fmt::Display>(name: &str, [one, other]: [T; 2], note: &str) {
    let row = format!("  {name:<24}{one:>10}{other:>10}   {note}");
    println!("{}", row.trim_end());
}

/// The pairs in groups, by a part of the id of their task: its type or its level
fn grouped(pairs: &[Pair], part: usize) -> Vec<Group> {
    let mut groups: BTreeMap<(usize, &str), Vec<Pair>> = BTreeMap::new();
    for pair in pairs {
        let name = pair[0].task.split('/').nth(part).unwrap_or_default();
        // Levels in the order of numbers
        let number = name.parse().unwrap_or_default();
        groups.entry((number, name)).or_default().push(*pair);
    }
    let group = |((_, name), pairs): (&(usize, &str), &Vec<Pair>)| Group::of(name, pairs);
    groups.iter().map(group).collect()
}

/// Prints the summary of a run, and writes it with its picture
pub fn report(out: &Path) -> Result<(), String> {
    let (records, run): (_, Kept) = (records(out)?, read(&out.join("run.json"))?);
    let pairs = pairs(&records);
    if pairs.is_empty() {
        return Err("Both arms have done no round yet".to_string());
    }
    // The sessions whose round the other arm has not done are left out
    let (count, unpaired) = (pairs.len(), records.len() - 2 * pairs.len());
    let model = format!("{} {}", run.settings.model, run.settings.effort);
    let (model, agent, server) = (model.trim(), &run.agent, &run.server);
    println!("{model}, Claude Code {agent}, {server}");
    println!("{count} pairs of sessions, {unpaired} sessions left out\n");
    let all = Group::of("all", &pairs);
    let (types, levels) = (grouped(&pairs, 1), grouped(&pairs, 2));
    all.print();
    println!("\n  Solved, and the change of cost, seconds and edits by hand");
    types.iter().chain(&levels).for_each(Group::print_line);
    let picture = out.join("report.svg");
    write(&picture, &drawn(&all, model))?;
    println!("\nWritten: {}", picture.display());
    let groups = json!({ "all": all, "types": types, "levels": levels });
    let summary = json!({ "run": run, "unpaired": unpaired, "groups": groups });
    write_json(&out.join("summary.json"), &summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::Figures;

    /// The records of a table: a task with its round, and what each arm came to, took and cost
    fn records(table: &str) -> Vec<Record> {
        let mut records = Vec::new();
        for line in table.trim().lines() {
            let mut sessions = line.split('|').map(str::trim);
            let (task, repetition) = sessions.next().unwrap().split_once('#').unwrap();
            for (arm, session) in Arm::ALL.into_iter().zip(sessions) {
                let words: Vec<&str> = session.split_whitespace().collect();
                let [outcome, seconds, cost, edits] = words[..] else {
                    continue;
                };
                let tool_calls = [("Edit", edits), ("Write", "1"), ("Bash", "9")];
                let tool_calls =
                    tool_calls.map(|(tool, count)| (tool.into(), count.parse().unwrap()));
                let figures = Figures {
                    seconds: seconds.parse().unwrap(),
                    cost_usd: cost.parse().ok(),
                    tool_calls: tool_calls.into(),
                    ..Figures::default()
                };
                let (task, outcome, problems) = (task.to_string(), outcome.to_string(), Vec::new());
                let repetition = repetition.parse().unwrap();
                records.push(Record {
                    task,
                    arm,
                    repetition,
                    outcome,
                    problems,
                    figures,
                });
            }
        }
        records
    }

    /// The last one is a round that the server's arm has not done
    const SESSIONS: &str = "
        A/rename-type/20#1   | passed 100 1.0 2       | passed 50 0.5 2
        A/rename-type/20#2   | time-limit 120 none 2  | passed 60 0.6 2
        A/rename-type/100#1  | wrong-result 200 2.0 2 | passed 100 1.0 2
        A/move-function/20#1 | passed 80 0.8 2        | does-not-compile 100 1.2 2
        A/move-function/20#2 | passed 9000 90 2       |
    ";

    #[test]
    fn the_arms_are_compared_over_their_pairs() {
        let records = records(SESSIONS);
        let all = Group::of("all", &pairs(&records));
        assert_eq!((all.tasks, all.pairs, all.solved), (3, 4, [2, 3]));
        assert_eq!((all.solved_more, all.chance), ([1, 2], 1.0));
        let outcomes: Vec<_> = all
            .outcomes
            .iter()
            .map(|(how, count)| (&**how, *count))
            .collect();
        let expected = [
            ("does-not-compile", [0, 1]),
            ("passed", [2, 3]),
            ("time-limit", [1, 0]),
            ("wrong-result", [1, 0]),
        ];
        assert_eq!(outcomes, expected);
        let told = |it: &Measure| (it.pairs, it.shown().join(" "), it.change());
        let expected = [
            // A session that was cut off has no cost, so its pair says nothing about it
            (3, "1.27 0.90", "-29 %"),
            (4, "125 78", "-38 %"),
            (4, "3.0 3.0", "+0 %"),
            (0, "0 0", "n/a"),
            (0, "0 0", "n/a"),
        ];
        let expected =
            expected.map(|(pairs, means, change)| (pairs, means.to_string(), change.to_string()));
        assert_eq!(all.measures.iter().map(told).collect::<Vec<_>>(), expected);
        assert_eq!(all.measures[0].certainty(), "too few tasks for an interval");
    }

    #[test]
    fn pairs_are_grouped_by_a_part_of_the_id_of_their_task() {
        let records = records(SESSIONS);
        let told = |part| {
            let groups = grouped(&pairs(&records), part).into_iter();
            let told =
                groups.map(|it| format!("{} {} {}", it.name, it.pairs, it.measures[1].change()));
            told.collect::<Vec<_>>().join(", ")
        };
        assert_eq!(told(1), "move-function 1 +25 %, rename-type 3 -50 %");
        assert_eq!(told(2), "20 3 -30 %, 100 1 -50 %");
    }

    #[test]
    fn a_change_has_an_interval_where_there_are_enough_tasks() {
        let pair = |task: usize| {
            let cost = 1.0 + task as f64 / 10.0;
            format!("A/rename-type/{task}#1 | passed 10 {cost} 0 | passed 10 0.6 0\n")
        };
        let records = records(&(0..12).map(pair).collect::<String>());
        let cost = Measure::of(&pairs(&records), MEASURES[0]);
        let [low, high] = cost.interval.unwrap();
        assert!(
            -70.0 < low && low < -61.5 && -61.0 < high && high < -50.0,
            "{low} {high}"
        );
        let shown = format!("-61 %, 95 % interval -{:.0} to -{:.0} %", -low, -high);
        assert_eq!(format!("{}, {}", cost.change(), cost.certainty()), shown);
    }
}
