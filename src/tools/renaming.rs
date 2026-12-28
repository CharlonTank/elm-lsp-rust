//! The tools that give something of the project another name

use serde::Deserialize;

use super::looking::At;
use super::names::{check_found, check_name};
use super::shape::{Field, Shape};
use super::work::Work;
use super::{column, count, elm_file, position, Tool};
use crate::failure::{refused, Outcome};
use crate::text::code::is_upper_name;
use crate::workspace::{Kind, Workspace};

#[derive(Deserialize)]
struct Names {
    old_name: String,
    #[serde(rename = "newName")]
    new_name: String,
}

#[derive(Deserialize)]
struct Rename {
    #[serde(flatten)]
    at: At,
    #[serde(flatten)]
    names: Names,
}

fn what_it_does(Names { old_name, new_name }: Names) -> String {
    format!("rename {old_name} to {new_name}")
}

/// Rename what stands at a position: something of the `wanted` kind, or anything
fn run(work: &Work, wanted: Option<Kind>, asked: Rename) -> Outcome<String> {
    let Rename { at, names } = asked;
    let Names { old_name, new_name } = names;
    let is_upper = match wanted {
        Some(Kind::Variant | Kind::Type) => true,
        Some(_) => false,
        None => is_upper_name(&old_name),
    };
    check_name(wanted.map_or("symbol", Kind::name), &new_name, is_upper)?;
    let file = work.open(&at.file_path)?;
    let is_in_draft = work.is_in_draft();
    let index = |index: &Workspace| {
        index.rename_at(&file.uri, at.position(), &new_name, wanted, is_in_draft)
    };
    let found = match file.project.index(index)? {
        Ok(found) => found,
        Err(reason) => return refused(format!("Error: {reason}")),
    };
    let kind = match found.is_port {
        true => "port",
        false => found.kind.name(),
    };
    check_found(kind, &old_name, &found.old_name, at.line)?;
    work.note_doubt(found.doubt.as_deref());

    let of_port = found.is_port.then(|| {
        format!("JavaScript that uses `ports.{old_name}` has to say `ports.{new_name}` now, which this tool does not change")
    });

    let (applied, left) = work.apply_and_count(&file.project, &found.changes, &old_name)?;
    if let Some(of_port) = &of_port {
        work.note(of_port);
    }
    let (edits, files) = (applied.edits(), applied.count());
    let heading = match (found.kind, found.type_name) {
        (Kind::Field, _) => format!(
            "Renamed field \"{old_name}\" to \"{new_name}\" in {files} files ({edits} total edits):"
        ),
        (_, type_name) => {
            let owner = type_name.map_or(String::new(), |name| format!(" in type {name}"));
            format!(
                "Renamed {kind} \"{old_name}\" to \"{new_name}\"{owner}\nApplied {edits} edit(s) in {files} file(s):"
            )
        }
    };
    let and_then = of_port.unwrap_or_else(|| {
        "leave comments, strings, unrelated symbols, and non-Elm files untouched. \
         Skip git diff/grep; run the compiler once and stop if it passes"
            .to_string()
    });
    Ok(format!(
        "{heading}\n{}{left}\nAll Elm references updated; {and_then}.{}",
        applied.summary(),
        applied.warning
    ))
}

/// Rename whatever stands at the position
pub(super) fn rename() -> Tool {
    let run = |work: &Work, asked: Rename| run(work, None, asked);
    let mut input = vec![elm_file("Path to the Elm file")];
    input.extend(position(Some("symbol")));
    input.extend(["old_name", "newName"].map(|name| Field::new(name, Shape::Text, "")));
    Tool::new("elm_rename", "", input, run).doing(what_it_does)
}

pub(super) fn rename_variant() -> Tool {
    rename_kind(
        "elm_rename_variant",
        Kind::Variant,
        "Rename a custom type variant (constructor) across the entire project. Fails if position is not on a variant.",
        "Path to the Elm file containing the type definition",
    )
}

pub(super) fn rename_type() -> Tool {
    rename_kind(
        "elm_rename_type",
        Kind::Type,
        "Rename a type (custom type or type alias) across the entire project. Fails if position is not on a type definition.",
        "Path to the Elm file containing the type definition",
    )
}

pub(super) fn rename_function() -> Tool {
    rename_kind(
        "elm_rename_function",
        Kind::Function,
        "Rename a function across the entire project. Fails if position is not on a function definition.",
        "Path to the Elm file containing the function",
    )
}

pub(super) fn rename_field() -> Tool {
    rename_kind(
        "elm_rename_field",
        Kind::Field,
        "Rename a record field across the entire project. Type inference tells which record each use of the field belongs to. \
         Fails if position is not on a field. Refuses and changes nothing where records of another alias, or of a package, \
         share the field with this one, as through a function that takes both, and where it cannot type code that uses a field of that name. \
         The refusal names the place",
        "Path to the Elm file",
    )
}

fn rename_kind(name: &'static str, kind: Kind, about: &str, file: &str) -> Tool {
    let run = move |work: &Work, asked: Rename| run(work, Some(kind), asked);
    let kind = kind.name();
    let subject = match kind {
        "field" => vec![
            count("line", "Line number of the field (0-indexed)"),
            column("character", "Character position within the field name"),
        ],
        _ => position(Some(&format!("{kind} name"))).into(),
    };
    let names = vec![
        Field::new(
            "old_name",
            Shape::Text,
            format!("Expected current {kind} name (must match what's at the position)"),
        ),
        Field::new(
            "newName",
            Shape::Text,
            format!("The new name for the {kind}"),
        ),
    ];
    let input = [vec![elm_file(file)], subject, names].concat();
    Tool::new(name, about, input, run).doing(what_it_does)
}
