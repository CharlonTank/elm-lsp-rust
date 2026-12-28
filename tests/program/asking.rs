//! What the tests of a server that asks share: a project, a client that keeps the id of its
//! draft, and the numbers of the questions

use regex::Regex;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::process::Command;

use crate::support::{assert_builds, server, Client, Dir, Pending};

pub const TICKET: &str = "src/Ticket.elm";
pub const TICKETS: &str = "src/Page/Tickets.elm";

/// What the functions label and badge give for a status that is on hold
pub const ON_HOLD: &str = r#""On hold""#;
pub const BLUE: &str = r#"( "blue", False )"#;

/// A project with a server that asks, and what a test does with them
pub struct Asking {
    pub project: Dir,
    pub client: Client,
    /// The files as they were at first
    pub before: BTreeMap<String, String>,
    draft: RefCell<String>,
}

/// The arguments of a call or some answers, with others beside or in place of them
pub fn with(mut arguments: Value, more: Value) -> Value {
    let Value::Object(more) = more else {
        panic!("{more} is no object")
    };
    arguments.as_object_mut().unwrap().extend(more);
    arguments
}

impl Asking {
    pub fn new() -> Self {
        Self::started(|_| ())
    }

    /// With a server that is started in another way too, as with another PATH
    pub fn started(change: impl FnOnce(&mut Command)) -> Self {
        let project = Dir::copy_of("fixture-drafts", "app");
        let mut command = server(&["--ask"]);
        change(command.current_dir(project.root()));
        Self {
            client: Client::start(&mut command),
            before: project.sources(),
            draft: RefCell::default(),
            project,
        }
    }

    /// Call a tool that does what it is asked for, and keep the id of the draft that its
    /// answer names
    #[track_caller]
    pub fn call(&self, tool: &str, arguments: Value) -> String {
        let text = self.client.call(tool, arguments).done();
        let id = Regex::new(r"\bd-[0-9a-f]{6}\b").unwrap();
        if let Some(id) = id.find(&text) {
            self.draft.replace(id.as_str().to_string());
        }
        text
    }

    /// Change any code
    #[track_caller]
    pub fn edit(&self, edits: Value) -> String {
        self.call("elm_change", json!({ "edits": edits }))
    }

    #[track_caller]
    pub fn show(&self, what: Value) -> String {
        self.call("elm_show", what)
    }

    /// Call a tool that changes something of the module Ticket
    #[track_caller]
    pub fn change(&self, tool: &str, arguments: Value) -> String {
        let file = json!({ "file": self.project.path(TICKET) });
        self.call(tool, with(file, arguments))
    }

    #[track_caller]
    pub fn add_variant(&self, name: &str, more: Value) -> String {
        let variant = json!({ "type": "Status", "variant": name });
        self.change("elm_add_variant", with(variant, more))
    }

    pub fn draft(&self) -> String {
        self.draft.borrow().clone()
    }

    /// Answer questions of the draft, by their numbers
    #[track_caller]
    pub fn answer(&self, answers: Value) -> String {
        self.say(json!({ "answers": answers }))
    }

    /// Give elm_answer anything
    #[track_caller]
    pub fn say(&self, said: Value) -> String {
        self.call("elm_answer", self.of_draft(said))
    }

    /// The whole code of some questions, by their numbers
    #[track_caller]
    pub fn more(&self, numbers: Value) -> String {
        self.say(json!({ "answers": {}, "more": numbers }))
    }

    /// Why elm_answer does not take something
    #[track_caller]
    pub fn refused(&self, said: Value) -> String {
        self.client
            .call("elm_answer", self.of_draft(said))
            .refused()
    }

    /// Begin to give elm_answer anything, whose answer can wait
    pub fn begin(&self, said: Value) -> Pending<'_> {
        self.client.begin("elm_answer", self.of_draft(said))
    }

    fn of_draft(&self, said: Value) -> Value {
        with(json!({ "draft": self.draft() }), said)
    }

    /// Write a module of the project, which exposes all that it has, and tell its path
    pub fn add_module(&self, name: &str, code: &str) -> String {
        let path = format!("src/{}.elm", name.replace('.', "/"));
        let text = format!("module {name} exposing (..)\n\n{code}");
        self.project.write(&path, text);
        self.project.path(&path)
    }

    /// Write some code behind all that a file has
    pub fn append(&self, path: &str, code: &str) {
        self.project.write(path, self.project.read(path) + code);
    }

    #[track_caller]
    pub fn assert_unchanged(&self) {
        assert_eq!(self.project.sources(), self.before);
    }

    #[track_caller]
    pub fn assert_builds(&self) {
        assert_builds(self.project.root(), "src/Main.elm");
    }
}

/// The number of the one question whose title has what the expression describes
#[track_caller]
pub fn number_with(text: &str, expression: &str) -> String {
    let (question, title) = (
        Regex::new(r"(?m)^\[(\d+)\] (.*)$").unwrap(),
        Regex::new(expression).unwrap(),
    );
    let questions = question.captures_iter(text).map(|it| it.extract().1);
    let of_title = questions.filter(|[_, about]| title.is_match(about));
    let found: Vec<[&str; 2]> = of_title.collect();
    let [[number, _]] = found[..] else {
        panic!(
            "{} questions are about {expression} in\n{text}",
            found.len()
        )
    };
    number.to_string()
}

/// The number of the one question whose title begins with the name of a declaration
#[track_caller]
pub fn number_of(text: &str, name: &str) -> String {
    number_with(text, &format!(r"^{name}(?:[^\w']|$)"))
}

/// Answers to the questions about a status that is on hold, which keep all that they can
#[track_caller]
pub fn answers_for(asked: &str) -> Value {
    let named = ["isClosed", "isLive", "all", "fromString", "view"];
    let mut kept = named.map(|name| number_of(asked, name)).to_vec();
    kept.push(number_with(asked, "^compares with Open:"));
    let kept = kept.into_iter().map(|number| (number, json!("keep")));
    let code = json!({ number_of(asked, "label"): ON_HOLD, number_of(asked, "badge"): BLUE });
    with(Value::Object(kept.collect()), code)
}

/// A text for each number below `count`, with something between each two
pub fn each(count: usize, between: &str, of: impl Fn(usize) -> String) -> String {
    let texts: Vec<String> = (0..count).map(of).collect();
    texts.join(between)
}

/// Check how many characters a text has at most
#[track_caller]
pub fn assert_shorter(text: &str, length: usize) {
    let own = text.chars().count();
    assert!(own < length, "{own} characters");
}
