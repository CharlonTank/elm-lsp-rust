//! The tools that add a variant to a type, or take one from it

use lsp_types::{Position, TextEdit};
use serde::Deserialize;
use std::path::Path;

use super::looking::At;
use super::names::{check_found, check_name};
use super::shape::{Field, Shape};
use super::work::Work;
use super::{elm_file, position, Tool};
use crate::asking::raising::NewVariant;
use crate::failure::{refused, Outcome};
use crate::wording::{cut, listed, name_of, NAMES};
use crate::workspace::{
    BranchConfig, Changes, VariantDecision, VariantPlace, VariantUsage, Workspace,
};

const FILE_OF_TYPE: &str = "Path to the Elm file containing the type definition";

/// How many places an answer names, and how much of a pattern there
const PLACES: usize = 10;
const PATTERN_LENGTH: usize = 60;

/// Names in brackets, or that there are none
fn in_list<S: AsRef<str>>(names: &[S]) -> String {
    let names: Vec<&str> = names.iter().map(AsRef::as_ref).collect();
    match names.is_empty() {
        true => "[none]".to_string(),
        false => format!("[{}]", names.join(", ")),
    }
}

#[derive(Deserialize)]
struct OfVariant {
    #[serde(flatten)]
    at: At,
    variant_name: Option<String>,
}

fn place_of(usage: &VariantUsage) -> String {
    let function = usage.function_name.as_deref().filter(|it| !it.is_empty());
    let function = function.unwrap_or("(top-level)");
    format!("{}.{function}:{}", usage.module_name, usage.line + 1)
}

/// Some places by their numbers, each as `describe` says
fn numbered(
    usages: &[VariantUsage],
    most: usize,
    what: &str,
    describe: impl Fn(&VariantUsage) -> String,
) -> String {
    let shown = usages.iter().take(most).enumerate();
    let shown = shown.map(|(index, usage)| format!("  {}. {}", index + 1, describe(usage)));
    let shown = shown.collect::<Vec<_>>().join("\n");
    match usages.len().saturating_sub(most) {
        0 => shown,
        more => format!("{shown}\n  ... and {more} more {what}"),
    }
}

fn run_prepare_removal(work: &Work, OfVariant { at, variant_name }: OfVariant) -> Outcome<String> {
    let file = work.open(&at.file_path)?;
    let found = file.project.index(|index| {
        let variant = index.variant_at(&file.uri, at.position())?;
        // The preview lists what the removal would change, and why it would change nothing
        let removal = index.removal_of(&file.uri, &variant);
        Some((variant, removal))
    })?;
    let Some((variant, removal)) = found else {
        return refused(format!("No variant found at line {}", at.line + 1));
    };
    if let Some(expected) = &variant_name {
        check_found("variant", expected, variant.name(), at.line)?;
    }
    let (removal, reason) = match removal {
        Ok(removal) => (removal, None),
        Err(reason) => (Default::default(), Some(reason)),
    };
    let total = variant.of.variants.len();
    let mut told = format!(
        "Variant: {} ({}/{total} in type {})\nOther variants: {}\n",
        variant.name(),
        variant.index + 1,
        variant.of.name,
        in_list(&variant.others())
    );
    let (replaced, removed) = (&removal.replaced, &removal.removed);
    if !replaced.is_empty() {
        let count = replaced.len();
        told += &format!("Constructor usages (replaced with Debug.todo): {count}\n");
    }
    if !removed.is_empty() {
        told += &format!("Pattern usages (auto-removable): {}\n", removed.len());
    }
    if replaced.is_empty() && removed.is_empty() {
        told += "Usages: 0\n";
    }
    told += &match &reason {
        None => "Can remove: Yes".to_string(),
        Some(_) if total <= 1 => "Can remove: No (only variant)".to_string(),
        Some(reason) => format!("Can remove: No, since {reason}"),
    };
    let start = variant.of.variants[variant.index].range.start;
    told += &format!("\nLine: {}:{}", start.line + 1, start.character);
    if !replaced.is_empty() {
        let describe = |usage: &VariantUsage| {
            format!("{}\n     Context: \"{}\"\n", place_of(usage), usage.context)
        };
        told += "\n\nConstructor usages (will be replaced with Debug.todo):\n";
        told += &numbered(replaced, PLACES, "usages", describe);
    }
    let in_line = |usage: &VariantUsage| format!("{} → \"{}\"", place_of(usage), usage.context);
    if !removed.is_empty() {
        told += "\n\nPattern branches to auto-remove:\n";
        told += &numbered(removed, PLACES, "branches", in_line);
    }
    if !removal.redundant.is_empty() {
        told += "\n\nBranches that would match nothing without the variant, which Elm reports, and which are removed too:\n";
        told += &numbered(&removal.redundant, usize::MAX, "", in_line);
    }
    if reason.is_none() {
        told += "\n\n✓ Ready to remove. Call elm_remove_variant (without dry_run) to apply all edits automatically.";
    }
    Ok(told)
}

