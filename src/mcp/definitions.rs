//! What a server says of itself and of its tools. A model reads all of it in each
//! session, so it is as short as it can be.

use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};

/// What a tool takes, by the names that a client sees
#[derive(Clone, Copy)]
enum Kind {
    Text,
    Number,
    Flag,
    List,
    /// A list of one kind, or of anything
    ListOf(Option<&'static Kind>),
    Object,
}

const TEXTS: Kind = Kind::ListOf(Some(&Kind::Text));
const NUMBERS: Kind = Kind::ListOf(Some(&Kind::Number));
const OBJECTS: Kind = Kind::ListOf(Some(&Kind::Object));
const ANY: Kind = Kind::ListOf(None);

/// The names in their order. serde_json would sort those of a map.
#[derive(Clone)]
struct Properties(Vec<(&'static str, Kind)>);

impl Serialize for Kind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let kind = match self {
            Kind::Text => "string",
            Kind::Number => "number",
            Kind::Flag => "boolean",
            Kind::List | Kind::ListOf(_) => "array",
            Kind::Object => "object",
        };
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("type", kind)?;
        match self {
            Kind::ListOf(Some(items)) => map.serialize_entry("items", items)?,
            Kind::ListOf(None) => map.serialize_entry("items", &serde_json::json!({}))?,
            _ => {}
        }
        map.end()
    }
}

impl Serialize for Properties {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(name, kind)| (name, kind)))
    }
}

#[derive(Clone, Serialize)]
struct Schema {
    #[serde(rename = "type")]
    kind: &'static str,
    properties: Properties,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    required: Vec<&'static str>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Annotations {
    #[serde(skip_serializing_if = "Option::is_none")]
    read_only_hint: Option<bool>,
    destructive_hint: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    open_world_hint: Option<bool>,
}

/// A tool as a client is told of it
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Definition {
    pub name: &'static str,
    description: String,
    input_schema: Schema,
    #[serde(skip_serializing_if = "Option::is_none")]
    annotations: Option<Annotations>,
}

