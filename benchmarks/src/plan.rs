//! Picks the tasks: in each codebase one target per type and level, whose solution does to a
//! real build what the task says

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;
use std::{env, fs};

use crate::checkout::{Checkout, Workplace};
use crate::config::{below, Codebase};
use crate::files::{at, digest, write_json};
use crate::judge::verdict;
use crate::project::Project;
use crate::tasks::{edited, Change, TYPES};

/// How many targets a level tries in vain before it goes without one. Each trial is a build.
const MOST_TRIALS: usize = 5;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    /// Its codebase, type and level, with a slash between them
    pub id: String,
    /// How many files a target of the level has to involve, and how many this one does
    pub level: usize,
    pub files: usize,
    #[serde(flatten)]
    pub change: Change,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Planned {
    /// With the commit that was planned for
    pub codebase: Codebase,
    pub tasks: Vec<Task>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Plan {
    /// The state of this program. Another one could ask or judge otherwise.
    pub benchmark: String,
    pub codebases: Vec<Planned>,
}

/// The state of this program
pub fn own_state() -> Result<String, String> {
    let own = env::current_exe().map_err(|error| error.to_string())?;
    Ok(digest(&fs::read(&own).map_err(at(&own))?))
}

/// The module that each word of a check command names, if any
pub fn named(check: &[String], project: &Project) -> Vec<Option<usize>> {
    let module = |word: &String| {
        let (file, mut modules) = (below(Path::new(word))?, project.modules.iter());
        modules.position(|module| Path::new(&module.file) == file)
    };
    check.iter().map(module).collect()
}

/// The project of a checkout, and the modules that its check command compiles, once a build has
/// shown that it works and that it leaves every source alone
pub fn survey(checkout: &Checkout) -> Result<(Project, BTreeSet<usize>), String> {
    let check = &checkout.codebase.check;
    if let Some(problem) = checkout.build(check)?.problem() {
        return Err(format!("before any change, {problem}"));
    }
    if let Some(file) = checkout.changes()?.first() {
        let problem = format!("the check command writes {}", file.display());
        return Err(problem + ". Commit what it generates, or have git ignore it.");
    }
    let project = Project::read(&checkout.root())?;
    let compiled = project.reached_from(named(check, &project).into_iter().flatten());
    let problem = "the check command names no module in a word of its own, as src/Main.elm";
    let is_told = (!compiled.is_empty()).then_some((project, compiled));
    is_told.ok_or(problem.to_string())
}

/// Whether the solution compiles, or breaks the build where the task has more to it, and is
/// what the judge expects after that build
fn holds(checkout: &Checkout, change: &Change) -> Result<bool, String> {
    for (file, edits) in &change.solution {
        let path = checkout.root().join(file);
        let text = fs::read_to_string(&path).map_err(at(&path))?;
        fs::write(&path, edited(&text.replace("\r\n", "\n"), edits)).map_err(at(&path))?;
    }
    let built = checkout.build(&checkout.codebase.check)?;
    let problems = verdict(checkout, change)?;
    checkout.restore()?;
    let is_as_told = built.problem().is_some() == change.freedom.has_more_to_do();
    Ok(is_as_told && !built.is_late && problems.is_empty())
}

/// How far apart two sizes lie by their ratio, in thousandths: 10 and 20 files as far as 50
/// and 100
fn apart(one: usize, other: usize) -> usize {
    1000 * one.max(other) / one.min(other)
}

/// Which target each level gets, by its place in `sizes`: the nearest one that `holds`. From the
/// highest level down, each target is smaller than the one before, and nearer to its own level
/// than to that one: 48 files beside 50 tell nothing that 50 do not.
fn pick(
    sizes: &[usize],
    levels: &[usize],
    mut holds: impl FnMut(usize) -> Result<bool, String>,
) -> Result<Vec<(usize, usize)>, String> {
    // More files than any project has
    let (mut picked, mut above) = (Vec::new(), 1_000_000);
    for level in levels.iter().rev() {
        let from_level = |target: &usize| apart(sizes[*target], *level);
        let mut fitting: Vec<usize> = (0..sizes.len()).collect();
        fitting.retain(|it| sizes[*it] < above && from_level(it) < apart(sizes[*it], above));
        fitting.sort_by_key(from_level);
        for target in fitting.into_iter().take(MOST_TRIALS) {
            if holds(target)? {
                picked.push((*level, target));
                above = sizes[target];
                break;
            }
        }
    }
    Ok(picked)
}

/// A command as it is typed in a shell
fn typed(words: &[String]) -> String {
    let is_plain = |letter: char| letter.is_alphanumeric() || "-_./=:,@%+".contains(letter);
    let typed = words.iter().map(|word| match word.chars().all(is_plain) {
        true if !word.is_empty() => word.clone(),
        _ => format!("'{}'", word.replace('\'', r"'\''")),
    });
    typed.collect::<Vec<_>>().join(" ")
}

fn planned(checkout: &Checkout, least: usize, levels: &[usize]) -> Result<Planned, String> {
    let (project, compiled) = survey(checkout)?;
    let (all, some) = (project.modules.len(), compiled.len());
    let label = &checkout.codebase.label;
    println!("{label}: {all} modules, {some} of them compiled");
    let project = project.within(&compiled);
    let closing = format!(
        "\n\nChange nothing else. The project compiles with `{}`, run from the current directory. \
         It must still compile when you are done. Do not create commits.",
        typed(&checkout.codebase.check)
    );
    let mut tasks = Vec::new();
    for (id, find) in TYPES {
        let mut targets = find(&project);
        targets.retain(|target| target.size >= least && target.is_checked(&project));
        let sizes: Vec<usize> = targets.iter().map(|target| target.size).collect();
        let picked = pick(&sizes, levels, |it| holds(checkout, &targets[it].change()))?;
        let files: Vec<usize> = picked.iter().map(|(_, it)| sizes[*it]).collect();
        let count = targets.len();
        println!("  {id}: {count} targets, those picked with {files:?} files");
        for (level, target) in picked {
            let mut change = targets[target].change();
            change.prompt += &closing;
            let (id, files) = (format!("{label}/{id}/{level}"), sizes[target]);
            tasks.push(Task {
                id,
                level,
                files,
                change,
            });
        }
    }
    let mut codebase = checkout.codebase.clone();
    codebase.r#ref = checkout.commit.clone();
    Ok(Planned { codebase, tasks })
}

/// Writes the plan of these codebases. The same commit gives the same plan each time.
pub fn write(out: &Path, from: &[Codebase], least: usize, levels: &[usize]) -> Result<(), String> {
    let workplace = Workplace::take(out)?;
    if out.join("run.json").exists() {
        return Err("The output has the records of a run. A new plan needs a new --out.".into());
    }
    let plan = Plan {
        benchmark: own_state()?,
        codebases: workplace.in_each(from, |checkout| planned(checkout, least, levels))?,
    };
    write_json(&out.join("plan.json"), &plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::tests::project;

    #[test]
    fn a_command_is_shown_as_a_shell_takes_it() {
        let words = [
            "./bin/elm",
            "make",
            "src/My App.elm",
            "it's",
            "",
            "--output=/dev/null",
        ];
        let shown = r"./bin/elm make 'src/My App.elm' 'it'\''s' '' --output=/dev/null";
        assert_eq!(typed(&words.map(String::from)), shown);
    }

    #[test]
    fn the_words_of_a_check_command_name_modules() {
        let project = project(&[
            ("Main.elm", "module Main exposing (..)\n"),
            ("Other.elm", "module Other exposing (..)\n"),
        ]);
        let check = ["elm", "./src/Other.elm", "src/Main.elm --debug", "src"].map(String::from);
        assert_eq!(named(&check, &project), [None, Some(1), None, None]);
    }

    /// The size of the target of each level that has one
    fn picks(sizes: &[usize], levels: &[usize]) -> Vec<(usize, usize)> {
        let picked = pick(sizes, levels, |_| Ok(true)).unwrap().into_iter();
        picked
            .map(|(level, target)| (level, sizes[target]))
            .collect()
    }

    #[test]
    fn each_level_gets_the_nearest_target_that_tells_something_of_its_own() {
        assert_eq!(
            picks(&[9, 11, 40, 60, 200], &[10, 50]),
            [(50, 60), (10, 11)]
        );
        assert_eq!(picks(&[22, 21, 11, 10], &[10, 50]), [(50, 22), (10, 10)]);
        // The middle level has nothing that lies nearer to it than to the target above
        assert_eq!(
            picks(&[22, 21, 11, 10], &[10, 50, 100]),
            [(100, 22), (10, 10)]
        );
        // Neither has a level that finds nothing smaller than the target above
        assert_eq!(picks(&[30, 400], &[50, 100]), [(100, 30)]);
        assert_eq!(picks(&[60, 60, 60], &[10, 50]), [(50, 60)]);
        assert_eq!(picks(&[], &[10, 50]), []);
    }

    #[test]
    fn the_next_target_takes_the_place_of_one_that_does_not_hold() {
        let sizes = [50, 49, 52, 10];
        let picked = pick(&sizes, &[10, 50], |target| Ok(target != 0)).unwrap();
        assert_eq!(picked, [(50, 1), (10, 3)]);
        let mut trials = 0;
        let none = pick(&[50; 9], &[50], |_| {
            trials += 1;
            Ok(false)
        });
        assert_eq!((none.unwrap(), trials), (vec![], MOST_TRIALS));
        let failed = pick(&sizes, &[50], |_| Err("it hangs".to_string()));
        assert_eq!(failed, Err("it hangs".to_string()));
    }
}