fn of_variant(name: Field) -> Vec<Field> {
    let file = vec![elm_file(FILE_OF_TYPE)];
    [file, position(Some("variant name")).into(), vec![name]].concat()
}

pub(super) fn prepare_remove_variant() -> Tool {
    let name = "Expected variant name (if provided, validates it matches what's at the position)";
    let name = Field::new("variant_name", Shape::Text, name).optional();
    Tool::new(
        "elm_prepare_remove_variant",
        "Check if a variant can be removed from a custom type. Returns variant info, the uses that elm_remove_variant would replace with Debug.todo, the branches it would remove, and other variants for reference. Says why where it cannot make the removal.",
        of_variant(name),
        run_prepare_removal,
    )
    .that_reads()
}

fn run_removal(work: &Work, OfVariant { at, variant_name }: OfVariant) -> Outcome<String> {
    let expected = variant_name.unwrap_or_default();
    let file = work.open(&at.file_path)?;
    let variant = |index: &Workspace| index.variant_at(&file.uri, at.position());
    let Some(variant) = file.project.index(variant)? else {
        return refused(format!(
            "No variant found at line {}. Expected: {expected}",
            at.line + 1
        ));
    };
    check_found("variant", &expected, variant.name(), at.line)?;
    let type_name = &variant.of.name;
    let removed = |index: &Workspace| index.remove_variant(&file.uri, type_name, &expected);
    let removed = file.project.index(removed)?.or_else(|reason| {
        refused(format!(
            "Cannot remove variant '{expected}' from type {type_name}\nReason: {reason}\n\nOther variants you can use instead: {}",
            in_list(&variant.others())
        ))
    })?;
    let (applied, left) = work.apply_and_count(&file.project, &removed.changes, &expected)?;
    Ok(format!(
        "Successfully: {}\nApplied {} edit(s) in {} file(s):\n{}{left}\n\
         Variant and matching/redundant branches removed; constructor uses replaced with Debug.todo. Skip git diff/grep; run the compiler once and stop if it passes.",
        removed.message,
        applied.edits(),
        applied.count(),
        applied.summary()
    ))
}

pub(super) fn remove_variant() -> Tool {
    #[derive(Deserialize)]
    struct Named {
        variant_name: String,
    }
    let name = "Expected variant name (must match what's at the position)";
    Tool::new(
        "elm_remove_variant",
        "Remove a variant from a custom type. A use as a value becomes Debug.todo, an application together with its arguments. A case branch whose pattern names the variant is removed, and so is a branch that would then match nothing, which Elm reports as redundant. Changes nothing, and says where, if a pattern outside a case names the variant or a branch shares its line with other code.",
        of_variant(Field::new("variant_name", Shape::Text, name)),
        run_removal,
    )
    .doing(|Named { variant_name }| format!("remove variant {variant_name}"))
    .about(|Named { variant_name }| variant_name)
}

#[derive(Deserialize)]
struct Addition {
    file_path: String,
    type_name: String,
    new_variant_name: String,
    variant_args: Option<String>,
    branches: Option<Vec<BranchConfig>>,
}