impl Definition {
    fn new(
        name: &'static str,
        description: &str,
        properties: Vec<(&'static str, Kind)>,
        required: Vec<&'static str>,
    ) -> Self {
        Self {
            name,
            description: description.to_string(),
            input_schema: Schema {
                kind: "object",
                properties: Properties(properties),
                required,
            },
            annotations: None,
        }
    }

    /// One that takes the name of an action and what that needs
    fn of_actions(name: &'static str, description: &str, annotations: Annotations) -> Self {
        let takes = vec![("action", Kind::Text), ("params", Kind::Object)];
        Self {
            annotations: Some(annotations),
            ..Self::new(name, description, takes, vec!["action"])
        }
    }
}

pub(crate) const INSTRUCTIONS: &str =
    "Call elm_rename, elm_move_function, elm_add_variant, elm_remove_variant, or elm_remove_field as your FIRST tool call for any Elm refactoring (do NOT Read, Grep, or run Bash first). \
     Pass abs paths (plus `type` for record fields/variants); one call updates all Elm files project-wide (type-aware fields, exposing lists, imports, callers, case branches, Debug.todo). \
     Then skip git diff/grep; run the compiler once and stop if it passes. Never edit comments, strings, or non-Elm files.";

pub(crate) const INSTRUCTIONS_READ_ONLY: &str =
    "Read-only Elm tools (abs paths, 0-indexed line/UTF-8 byte char). \
     Use elm_query for definition, references, symbols, diagnostics, code_actions, and dry_run previews.";

pub(crate) const INSTRUCTIONS_ASK: &str =
    "Read and search Elm code with elm_show (uses: all that depends on a type, a variant, a function or a field, in one answer), and change it with these tools only, never with Edit, Write or a shell. \
     Call elm_rename, elm_move_function, elm_add_variant, elm_remove_variant, elm_add_field, elm_change_field, elm_remove_field, or elm_change_arguments as your FIRST tool call for any Elm refactoring (do NOT Read, Grep, or run Bash first), and elm_change for all other code. \
     The first file you name is an absolute path, which tells the project. From then on src/Page/Home.elm is enough, and elm_show needs no file. edits, in any of them, has other code that changes along, as a new type does. Each change is made in a draft: no file is touched while the reply holds questions. A change that takes several tools, as a new variant with its texts, is one draft: give draft to the next tool, so that all is compiled and written once. \
     Answer them with elm_answer, all in one call, from the code shown with each one (more: [3] shows a whole declaration). Where several ask the same of a value, answer them by one rule. \
     Say \"keep\" only where the code is right about the new case too. Once all are answered, the project is compiled and every file is written at once: then neither compile nor grep again.";

const SHOWS: &str =
    "Read Elm code, all that you need in one call. uses: types, variants, functions or fields ('Ticket.status'), for every declaration of the project that uses them, each with the code around that and no more, and a field with its value in each record: read this before you change what they stand for. \
     names: top-level declarations, functions or types, 'Page.Home.view' with their module or without, \
     and lines, '120-300' of the file and 'Page.Home:40-90' of others. Declarations come with the types they name (each once in a session) and the places that use them: whole, or a long one by what is about your work. With only file: all of it, or the outline of a long one. \
     find: a regular expression, to list the lines of the whole project that match, in code, strings and comments. \
     Use it instead of grep, sed and cat. file: only to read one or its lines, and in your first call, so that the project is known.";

const ADDS_FIELDS: &str = r#"Add one or more fields to Elm record type and to every record of it that the project builds (literals, constructor calls). fields: each {name, type, value}, where value is the code for every record, as "Nothing", or codes by the declaration that has the record, as {"english": "\"Yes\"", "french": "\"Oui\""}. Asks for each value that is not given before anything is written, and shows there what the field that is called most like it has in that record: read none of them before."#;

const CHANGES_FIELD: &str = r#"Change the type (field_type) of an Elm record field, and its name (new_name), in the type and in every record. values: new code by the code that is there, as {"True": "Round", "False": "Square"}, or {"_": "Id _"} around any. reads: the same for the code that reads the field. Asks about every other value and read before anything is written."#;

const CHANGES_ARGUMENTS: &str = r#"Reorder, add, retype or remove the arguments of a top-level Elm function or of a variant, in its declaration, its type, every call and every pattern. arguments: all of them after the change, in order: one it has by parameter name or number, a new one as {name, type, value}, as in [2, 1] or ["now", {"name": "reason", "type": "Reason", "value": "Expired"}, "invitation"], and one with another type as {argument, type, values}, as in {"argument": 3, "type": "State", "values": {"True": "Done", "False": "ToDo"}}, or with {"_": "Id _"} around any. Without value, asks what each call gives before anything is written."#;

const CHANGES: &str = r#"Change any Elm code, in one or more files at once. Each edit: {file, source}, where source holds whole top-level declarations, which replace those of the same name or are added (after: a name), or {file, old, new} for code that is in the file once. With imports: ["Dict exposing (Dict)"], expose: [names], remove: [declarations]. A file that is not there becomes a new module, and {file} alone asks about the errors it has. The project is compiled first. Errors come back as questions, and nothing is written until it compiles."#;

const ANSWERS: &str = r#"Answer the questions of a draft. answers: by number or range, {"1": "code", "5-9,12": "keep", "3": {"old": "..", "new": ".."}}. edits: other code, as in elm_change. more: numbers to show in full. cancel: drop the draft."#;

/// What a refactoring says of itself where it asks before it writes
const ASKED_ABOUT: [(&str, &str); 4] = [
    ("elm_move_function", "Move top-level Elm function or type, those in also and private helpers only they use to target .elm file, which is made if it is not there, and update all imports and callers."),
    ("elm_add_variant", "Add variant to Elm custom type (args e.g. 'Int String'). Asks for the code of each case branch, and about every place that names other variants (_ branches, ==, lists), before anything is written."),
    ("elm_remove_variant", "Remove Elm variant and its case branches. Asks what goes in the place of each constructor use before anything is written."),
    ("elm_remove_field", "Remove Elm record field from all literals, patterns, and updates project-wide. Asks what goes in the place of each read of it before anything is written."),
];

/// The refactorings that every server offers as tools of their own
fn refactorings() -> Vec<Definition> {
    use Kind::{List, Text};
    vec![
        Definition::new(
            "elm_rename",
            "Type-aware project-wide rename for Elm type, variant, function, or record field (kind?: variant|type|function|field).",
            vec![
                ("file", Text),
                ("old_name", Text),
                ("new_name", Text),
                ("kind", Text),
                ("type", Text),
            ],
            vec!["file", "old_name", "new_name"],
        ),
        Definition::new(
            "elm_move_function",
            "Move top-level Elm function or type, those in also and private helpers only they use to target .elm file and update all imports and callers.",
            vec![("file", Text), ("name", Text), ("also", List), ("target", Text)],
            vec!["file", "name", "target"],
        ),
        Definition::new(
            "elm_add_variant",
            "Add variant to Elm custom type and insert Debug.todo or custom case branches project-wide.",
            vec![
                ("file", Text),
                ("type", Text),
                ("variant", Text),
                ("args", Text),
                ("branches", List),
            ],
            vec!["file", "type", "variant"],
        ),
        Definition::new(
            "elm_remove_variant",
            "Remove Elm variant, delete its case branches, and replace constructor uses with Debug.todo.",
            vec![("file", Text), ("name", Text), ("type", Text)],
            vec!["file", "name"],
        ),
        Definition::new(
            "elm_remove_field",
            "Remove Elm record field and update all literals, patterns, and updates project-wide.",
            vec![("file", Text), ("name", Text), ("type", Text)],
            vec!["file", "name"],
        ),
    ]
}

fn query(description: &str) -> Definition {
    let annotations = Annotations {
        read_only_hint: Some(true),
        destructive_hint: false,
        open_world_hint: Some(true),
    };
    Definition::of_actions("elm_query", description, annotations)
}

/// The tools of a server that changes files
pub(crate) fn all() -> Vec<Definition> {
    [refactorings(), by_action()].concat()
}

/// The tools for all that has none of its own
fn by_action() -> Vec<Definition> {
    let reads = query("Read-only Elm queries (0-indexed line/UTF-8 byte char): definition, references, symbols, diagnostics, code_actions, notify_file_changed, help(action?).");
    let annotations = Annotations {
        read_only_hint: None,
        destructive_hint: false,
        open_world_hint: None,
    };
    let edits = Definition::of_actions(
        "elm_edit",
        "Other Elm file edits: format, apply_code_action, rename_file, move_file, erd, help(action?).",
        annotations,
    );
    vec![reads, edits]
}

/// The tools of a server that asks before it writes: the refactorings of every server,
/// which ask here, and those that it has besides
pub(crate) fn asking() -> Vec<Definition> {
    use Kind::{Flag, Object, Text};
    let along = [("edits", OBJECTS), ("draft", Text)];
    let with = |takes: Vec<(&'static str, Kind)>| [takes, along.to_vec()].concat();
    let show = Definition {
        annotations: Some(Annotations {
            read_only_hint: Some(true),
            destructive_hint: false,
            open_world_hint: None,
        }),
        ..Definition::new(
            "elm_show",
            SHOWS,
            vec![
                ("file", Text),
                ("uses", TEXTS),
                ("names", TEXTS),
                ("find", Text),
            ],
            vec![],
        )
    };
    let mut tools = vec![show];
    tools.extend(refactorings().into_iter().map(asked_about));
    tools.extend([
        Definition::new(
            "elm_add_field",
            ADDS_FIELDS,
            with(vec![("file", Text), ("type", Text), ("fields", OBJECTS)]),
            vec!["file", "type", "fields"],
        ),
        Definition::new(
            "elm_change_field",
            CHANGES_FIELD,
            with(vec![
                ("file", Text),
                ("type", Text),
                ("name", Text),
                ("new_name", Text),
                ("field_type", Text),
                ("values", Object),
                ("reads", Object),
            ]),
            vec!["file", "type", "name"],
        ),
        Definition::new(
            "elm_change_arguments",
            CHANGES_ARGUMENTS,
            with(vec![("file", Text), ("name", Text), ("arguments", ANY)]),
            vec!["file", "name", "arguments"],
        ),
        Definition::new("elm_change", CHANGES, along.to_vec(), vec!["edits"]),
        Definition::new(
            "elm_answer",
            ANSWERS,
            vec![
                ("draft", Text),
                ("answers", Object),
                ("edits", OBJECTS),
                ("more", NUMBERS),
                ("cancel", Flag),
            ],
            vec!["draft"],
        ),
    ]);
    tools.extend(by_action());
    tools
}

/// A refactoring where it asks. The questions take the place of the branches that a caller
/// can give in advance.
fn asked_about(definition: Definition) -> Definition {
    let mut asked = definition;
    let takes = &mut asked.input_schema.properties.0;
    takes.retain(|(name, _)| *name != "branches");
    if asked.name.contains("_add_") || asked.name.contains("_remove_") {
        takes.push(("edits", OBJECTS));
    }
    takes.push(("draft", Kind::Text));
    if let Some((_, says)) = ASKED_ABOUT.iter().find(|(name, _)| *name == asked.name) {
        asked.description = says.to_string();
    }
    asked
}

/// The one tool of a server that changes none
pub(crate) fn reading() -> Vec<Definition> {
    vec![query("Read-only Elm queries (0-indexed line/UTF-8 byte char): definition, references, symbols, diagnostics, code_actions, notify_file_changed, add_variant/remove_variant/remove_field(dry_run:true), help(action?).")]
}

/// How each action is called, for who asks for help
pub(crate) const HELP: [(&str, &str); 15] = [
    ("definition", "definition(file, line, char) -> Go to symbol definition (0-indexed line, UTF-8 byte char)."),
    ("references", "references(file, line, char) -> Find all references across the project (type-aware for fields)."),
    ("symbols", "symbols(file, offset?, limit?) -> List symbols in file (default limit 50)."),
    ("diagnostics", "diagnostics(file) -> Compile file and its imports. Use the entry module to check the whole project."),
    ("format", "format(file) -> Format an Elm file using elm-format."),
    ("code_actions", "code_actions(file, line, char, end_line?, end_char?, apply?) -> List actions for range, or pass apply:'<title>' to execute."),
    ("rename", "elm_rename(file, old_name, new_name, kind?, type?, line?, char?) -> Rename across project. kind: variant|type|function|field. Pass type to disambiguate fields/variants, or 0-indexed line/char."),
    ("move_function", "elm_move_function(file, name, target, also?, line?, char?) -> Move top-level function or type, others of the file (also: ['name']) and private helpers only they use to target .elm file and update imports/callers."),
    ("rename_file", "rename_file(file, new_name) -> Rename .elm file (filename only, e.g. 'New.elm') and update module, imports, and exposed-modules."),
    ("move_file", "move_file(file, target) -> Move .elm file (absolute or relative to elm.json root, e.g. 'src/Sub/File.elm') and update module/imports."),
    ("notify_file_changed", "notify_file_changed(old_path, new_path) -> Update the index after a file was renamed/moved by other means."),
    ("add_variant", "elm_add_variant(file, type, variant, args?, branches?, dry_run?) -> Pass dry_run:true to preview cases. args e.g. 'Int String'. branches: 'AddDebug' | {AddCode:'expr'} | {AddCodeWithImports:{imports:['Mod'],code:'expr'}}."),
    ("remove_variant", "elm_remove_variant(file, name, type?, line?, char?, dry_run?) -> Pass dry_run:true to preview. Constructors become Debug.todo and pattern branches are removed."),
    ("remove_field", "elm_remove_field(file, name, type?, line?, char?, dry_run?) -> Pass dry_run:true to preview. Uses whole-project type inference."),
    ("erd", "erd(file, type) -> Generate Mermaid ERD for type alias and save to erd.mmd."),
];

/// Those of them that a server which changes no file has
pub(crate) const HELP_READ_ONLY: [&str; 9] = [
    "definition",
    "references",
    "symbols",
    "diagnostics",
    "code_actions",
    "notify_file_changed",
    "add_variant",
    "remove_variant",
    "remove_field",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_is_told_with_its_arguments_in_their_order() {
        let told = serde_json::to_string(&refactorings()[1]).unwrap();
        assert_eq!(
            told,
            concat!(
                r#"{"name":"elm_move_function","description":"Move top-level Elm function or type, those in also and private helpers only they use to target .elm file and update all imports and callers.","#,
                r#""inputSchema":{"type":"object","properties":{"file":{"type":"string"},"name":{"type":"string"},"also":{"type":"array"},"target":{"type":"string"}},"required":["file","name","target"]}}"#
            )
        );
        let told = serde_json::to_string(&reading()).unwrap();
        assert!(
            told.ends_with(r#""required":["action"]},"annotations":{"readOnlyHint":true,"destructiveHint":false,"openWorldHint":true}}]"#),
            "{told}"
        );
    }
}
