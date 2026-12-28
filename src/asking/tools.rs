//! The tools as a server offers them that asks before it writes, and those that it has
//! besides: one for any code, and one for the answers

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::path::Path;

use super::answering::{Answers, Edit};
use super::drafts::{answer, propose, propose_edits, Said};
use super::verdict::ready_for_drafts;
use crate::failure::{refused, Outcome};
use crate::files;
use crate::tools::shape::{Arguments, Field, Shape};
use crate::tools::work::Work;
use crate::tools::Tool;

/// What a change in code is: the code that it takes the place of, whole declarations, and
/// what goes into the head of the file or out of it
fn code_change() -> Vec<Field> {
    let names = || Shape::list(Shape::Text);
    let fields = [
        ("old", Shape::Text),
        ("new", Shape::Text),
        ("source", Shape::Text),
        ("imports", names()),
        ("expose", names()),
        ("remove", names()),
        ("after", Shape::Text),
    ];
    let fields = fields.map(|(name, shape)| Field::new(name, shape, "").optional());
    fields.into()
}

fn edits() -> Field {
    let mut edit = vec![Field::new("file", Shape::Text, "")];
    edit.extend(code_change());
    let edits = Shape::list(Shape::Record(edit)).or_its_json();
    Field::new("edits", edits, "Other code that changes along")
}

fn draft() -> Field {
    Field::new("draft", Shape::Text, "The draft that the change is made in")
}

fn answers() -> Field {
    let mut full = vec![
        Field::new("code", Shape::Text, "").optional(),
        Field::new("rule", Shape::Text, "").optional(),
        Field::new("trueFor", Shape::list(Shape::Text), "").optional(),
    ];
    full.extend(code_change());
    let answer = Shape::OneOf(vec![Shape::Text, Shape::Record(full)]);
    let given = Shape::OneOf(vec![answer.clone(), Shape::list(answer)]);
    let answers = Shape::by_name(given).or_its_json();
    Field::new(
        "answers",
        answers,
        "The answers by the numbers of the questions",
    )
}

fn more() -> Field {
    let number = || Shape::OneOf(vec![Shape::Text, Shape::Integer]);
    let more = Shape::OneOf(vec![Shape::Text, Shape::Integer, Shape::list(number())]);
    Field::new("more", more, "The numbers of the questions to show in full")
}

/// The tools that work on drafts alone
pub(crate) fn own() -> [Tool; 2] {
    #[derive(Deserialize)]
    struct Change {
        edits: Vec<Edit>,
        draft: Option<String>,
    }
    #[derive(Deserialize)]
    struct Answer {
        draft: String,
        #[serde(default)]
        answers: Answers,
        #[serde(default)]
        edits: Vec<Edit>,
        #[serde(default)]
        more: Value,
        #[serde(default)]
        cancel: bool,
    }
    let change = |work: &Work, Change { edits, draft }: Change| {
        let Some(Edit { file, .. }) = edits.first() else {
            return refused("There is no edit to make");
        };
        let of = (work.service, work.call);
        if let Some(draft) = draft {
            let said = Said {
                edits,
                ..Said::default()
            };
            return answer(of, &draft, said);
        }
        let path = files::absolute(file);
        match files::project_of(&path) {
            Some(root) => propose_edits(of, &root, edits),
            None => files::no_project(&path),
        }
    };
    let take = |work: &Work, given: Answer| {
        let said = Said {
            answers: given.answers,
            edits: given.edits,
            more: numbers_in(&given.more),
            cancel: given.cancel,
        };
        answer((work.service, work.call), &given.draft, said)
    };
    let cancel = Field::new("cancel", Shape::Flag, "Whether to drop the draft");
    [
        Tool::new(
            "elm_change",
            "Change any Elm code by way of a draft",
            vec![edits(), draft().optional()],
            change,
        ),
        Tool::new(
            "elm_answer",
            "Answer the questions of a draft",
            vec![
                draft(),
                answers().optional(),
                edits().optional(),
                more().optional(),
                cancel.optional(),
            ],
            take,
        ),
    ]
}

/// Numbers and ranges of questions as one text
fn numbers_in(given: &Value) -> String {
    match given {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(numbers_in).collect();
            items.join(",")
        }
        other => other.to_string(),
    }
}

/// The same tool with what it takes where it asks
pub(crate) fn asking(mut tool: Tool) -> Tool {
    if tool.is_asked_about() {
        tool.input.extend([edits().optional(), draft().optional()]);
    }
    tool
}

/// Take what is only for the draft out of the arguments of a tool
fn taken<T: DeserializeOwned + Default>(given: &mut Arguments, name: &str) -> Outcome<T> {
    let Some(value) = given.remove(name) else {
        return Ok(T::default());
    };
    let read = serde_json::from_value(value);
    read.map_err(|error| format!("Invalid arguments: {name}: {error}").into())
}

/// Run a tool where a server asks before it writes. A change goes into a draft, a new one or
/// the one that `draft` names, with `edits` for code that has to change along, and the files
/// are written once its questions are answered and the project compiles. Where the tool only
/// reads, a change is to be expected next.
pub(crate) fn run(
    tool: &Tool,
    work: &Work,
    given: &Arguments,
    run: impl Fn(&Work, &Arguments) -> Outcome<String>,
) -> Outcome<String> {
    let mut given: Map<String, Value> = given.clone();
    let path = given.get("file_path").and_then(Value::as_str);
    let path = path.map(str::to_string);
    if !tool.is_asked_about() {
        // The tool can move the file, and elm-format takes one that is in no project
        let path = path.map(|path| files::as_spelled(&files::absolute(path)));
        let root = path.and_then(|path| files::project_of(&path));
        let said = run(work, &given)?;
        if let Some(root) = root {
            // What the tool says is right whether that can be done or not
            let _ = ready_for_drafts(work, &root);
        }
        return Ok(said);
    }
    let edits: Vec<Edit> = taken(&mut given, "edits")?;
    let joined: Option<String> = taken(&mut given, "draft")?;
    let (_, root) = files::located(Path::new(&path.unwrap_or_default()))?;
    let doing = tool.what_it_does(&given).unwrap_or(Ok(String::new()))?;
    let change = |work: &Work| run(work, &given);
    let of = (work.service, work.call);
    propose(of, &root, doing, change, edits, joined.as_deref())
}