fn run_prepare_addition(work: &Work, asked: Addition) -> Outcome<String> {
    let (type_name, name) = (&asked.type_name, &asked.new_variant_name);
    check_name("variant", name, true)?;
    let file = work.open(&asked.file_path)?;
    let prepared = |index: &Workspace| index.prepare_add_variant(&file.uri, type_name, name);
    let found = file.project.index(prepared)??;
    let (cases, needed) = (&found.case_expressions, found.needing_branch().count());
    let mut told = format!(
        "Type: {type_name}\nNew variant: {name}\nExisting variants: {}\nCase expressions found: {}\nCases needing new branch: {needed}\n",
        in_list(&found.existing_variants),
        cases.len()
    );
    if !cases.is_empty() {
        told += "\nCase expressions:\n";
    }
    for (index, case) in cases.iter().enumerate() {
        let what = match case.has_wildcard {
            true => " (has wildcard, no change needed)",
            false => " (needs new branch)",
        };
        told += &format!(
            "  {}. {}:{}{what}\n     Context: \"{}\"\n",
            index + 1,
            case.module_name,
            case.line + 1,
            case.context
        );
    }
    // A case whose missing branch the tool cannot write, one on a list, stops elm_add_variant
    if !found.unhandled.is_empty() {
        told += "\nNeeds a branch that elm_add_variant cannot write, so it changes nothing:\n";
        let places = found.unhandled.iter();
        told += &places
            .map(|place| format!("  - {place}\n"))
            .collect::<String>();
    } else if needed > 0 {
        told += "\n✓ Ready to add. Use elm_add_variant to execute.";
    } else if !cases.is_empty() {
        told += "\nAll case expressions have wildcards - no pattern changes needed.";
    }
    Ok(told)
}

fn of_new_variant() -> Vec<Field> {
    vec![
        elm_file(FILE_OF_TYPE),
        Field::new(
            "type_name",
            Shape::Text,
            "Name of the custom type (e.g., 'Color')",
        ),
        Field::new(
            "new_variant_name",
            Shape::Text,
            "Name of the new variant to add (e.g., 'Purple')",
        ),
    ]
}

pub(super) fn prepare_add_variant() -> Tool {
    Tool::new(
        "elm_prepare_add_variant",
        "Check what would happen when adding a variant to a custom type. Returns existing variants, the case expressions that would need new branches, \
         and the places that need a branch elm_add_variant cannot write, where it would change nothing.",
        of_new_variant(),
        run_prepare_addition,
    )
    .that_reads()
}

fn run_addition(work: &Work, asked: Addition) -> Outcome<String> {
    let (type_name, name) = (asked.type_name.as_str(), asked.new_variant_name.as_str());
    // What the variant holds goes into variant_args, and a name with it in would be
    // written as it is
    check_name("variant", name, true)?;
    let file = work.open(&asked.file_path)?;
    // In a draft, the compiler asks for the branches that this tool cannot write
    let is_in_draft = work.is_in_draft();
    let found = file.project.index(|index| {
        let (arguments, branches) = (asked.variant_args.as_deref(), asked.branches.as_deref());
        index.add_variant(&file.uri, type_name, name, arguments, branches, is_in_draft)
    })?;
    let found = found.or_else(|reason| {
        refused(format!(
            "Cannot add variant '{name}' to type '{type_name}'\nReason: {reason}"
        ))
    })?;
    let changes = &found.changes;
    if is_in_draft {
        let companions = |index: &Workspace| index.companions(&file.uri, type_name);
        let added = NewVariant {
            home: file.path.clone(),
            type_name,
            name,
            companions: file.project.index(companions)?.unwrap_or_default(),
        };
        work.ask_about_variant(&file.project, added, &found)?;
    }
    let applied = work.apply(&file.project, changes)?;
    let root = &file.project.root;
    Ok(format!(
        "Successfully: {}\nApplied {} edit(s) in {} file(s) (appended last to {type_name}):\n{}\n{}\
         Skip git diff/grep; run the compiler once and stop if it passes.",
        found.message,
        applied.edits(),
        applied.count(),
        applied.lines(),
        places_to_read(root, name, &found.decisions, changes)
    ))
}

