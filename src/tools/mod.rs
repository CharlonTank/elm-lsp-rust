//! What the tools do, and what each one takes

use serde::de::DeserializeOwned;
use serde_json::Value;

mod arguments;
mod fields;
mod kept_types;
mod looking;
mod moving;
mod names;
mod placed;
mod relocating;
mod renaming;
pub(crate) mod shape;
mod variants;
pub(crate) mod work;

use crate::failure::Outcome;
use crate::wording::nothing_to_do;
use shape::{Arguments, Field, Shape};
use work::Work;

type Run = Box<dyn Fn(&Work, &Arguments) -> Outcome<String> + Send + Sync>;
type Say = Box<dyn Fn(&Arguments) -> Outcome<String> + Send + Sync>;

/// A tool, whoever serves it. It gets arguments that fit its input.
pub(crate) struct Tool {
    pub name: &'static str,
    pub description: String,
    /// Whether it changes no source file. Such calls of one project run together.
    pub reads: bool,
    pub input: Vec<Field>,
    run: Run,
    doing: Option<Say>,
    about: Option<Say>,
}

/// The arguments of a call as a tool has them
fn read<A: DeserializeOwned>(given: &Arguments) -> Outcome<A> {
    let read = serde_json::from_value(Value::Object(given.clone()));
    read.map_err(|error| format!("Invalid arguments: {error}").into())
}

impl Tool {
    /// One that changes source files
    pub(crate) fn new<A: DeserializeOwned + 'static>(
        name: &'static str,
        description: impl Into<String>,
        input: Vec<Field>,
        run: impl Fn(&Work, A) -> Outcome<String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            name,
            description: description.into(),
            reads: false,
            input,
            run: Box::new(move |work, given| run(work, read(given)?)),
            doing: None,
            about: None,
        }
    }

    fn that_reads(self) -> Self {
        Self {
            reads: true,
            ..self
        }
    }

    /// Have the change of the tool be one that can be asked about, and say what it
    /// does, as in "add variant Blue to Color". That is said before the tool runs, and so
    /// before a place is known that the client leaves out.
    fn doing<A: DeserializeOwned + 'static>(self, say: fn(A) -> String) -> Self {
        let doing: Say = Box::new(move |given| Ok(say(read(given)?)));
        Self {
            doing: Some(doing),
            ..self
        }
    }

    /// Say what the client of the tool works on: the name of a declaration, or of a
    /// field with its type
    fn about<A: DeserializeOwned + 'static>(self, say: fn(A) -> String) -> Self {
        let about: Say = Box::new(move |given| Ok(say(read(given)?)));
        Self {
            about: Some(about),
            ..self
        }
    }

    pub(crate) fn run(&self, work: &Work, given: &Arguments) -> Outcome<String> {
        let told = (self.run)(work, given)?;
        match self.what_it_does(given) {
            Some(change) if work.is_without_effect() => {
                Ok(format!("{}. No file was changed.", nothing_to_do(&change?)))
            }
            _ => Ok(told),
        }
    }

    pub(crate) fn is_asked_about(&self) -> bool {
        self.doing.is_some()
    }

    /// What a change of the tool does, for one that can be asked about
    pub(crate) fn what_it_does(&self, given: &Arguments) -> Option<Outcome<String>> {
        self.doing.as_ref().map(|say| say(given))
    }

    pub(crate) fn what_it_is_about(&self, given: &Arguments) -> Option<Outcome<String>> {
        self.about.as_ref().map(|say| say(given))
    }
}

fn elm_file(about: &str) -> Field {
    Field::new("file_path", Shape::Text, about)
}

/// A line, a column or a count
fn count(name: &'static str, about: impl Into<String>) -> Field {
    Field::new(name, Shape::Count, about)
}

/// A column that the caller gives, in bytes as those in the answers are
fn column(name: &'static str, about: &str) -> Field {
    let about = format!(
        "{about} (0-indexed), counted in UTF-8 bytes on a line with non-ASCII text before it"
    );
    count(name, about)
}

/// The fields that point at something, which is a `subject` or anything
fn position(subject: Option<&str>) -> [Field; 2] {
    let (line, character) = match subject {
        Some(subject) => (
            format!("Line number of the {subject} (0-indexed)"),
            format!("Character position within the {subject}"),
        ),
        None => (
            "Line number (0-indexed)".to_string(),
            "Character position".to_string(),
        ),
    };
    [count("line", line), column("character", &character)]
}

/// The tool that renames whatever stands at a position
pub(crate) fn rename() -> Tool {
    renaming::rename()
}

/// The tools of the command line, in the order in which it lists them
pub(crate) fn all() -> Vec<Tool> {
    vec![
        looking::definition(),
        looking::references(),
        looking::symbols(),
        looking::show(),
        relocating::format_file(),
        looking::diagnostics(),
        looking::code_actions(),
        looking::apply_code_action(),
        renaming::rename_variant(),
        renaming::rename_type(),
        renaming::rename_function(),
        renaming::rename_field(),
        moving::move_function(),
        variants::prepare_remove_variant(),
        variants::remove_variant(),
        relocating::rename_file(),
        relocating::move_file(),
        relocating::notify_file_changed(),
        looking::generate_erd(),
        fields::prepare_remove_field(),
        fields::remove_field(),
        fields::add_field(),
        fields::change_field(),
        arguments::change_arguments(),
        variants::prepare_add_variant(),
        variants::add_variant(),
    ]
}
