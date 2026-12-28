//! The tools that change the fields of a record type, with every record of it

use lsp_types::Position;
use serde::Deserialize;
use std::collections::BTreeMap;

use super::looking::At;
use super::names::{check_found, check_name};
use super::shape::{Field, Shape};
use super::work::Work;
use super::{elm_file, position, Tool};
use crate::asking::raising::Place;
use crate::failure::{refused, Outcome};
use crate::wording::{listed, name_of, NAMES};
use crate::workspace::{FieldChange, FieldUsageType, NewField, NewValue, Workspace};

const FILE_OF_TYPE: &str = "Path to the Elm file containing the type definition";

/// What the removal of a field will not do
const LIMITS: &str = "Type inference tells which record each use of the field belongs to. Updates record constructor calls (dropping the field's argument or wrapping bare values). \
    Refuses and changes nothing where records of another alias, or of a package, share the field with this one, where the field is the only one that \
    uses a type variable of the alias, and where it cannot type code that uses a field of that name. The refusal names the place";

/// Points of an answer, each on a line of its own
fn points<S: AsRef<str>>(points: impl IntoIterator<Item = S>) -> String {
    let points = points.into_iter();
    points
        .map(|point| format!("\n  - {}", point.as_ref()))
        .collect()
}

#[derive(Deserialize)]
struct OfField {
    #[serde(flatten)]
    at: At,
    field_name: Option<String>,
}

fn of_field(name: Field) -> Vec<Field> {
    let file = vec![elm_file(FILE_OF_TYPE)];
    [file, position(Some("field name")).into(), vec![name]].concat()
}

/// The names of the fields beside this one, or that there are none
fn others(fields: &[String], name: &str) -> String {
    let others = fields.iter().map(String::as_str);
    let others: Vec<&str> = others.filter(|other| *other != name).collect();
    match others.is_empty() {
        true => "none".to_string(),
        false => others.join(", "),
    }
}

fn no_field(at: &At) -> String {
    format!("No field found at line {}", at.line + 1)
}

fn run_prepare_removal(work: &Work, OfField { at, field_name }: OfField) -> Outcome<String> {
    let file = work.open(&at.file_path)?;
    let is_in_draft = work.is_in_draft();
    let Position { line, character } = at.position();
    let found = |index: &Workspace| index.field_removal_at(&file.uri, line, character);
    let found = file.project.index(found)?;
    let found = found.unwrap_or_else(|| Err(no_field(&at)));
    let (type_name, name, fields, usages) = found?.in_draft(is_in_draft)?.uses;
    if let Some(expected) = &field_name {
        check_found("field", expected, &name, at.line)?;
    }
    let can_go = fields.len() > 1;
    let count = |of: FieldUsageType| usages.iter().filter(|usage| usage.usage_type == of).count();
    let mut told = format!(
        "**Type:** {type_name}\n**Field:** {name}\n**Other fields:** {}\n**Can remove:** {}\n\n**Usage Summary:**\n",
        others(&fields, &name),
        if can_go { "Yes" } else { "No (only field)" }
    );
    let kinds = [
        ("Definition", FieldUsageType::Definition, ""),
        (
            "Field accesses (.field)",
            FieldUsageType::FieldAccess,
            " (will be replaced with Debug.todo)",
        ),
        (
            "Field accessors (.field as function)",
            FieldUsageType::FieldAccessor,
            " (will be replaced with Debug.todo)",
        ),
        (
            "Record patterns ({ field })",
            FieldUsageType::RecordPattern,
            " (will be removed from pattern)",
        ),
        (
            "Record literals ({ field = value })",
            FieldUsageType::RecordLiteral,
            " (will be removed)",
        ),
        (
            "Record updates ({ x | field = value })",
            FieldUsageType::RecordUpdate,
            " (will be removed)",
        ),
        (
            "Variables that record patterns bind ({ field } -> field)",
            FieldUsageType::PatternVariable,
            " (will be replaced with Debug.todo)",
        ),
    ];
    for (what, kind, outcome) in kinds {
        told += &format!("- {what}: {}{outcome}\n", count(kind));
    }
    let constructors = count(FieldUsageType::ConstructorUse);
    if constructors > 0 {
        told += &format!(
            "- Record constructor uses: {constructors} (field argument removed or wrapped)\n"
        );
    }
    told += &format!("- **Total:** {}\n", usages.len());
    told += match can_go {
        true => "\n✓ Ready to remove. Use elm_remove_field to execute.",
        false => "\n⚠️ Cannot remove: This is the only field of the record.",
    };
    Ok(told)
}