/// The lines of an answer that name the places which the compiler accepts as they are,
/// where nothing asks about them. An expression that names only one of the variants is
/// left out, as few of those are about a new one.
fn places_to_read(
    root: &Path,
    variant: &str,
    decisions: &[VariantDecision],
    changes: &Changes,
) -> String {
    let is_worth = |decision: &&VariantDecision| match &decision.place {
        VariantPlace::Names { variants, .. } => variants.len() > 1,
        _ => true,
    };
    let worth: Vec<&VariantDecision> = decisions.iter().filter(is_worth).collect();
    if worth.is_empty() {
        return String::new();
    }
    let described = worth.iter().take(PLACES).map(|decision| {
        let what = match &decision.place {
            VariantPlace::TakenBy { patterns, .. } => {
                let patterns = patterns.iter().map(|pattern| {
                    let words: Vec<&str> = pattern.split_whitespace().collect();
                    format!("`{}`", cut(&words.join(" "), PATTERN_LENGTH))
                });
                format!("{} takes it", patterns.collect::<Vec<_>>().join(", "))
            }
            VariantPlace::Names {
                variants, is_list, ..
            } => {
                let does = if *is_list { "lists" } else { "compares with" };
                format!("{does} {}", listed(variants, NAMES, "more"))
            }
            VariantPlace::NamesAll { but, .. } => {
                let but = match but.is_empty() {
                    true => String::new(),
                    false => format!(" but {}", listed(but, NAMES, "more")),
                };
                format!("{} names every other variant{but}", decision.declaration)
            }
        };
        let edits = changes.get(&decision.uri);
        let line = line_after(edits.map_or(&[], Vec::as_slice), decision.at);
        format!("  {}:{line} {what}\n", name_of(root, &decision.uri))
    });
    let described: String = described.collect();
    let more = match worth.len().saturating_sub(PLACES) {
        0 => String::new(),
        more => format!("  ... and {more} more\n"),
    };
    format!("The compiler takes these as they are, so see whether each is right for {variant}:\n{described}{more}")
}

/// The line that a place of a file is on once these edits are made, counted from one
fn line_after(edits: &[TextEdit], at: Position) -> i64 {
    let above = edits
        .iter()
        .filter(|edit| edit.range.start.line < at.line)
        .map(|TextEdit { range, new_text }| {
            let gone = i64::from(range.end.line - range.start.line);
            new_text.matches('\n').count() as i64 - gone
        });
    above.sum::<i64>() + i64::from(at.line) + 1
}

pub(super) fn add_variant() -> Tool {
    let with_imports = Shape::Record(vec![
        Field::new(
            "imports",
            Shape::list(Shape::Text),
            "Import statements (without 'import ' prefix)",
        ),
        Field::new("code", Shape::Text, "Code expression"),
    ]);
    let branch = Shape::OneOf(vec![
        Shape::Word("AddDebug"),
        Shape::Record(vec![Field::new("AddCode", Shape::Text, "")]),
        Shape::Record(vec![Field::new("AddCodeWithImports", with_imports, "")]),
    ]);
    let more = vec![
        Field::new(
            "variant_args",
            Shape::Text,
            "Optional variant arguments (e.g., 'Int String' for 'Purple Int String')",
        )
        .optional(),
        Field::new(
            "branches",
            Shape::list(branch).or_its_json(),
            "Array of branch configs. Must match casesNeedingBranch count exactly.",
        )
        .optional(),
    ];
    Tool::new(
        "elm_add_variant",
        "Add a new variant to a custom type. Adds the variant as the last one of the type, and a branch for it to each case expression on the type that has no catch-all, \
         qualified as the case's other branches. A case on a tuple or a Maybe gets a branch with the new variant in its place and wildcards elsewhere, as in ( Purple, _ ). \
         Where a case needs a branch that this tool cannot write, as a case on a list, nothing is changed and the places are named. \
         Use branches to provide code and imports for each case expression (indexed by prepare_add_variant output). \
         If branches is provided, it must have exactly the same count as casesNeedingBranch from prepare_add_variant. \
         Branch format: 'AddDebug' for Debug.todo, {AddCode: 'expr'} for code, {AddCodeWithImports: {imports: [...], code: 'expr'}} for code + imports.",
        [of_new_variant(), more].concat(),
        run_addition,
    )
    .doing(|asked: Addition| {
        format!("add variant {} to {}", asked.new_variant_name, asked.type_name)
    })
    .about(|asked: Addition| asked.type_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_types::Range;

    #[test]
    fn a_place_is_named_by_its_line_after_the_change() {
        let edit = |from: u32, to: u32, new_text: &str| {
            let range = Range::new(Position::new(from, 0), Position::new(to, 0));
            TextEdit::new(range, new_text.to_string())
        };
        let edits = [edit(3, 3, "\n\nBlue"), edit(5, 8, ""), edit(20, 20, "\n")];
        assert_eq!(line_after(&edits, Position::new(2, 4)), 3);
        assert_eq!(line_after(&edits, Position::new(4, 0)), 7);
        assert_eq!(line_after(&edits, Position::new(10, 0)), 10);
        assert_eq!(line_after(&[], Position::new(10, 0)), 11);
    }
}
