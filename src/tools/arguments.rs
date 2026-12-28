//! The tool that changes what a function or a variant takes

use serde::Deserialize;

use super::names::check_name;
use super::shape::{Field, Shape};
use super::work::Work;
use super::{elm_file, Tool};
use crate::asking::raising::Place;
use crate::failure::Outcome;
use crate::wording::name_of;
use crate::workspace::{Argument, Workspace};

#[derive(Deserialize)]
struct ChangeOfArguments {
    file_path: String,
    function_name: String,
    arguments: Vec<Argument>,
}

/// Points of an answer below a heading, or nothing where there are none
fn told<S: AsRef<str>>(heading: &str, points: &[S]) -> Option<String> {
    let points = points.iter();
    let points = points.map(|point| format!("\n  - {}", point.as_ref()));
    let points: String = points.collect();
    (!points.is_empty()).then(|| format!("{heading}:{points}"))
}

fn run(work: &Work, asked: ChangeOfArguments) -> Outcome<String> {
    let (name, arguments) = (asked.function_name, asked.arguments);
    let new = || {
        arguments.iter().filter_map(|argument| match argument {
            Argument::New(new) => Some(new),
            _ => None,
        })
    };
    for argument in new() {
        check_name("argument", &argument.name, false)?;
    }
    let file = work.open(&asked.file_path)?;
    let changed = |index: &Workspace| index.change_arguments(&file.uri, &name, &arguments);
    let changed = file.project.index(changed)?;
    let changed =
        changed.map_err(|reason| format!("Cannot change the arguments of '{name}': {reason}"))?;

    let heading = "Without all the arguments, so written as a function of their own";
    let notes = [
        told(heading, &changed.wrapped),
        told("Not changed", &changed.unhandled),
    ];
    let notes: Vec<String> = notes.into_iter().flatten().collect();
    if work.is_in_draft() {
        if !changed.unhandled.is_empty() {
            work.needs_compiler();
        }
        work.note_code_of_agent(&changed.changes);
        work.note(format!("{} use(s) of {name} changed", changed.calls));
        for note in &notes {
            work.note(note);
        }
        let new = new().map(|argument| format!("{} : {}", argument.name, argument.annotation));
        let passing = format!(
            "{name} has {} too, which this branch passes over. \"keep\", or give the whole branch",
            new.collect::<Vec<_>>().join(", ")
        );
        let places = changed.places.iter().map(|place| {
            let passing = place.passes_over.then(|| passing.clone());
            let why = place.why.clone().into_iter().chain(passing);
            Place {
                uri: &place.uri,
                range: place.range,
                why: why.collect::<Vec<_>>().join(". "),
            }
        });
        work.ask_about_code(&file.project, &changed.changes, places.collect())?;
    }
    let applied = work.apply(&file.project, &changed.changes)?;
    let left = changed.places.iter().filter_map(|place| {
        let line = place.range.start.line + 1;
        let file = name_of(&file.project.root, &place.uri);
        Some(format!("{file}:{line} {}", place.why.as_ref()?))
    });
    let left = told("Left to you", &left.collect::<Vec<_>>());
    let changed = format!(
        "Successfully: Changed the arguments of '{name}' and {} use(s) of it\n\
         Applied {} edit(s) in {} file(s):\n{}",
        changed.calls,
        applied.edits(),
        applied.count(),
        applied.lines()
    );
    let next = "Skip git diff/grep; run the compiler once and stop if it passes.".to_string();
    let parts = [changed].into_iter().chain(notes).chain(left).chain([next]);
    Ok(parts.collect::<Vec<_>>().join("\n"))
}

pub(super) fn change_arguments() -> Tool {
    // One that is there, one of those with another type, and a new one
    let given = || Shape::OneOf(vec![Shape::Integer, Shape::Text]);
    let retyped = Shape::Record(vec![
        Field::new("argument", given(), ""),
        Field::new("type", Shape::Text, ""),
        Field::new("values", Shape::by_name(Shape::Text), "").optional(),
    ]);
    let new = Shape::Record(vec![
        Field::new("name", Shape::Text, ""),
        Field::new("type", Shape::Text, ""),
        Field::new("value", Shape::Text, "").optional(),
    ]);
    let argument = Shape::OneOf(vec![Shape::Integer, Shape::Text, retyped, new]);
    let input = vec![
        elm_file("Path to the Elm file containing the function or the type of the variant"),
        Field::new("function_name", Shape::Text, "Name of the function or the variant"),
        Field::new(
            "arguments",
            Shape::list(argument).or_its_json(),
            "All arguments after the change (e.g., [2, 1] or [\"now\", {\"name\": \"reason\", \"type\": \"String\", \"value\": \"\\\"\\\"\"}, \"invitation\"])",
        ),
    ];
    Tool::new(
        "elm_change_arguments",
        "Change what a top-level function or a variant of a custom type takes, in its declaration, its type, every call and every pattern: the order of its arguments, \
         their types, new ones and removed ones. arguments lists all that it takes after the change, in order: one that it has by the name of its parameter or by its \
         number from 1 on, one with another type as {argument, type, values}, where values says what takes the place of the code that is there, as in \
         {\"argument\": 3, \"type\": \"State\", \"values\": {\"True\": \"Done\"}}, or in {\"_\": \"Id _\"} for all of it, and a new one as {name, type, value}, where value is the code that each call gives for it, \
         Debug.todo where none is given. One that is not listed is removed. A pattern passes over a new argument with _. \
         A use without all the arguments, as in List.map (f 1), becomes a function of its own where the new order needs that.",
        input,
        run,
    )
    .doing(|asked: ChangeOfArguments| {
        format!("change the arguments of {}", asked.function_name)
    })
    .about(|asked: ChangeOfArguments| asked.function_name)
}