pub(super) fn prepare_remove_field() -> Tool {
    let name = "Expected field name (if provided, validates it matches what's at the position)";
    let about = "Check if a field can be removed from a record type. Returns field info, usage count, and other fields for reference. \
         Field accesses will be replaced with Debug.todo, record patterns will have the field removed or become _ if it's the only field. ";
    Tool::new(
        "elm_prepare_remove_field",
        format!("{about}{LIMITS}"),
        of_field(Field::new("field_name", Shape::Text, name).optional()),
        run_prepare_removal,
    )
    .that_reads()
}

fn run_removal(work: &Work, OfField { at, field_name }: OfField) -> Outcome<String> {
    let expected = field_name.unwrap_or_default();
    let file = work.open(&at.file_path)?;
    let is_in_draft = work.is_in_draft();
    let Position { line, character } = at.position();
    let found = |index: &Workspace| index.field_removal_at(&file.uri, line, character);
    let found = file.project.index(found)?;
    let found = found.unwrap_or_else(|| Err(no_field(&at)));
    let found = found.and_then(|found| found.in_draft(is_in_draft));
    let found = found.map_err(|reason| format!("Error: {reason}"))?;
    let (type_name, name, fields, usages) = found.uses;
    check_found("field", &expected, &name, at.line)?;
    let removed = Workspace::remove_field(&type_name, &name, fields.len(), &usages);
    let (message, changes) = removed.map_err(|reason| {
        let others = others(&fields, &name);
        format!("Cannot remove field '{name}' from '{type_name}'.\nReason: {reason}\nOther fields: {others}")
    })?;
    work.note_doubt(found.doubt.as_ref().map(|doubt| doubt.reason.as_str()));
    let (applied, left) = work.apply_and_count(&file.project, &changes, &name)?;
    Ok(format!(
        "Successfully: {message}\nApplied {} edit(s) in {} file(s):\n{}{left}\n\
         Skip git diff/grep; run the compiler once and stop if it passes.",
        applied.edits(),
        applied.count(),
        applied.summary()
    ))
}

pub(super) fn remove_field() -> Tool {
    #[derive(Deserialize)]
    struct Named {
        field_name: String,
    }
    let name = "Expected field name (must match what's at the position)";
    let about =
        "Remove a field from a record type. Field accesses are replaced with Debug.todo, record patterns have the field removed \
         (or become _ if it's the only field), and record literals/updates have the field removed. ";
    Tool::new(
        "elm_remove_field",
        format!("{about}{LIMITS}"),
        of_field(Field::new("field_name", Shape::Text, name)),
        run_removal,
    )
    .doing(|Named { field_name }| format!("remove field {field_name}"))
}

/// One field, several ones, or both
#[derive(Deserialize)]
struct Addition {
    file_path: String,
    type_name: String,
    field_name: Option<String>,
    field_type: Option<String>,
    value: Option<NewValue>,
    #[serde(default)]
    fields: Vec<GivenField>,
}

#[derive(Deserialize)]
struct GivenField {
    name: String,
    #[serde(rename = "type")]
    type_: Option<String>,
    value: Option<NewValue>,
}

impl Addition {
    fn all(self) -> Vec<GivenField> {
        let (type_, value) = (self.field_type, self.value);
        let one = self.field_name;
        let one = one.map(|name| GivenField { name, type_, value });
        one.into_iter().chain(self.fields).collect()
    }
}

fn run_addition(work: &Work, asked: Addition) -> Outcome<String> {
    let (file_path, type_name) = (asked.file_path.clone(), asked.type_name.clone());
    let mut fields = Vec::new();
    for GivenField { name, type_, value } in asked.all() {
        check_name("field", &name, false)?;
        let Some(annotation) = type_.filter(|type_| !type_.trim().is_empty()) else {
            return refused(format!("Give the type of the field {name}"));
        };
        fields.push(NewField {
            name,
            annotation,
            value,
        });
    }
    if fields.is_empty() {
        return refused("Give the name and the type of each new field");
    }
    let file = work.open(&file_path)?;
    let quoted = fields.iter().map(|field| format!("'{}'", field.name));
    let names = listed(&quoted.collect::<Vec<_>>(), NAMES, "more");
    let added = |index: &Workspace| index.add_fields(&file.uri, &type_name, &fields);
    let added = file.project.index(added)?;
    let added =
        added.map_err(|reason| format!("Cannot add field {names} to '{type_name}': {reason}"))?;

    if !added.unhandled.is_empty() {
        work.needs_compiler();
    }
    work.note_code_of_agent(&added.changes);
    let given = fields.iter().map(|field| match &field.value {
        Some(NewValue::Everywhere(code)) => format!("{} = {code}", field.name),
        _ => field.name.clone(),
    });
    let given = listed(&given.collect::<Vec<_>>(), NAMES, "more");
    work.note(format!("{} record(s) get {given}", added.built));
    let applied = work.apply(&file.project, &added.changes)?;
    let left = match added.unhandled.is_empty() {
        true => String::new(),
        false => format!("\nLeft to you:{}", points(&added.unhandled)),
    };
    Ok(format!(
        "Successfully: Added field {names} to '{type_name}' and to {} record(s){}\n\
         Applied {} edit(s) in {} file(s):\n{}{left}\n\
         Skip git diff/grep; run the compiler once and stop if it passes.",
        added.built,
        applied.warning,
        applied.edits(),
        applied.count(),
        applied.lines()
    ))
}

pub(super) fn add_field() -> Tool {
    // The code of a new field in every record, or in those of each declaration
    let value = || Shape::OneOf(vec![Shape::Text, Shape::by_name(Shape::Text)]);
    let field = Shape::Record(vec![
        Field::new("name", Shape::Text, ""),
        Field::new("type", Shape::Text, ""),
        Field::new("value", value(), "").optional(),
    ]);
    let input = vec![
        elm_file(FILE_OF_TYPE),
        Field::new("type_name", Shape::Text, "Name of the record type (e.g., 'User')"),
        Field::new("field_name", Shape::Text, "Name of the new field (e.g., 'age')").optional(),
        Field::new("field_type", Shape::Text, "Type of the new field (e.g., 'Maybe Int')").optional(),
        Field::new(
            "value",
            value().or_its_json(),
            "Elm code for the field in every record (e.g., 'Nothing'), or by declaration (e.g., {\"english\": \"\\\"Yes\\\"\", \"french\": \"\\\"Oui\\\"\"})",
        )
        .optional(),
        Field::new(
            "fields",
            Shape::list(field).or_its_json(),
            "Several fields at once, each as {name, type, value}",
        )
        .optional(),
    ];
    Tool::new(
        "elm_add_field",
        "Add one or more fields to a record type, as the last ones, and to every record of that type that the project builds: to the literals, and to the calls of the type alias as a constructor. \
         value is the code that each of them gets for it, or an object of codes by the top-level declaration that has the record, with \"_\" for all others. Debug.todo stands where none is given. \
         What uses the constructor without all its arguments, as a decoder does, is named and left to you.",
        input,
        run_addition,
    )
    .doing(|asked: Addition| {
        let type_name = asked.type_name.clone();
        let names = asked.all().into_iter().map(|field| field.name);
        let names = listed(&names.collect::<Vec<_>>(), NAMES, "more");
        format!("add field {names} to {type_name}")
    })
}

#[derive(Deserialize)]
struct ChangeOfField {
    file_path: String,
    type_name: String,
    field_name: String,
    new_name: Option<String>,
    field_type: Option<String>,
    #[serde(default)]
    values: BTreeMap<String, String>,
    #[serde(default)]
    reads: BTreeMap<String, String>,
}

fn run_change(work: &Work, asked: ChangeOfField) -> Outcome<String> {
    let (type_name, field) = (asked.type_name, asked.field_name);
    if let Some(name) = &asked.new_name {
        check_name("field", name, false)?;
    }
    let is_new_type = asked.field_type.is_some();
    let is_empty = asked.values.is_empty() && asked.reads.is_empty();
    if asked.new_name.is_none() && !is_new_type && is_empty {
        return refused("Give the new type of the field, its new name, or new code for its values and its reads");
    }
    let name = asked.new_name.clone().unwrap_or_else(|| field.clone());
    let is_now = match &asked.field_type {
        Some(type_) => format!("which is {type_} now"),
        None => "which has other values now".to_string(),
    };
    let change = FieldChange {
        name: asked.new_name,
        annotation: asked.field_type,
        values: asked.values.into(),
        reads: asked.reads.into(),
    };
    let file = work.open(&asked.file_path)?;
    let changed = |index: &Workspace| index.change_field(&file.uri, &type_name, &field, &change);
    let changed = file.project.index(changed)?;
    let changed = changed
        .map_err(|reason| format!("Cannot change field '{field}' of '{type_name}': {reason}"))?;

    work.note_code_of_agent(&changed.changes);
    let does = |gives: bool| if gives { "gives" } else { "reads" };
    if work.is_in_draft() {
        for (count, what) in [
            (
                changed.replaced,
                format!("value(s) of {name} replaced as values says"),
            ),
            (
                changed.reread,
                format!("read(s) of {name} replaced as reads says"),
            ),
        ] {
            if count > 0 {
                work.note(format!("{count} {what}"));
            }
        }
        let places = changed.places.iter().map(|place| Place {
            uri: &place.uri,
            range: place.range,
            why: format!("{} {name}, {is_now}", does(place.gives)),
        });
        work.ask_about_code(&file.project, &changed.changes, places.collect())?;
    }
    work.note_doubt(changed.doubt.as_deref());
    let applied = work.apply(&file.project, &changed.changes)?;

    let along = [(changed.replaced, "value(s)"), (changed.reread, "read(s)")];
    let along = along.iter().filter(|(count, _)| *count > 0);
    let along = along.map(|(count, what)| format!("{count} {what}"));
    let along = along.collect::<Vec<_>>().join(" and ");
    let along = match along.is_empty() {
        true => along,
        false => format!(", with {along} of it"),
    };
    let left = changed.places.iter().map(|place| {
        let line = place.range.start.line + 1;
        let file = name_of(&file.project.root, &place.uri);
        format!("{file}:{line} {} it", does(place.gives))
    });
    let mut left: Vec<String> = left.chain(changed.doubt.clone()).collect();
    // One line can do it several times
    left.dedup();
    let left = points(left);
    let left = match left.is_empty() {
        true => left,
        false => format!("\nLeft to you:{left}"),
    };
    Ok(format!(
        "Successfully: Changed field '{field}' of '{type_name}'{along}{}\n\
         Applied {} edit(s) in {} file(s):\n{}{left}\nSkip git diff/grep; run the compiler once.",
        applied.warning,
        applied.edits(),
        applied.count(),
        applied.lines()
    ))
}

pub(super) fn change_field() -> Tool {
    // New code by the code that it takes the place of, with a template for all other code under _
    let codes = || Shape::by_name(Shape::Text).or_its_json();
    let input = vec![
        elm_file(FILE_OF_TYPE),
        Field::new("type_name", Shape::Text, "Name of the record type (e.g., 'BadgeConfig')"),
        Field::new("field_name", Shape::Text, "Name of the field (e.g., 'rounded')"),
        Field::new("new_name", Shape::Text, "New name of the field (e.g., 'shape')").optional(),
        Field::new("field_type", Shape::Text, "New type of the field (e.g., 'Shape')").optional(),
        Field::new(
            "values",
            codes(),
            "New code for the values of the field, by the code that is there (e.g., {\"0\": \"noId\", \"_\": \"Id _\"})",
        )
        .optional(),
        Field::new(
            "reads",
            codes(),
            "New code for the reads of the field, by the code that is there (e.g., {\"_\": \"toInt _\"})",
        )
        .optional(),
    ];
    Tool::new(
        "elm_change_field",
        "Change the type of a record field, and its name where new_name is given, in the record type and in every record of that type. \
         values says what takes the place of the code that records give for the field, as in {\"True\": \"Round\", \"False\": \"Square\"}, and reads does so for the code that reads it. \
         Under \"_\" stands a template for all other code, where \"_\" is that code: values {\"_\": \"Id _\"} and reads {\"_\": \"toInt _\"} put the field into a type of its own everywhere. \
         Every value and every read that neither says anything about is named, because its type is another now.",
        input,
        run_change,
    )
    .doing(|asked: ChangeOfField| {
        format!("change field {} of {}", asked.field_name, asked.type_name)
    })
    .about(|asked: ChangeOfField| format!("{}.{}", asked.type_name, asked.field_name))
}
