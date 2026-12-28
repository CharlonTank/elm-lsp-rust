//! A change of a project that no file has yet: the new texts of the files that it
//! touches, and the questions that it leaves to the agent.
//!
//! Every question knows its place. The place of one that is answered by code is a
//! stretch of a file's text, which moves along when something above it changes.
//! After the answer it is the stretch of the code that was given, so that an error
//! of the compiler in there opens the same question again.

use regex::Regex;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::ops::Range as Span;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use super::verdict::Compiled;
use crate::draft::without_line_numbers;
use crate::failure::{refused, Outcome};
use crate::parser::{line_end, line_start};
use crate::text::changes::{changes_beside, changes_by_line, with_changes, Change};
use crate::text::code::{indented, pattern_of, without_margin, without_text};
use crate::text::file::{FileText, FilesRead};
use crate::wording::{listed, NAMES};
use crate::workspace::{Companions, MissingName};
use crate::writing::NewText;

/// A Debug.todo and what it says. One that a change brings stands for code that
/// the agent has to give.
static TODO: LazyLock<Regex> = LazyLock::new(|| {
    let todo = r#"\bDebug\.todo "((?:[^"\\\n]|\\.)*)""#;
    Regex::new(todo).expect("an expression that is always the same")
});

/// The columns that the code of a branch is moved to the right from its pattern
const INNER: usize = 4;

/// Whether the Debug.todos that a change brings are questions from then on
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Todos {
    Ask,
    AsTheyAre,
}

/// What the compiler said about some code
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Problem {
    pub title: String,
    pub message: String,
}

/// The part of an expression that asks whether a value is one of some variants
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AsksFor {
    /// Where it is in the expression
    pub place: Span<usize>,
    /// The file of the type and its name
    pub home: PathBuf,
    pub type_name: String,
    /// The code of the value
    pub value: String,
    /// The variants that it is true for, and the others
    pub of: Vec<String>,
    pub not_of: Vec<String>,
    /// What stands in front of a name of the type's module there
    pub qualifier: String,
    /// Whether it names several variants
    pub is_of_several: bool,
}

/// What a question is about
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum About {
    /// A Debug.todo that the change brings, in the place of a value, or of the
    /// code of a case branch with this pattern
    Hole { pattern: Option<String> },
    /// Branches that take values which were not there when somebody wrote them:
    /// all of those, or only some of them. The agent can have a branch in front of
    /// them, whose pattern is this one where the tool knows it.
    Branch {
        takers: Vec<String>,
        partly: bool,
        pattern: Option<String>,
    },
    /// An expression that can have to be another one now
    Code {
        why: String,
        /// The code that puts what is new beside the rest
        extended: Option<String>,
        asks: Option<AsksFor>,
    },
    /// A declaration as a whole, or all that stands above the first one
    Declaration {
        name: Option<String>,
        /// Why it can have to be another one, for one that the compiler takes as it is
        why: Option<String>,
        /// The spots in it that are why
        places: Vec<Span<usize>>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct Question {
    pub number: usize,
    pub path: PathBuf,
    pub about: About,
    /// Where the code is that an answer takes the place of. `None` for one about a
    /// declaration, and where another change has taken that code away.
    pub span: Option<Span<usize>>,
    /// The column that the code begins in
    indentation: usize,
    /// The code as it was, for one that can be left like that
    pub kept: Option<String>,
    pub is_open: bool,
    /// Whether the agent has seen it as it is now
    pub is_shown: bool,
    /// Whether it has not because somebody else has changed the code that an answer takes
    /// the place of
    pub is_overtaken: bool,
    /// Whether its code is an answer of the agent
    pub is_answered: bool,
    /// What the last build says about it, and what the one before said, with
    /// whether the agent has seen that
    pub problems: Vec<Problem>,
    last: (Vec<Problem>, bool),
    is_about_error: bool,
    /// The declaration around an error, which can be another one now
    around: Option<Span<usize>>,
    is_outdated: bool,
    /// Whether other code that the agent gives can take the error away
    is_doubtful: bool,
}

impl Question {
    pub(crate) fn is_hole(&self) -> bool {
        matches!(self.about, About::Hole { .. })
    }

    /// Whether its code is an expression, and not a branch or a declaration
    pub(crate) fn is_value(&self) -> bool {
        matches!(
            self.about,
            About::Hole { pattern: None } | About::Code { .. }
        )
    }

    pub(crate) fn is_branch(&self) -> bool {
        !self.is_value() && self.declaration().is_none()
    }

    /// The name of the declaration that it is about as a whole, which is none for
    /// what stands above the first one
    pub(crate) fn declaration(&self) -> Option<Option<&str>> {
        match &self.about {
            About::Declaration { name, .. } => Some(name.as_deref()),
            _ => None,
        }
    }

    pub(crate) fn why(&self) -> Option<&str> {
        match &self.about {
            About::Code { why, .. } => Some(why),
            About::Declaration { why, .. } => why.as_deref(),
            _ => None,
        }
    }

    /// Why its code can have to be another one
    pub(crate) fn reason(&self) -> Option<String> {
        let About::Branch { takers, partly, .. } = &self.about else {
            return self.why().map(str::to_string);
        };
        let patterns: Vec<String> = takers.iter().map(|it| format!("`{it}`")).collect();
        let take = if takers.len() > 1 { "take" } else { "takes" };
        let what = if *partly { "some of it" } else { "it" };
        Some(format!("{} {take} {what}", patterns.join(" and ")))
    }

    /// Which declaration of its file it is in or about
    pub(crate) fn declaration_in(&self, file: &FileText) -> Option<usize> {
        match &self.span {
            Some(span) => file.declaration_around(span.start),
            None => file.declaration_named(self.declaration().flatten()?),
        }
    }

    pub(crate) fn takers(&self) -> &[String] {
        match &self.about {
            About::Branch { takers, .. } => takers,
            _ => &[],
        }
    }

    pub(crate) fn places(&self) -> &[Span<usize>] {
        match &self.about {
            About::Declaration { places, .. } => places,
            _ => &[],
        }
    }

    pub(crate) fn asks(&self) -> Option<&AsksFor> {
        match &self.about {
            About::Code { asks, .. } => asks.as_ref(),
            _ => None,
        }
    }

    pub(crate) fn extended(&self) -> Option<&str> {
        match &self.about {
            About::Code { extended, .. } => extended.as_deref(),
            _ => None,
        }
    }

    /// Whether its Debug.todo is in the code that it is about now
    fn is_hole_yet(&self, files: &Files) -> bool {
        let text = files.get(&self.path).map(|file| &file.text);
        let code = text.zip(self.span.clone()).map(|(text, span)| &text[span]);
        self.is_hole() && code.is_some_and(|code| code.contains(&todo_of(self.number)))
    }

    /// Whether its Debug.todo, or the code that was given for that, stays where it is while
    /// some places of a file change
    fn is_beside(&self, path: &Path, changes: &[Change]) -> bool {
        let Some(span) = &self.span else {
            return false;
        };
        // A branch has its pattern in front
        let first = match self.is_open {
            true => span.end - todo_of(self.number).len(),
            false => span.start,
        };
        let has_it = |place: &Span<usize>| place.start <= first && span.end <= place.end;
        self.path != path || !changes.iter().any(|change| has_it(&change.place))
    }
}

/// What the disk has for a file, which is nothing for a new one, and what the
/// draft has
#[derive(Debug, Clone)]
struct FileOfDraft {
    base: Option<Arc<str>>,
    text: Arc<str>,
}

type Files = BTreeMap<PathBuf, FileOfDraft>;

/// A type that gets a new variant, until the agent is told of it
#[derive(Debug, Clone)]
pub(crate) struct Subject {
    pub path: PathBuf,
    pub type_name: String,
    pub variant: String,
    /// The names in the project that go with the other variants
    pub companions: Vec<Companions>,
    /// Whether the draft tells of all the code that names those
    pub is_all: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct Draft {
    pub id: String,
    pub root: PathBuf,
    /// What it does, as in "add variant Blue to Color"
    pub doing: String,
    pub subject: Option<Subject>,
    /// The files with code that the agent wrote
    pub by_hand: BTreeSet<PathBuf>,
    /// The names of the declarations that it added, by their files
    pub added: BTreeMap<PathBuf, BTreeSet<String>>,
    /// The functions that answer several questions alike, each with the variants
    /// that it is True for
    pub rules: HashMap<String, Vec<String>>,
    /// Whether the compiler is asked although questions are open, because it knows
    /// of more
    pub needs_compiler: bool,
    /// The files that the agent named for their errors, also for those that were
    /// there before
    pub to_mend: BTreeSet<PathBuf>,
    /// Of each file with the agent's code, the text that was looked at and the
    /// names that it does not know. Several modules can have one of those, and then
    /// the agent chooses.
    pub missing: HashMap<PathBuf, (Arc<str>, Vec<MissingName>)>,
    /// The declarations of its texts
    pub read: Arc<FilesRead>,
    /// Whether the agent knows what a draft is
    pub is_told: bool,
    /// What its builds have found so far
    pub compiled: Arc<Compiled>,
    files: Files,
    questions: BTreeMap<usize, Question>,
    last_number: usize,
    /// The numbers of questions that are still to come
    reserved: VecDeque<usize>,
    /// What the agent has to know besides the questions, with the names that each is
    /// about and whether that was told of them. One about no names has an empty one.
    notes: Vec<(String, BTreeMap<String, bool>)>,
}

/// The Debug.todos in a stretch of a text, each with where it is and what it says. What
/// reads like one in a string or a comment is among them.
fn todos_of(text: &str, stretch: Span<usize>) -> impl Iterator<Item = (Span<usize>, String)> + '_ {
    let first = stretch.start;
    let found = TODO.captures_iter(&text[stretch]);
    found.filter_map(move |todo| {
        let all = todo.get(0)?.range();
        Some((first + all.start..first + all.end, todo[1].to_string()))
    })
}

/// Those that are code
fn of_code(mut todos: Vec<(Span<usize>, String)>, text: &str) -> Vec<(Span<usize>, String)> {
    if !todos.is_empty() {
        let plain = without_text(text);
        todos.retain(|(place, _)| !plain[place.clone()].starts_with(' '));
    }
    todos
}

fn todos_in(code: &str) -> Vec<(Span<usize>, String)> {
    of_code(todos_of(code, 0..code.len()).collect(), code)
}

/// The Debug.todos of a text in the lines that changes made, and in those around
/// them: one line can hold the pattern of the next one's. The rest of the text can
/// have megabytes.
fn todos_near(text: &str, changes: &[Change]) -> Vec<(Span<usize>, String)> {
    let mut found = Vec::new();
    let mut shift = 0isize;
    for Change { place, new_text } in changes {
        let at = place.start.saturating_add_signed(shift);
        shift += new_text.len() as isize - place.len() as isize;
        let first = line_start(text, line_start(text, at).saturating_sub(1));
        let last = line_end(text, at + new_text.len());
        let last = line_end(text, (last + 1).min(text.len()));
        found.extend(todos_of(text, first..last));
    }
    of_code(found, text)
}

/// The Debug.todo that a question stands for, and its number by what that says
fn todo_of(number: usize) -> String {
    format!("Debug.todo \"?{number}\"")
}

fn number_in(says: &str) -> Option<usize> {
    says.strip_prefix('?')?.parse().ok()
}

/// Take one of some texts out of them. Tells whether it is there.
fn take_out(texts: &mut Vec<String>, one: &str) -> bool {
    let at = texts.iter().position(|text| text == one);
    at.map(|at| texts.swap_remove(at)).is_some()
}

/// Where a stretch of a text is once the text has changed, or `None` where a change
/// cuts into it
fn moved(stretch: &Span<usize>, changes: &[Change]) -> Option<Span<usize>> {
    let (mut first, mut last) = (stretch.start as isize, stretch.end as isize);
    for Change { place, new_text } in changes {
        let longer = new_text.len() as isize - place.len() as isize;
        if place.end <= stretch.start {
            first += longer;
            last += longer;
        } else if place.start >= stretch.end {
            break;
        } else if place.start >= stretch.start
            && place.end <= stretch.end
            && place.len() < stretch.len()
        {
            last += longer;
        } else {
            return None;
        }
    }
    Some(first as usize..last as usize)
}

/// What a Debug.todo in a text stands for: the body of a case branch, whose stretch
/// begins with its pattern, or a value in other code
fn place_of(text: &str, todo: &Span<usize>) -> (Option<String>, usize, Span<usize>) {
    let line = line_start(text, todo.start);
    let above = line_start(text, line.saturating_sub(1));
    let head = text[above..line].trim_end_matches(['\n', '\r']);
    let pattern = head.strip_suffix(" ->").map(str::trim_start);
    let is_alone = text[line..todo.start].bytes().all(|byte| byte == b' ');
    match pattern.filter(|pattern| is_alone && !pattern.is_empty()) {
        Some(pattern) => {
            let indentation = head.len() - " ->".len() - pattern.len();
            let span = above + indentation..todo.end;
            (Some(pattern.to_string()), indentation, span)
        }
        None => (None, text[line..todo.start].chars().count(), todo.clone()),
    }
}

/// Whether two lists of errors read the same, wherever other code has moved them
fn same_problems(some: &[Problem], others: &[Problem]) -> bool {
    let is_same = |(one, other): (&Problem, &Problem)| {
        let says = |problem: &Problem| without_line_numbers(&problem.message);
        one.title == other.title && says(one) == says(other)
    };
    some.len() == others.len() && some.iter().zip(others).all(is_same)
}

/// The text with the line ends that a file has, which are "\r\n" for some
fn with_line_ends_of(base: Option<&str>, text: &str) -> String {
    match base.is_some_and(|base| base.contains("\r\n")) {
        true => text.replace("\r\n", "\n").replace('\n', "\r\n"),
        false => text.to_string(),
    }
}

impl Draft {
    pub(crate) fn new(root: &Path, doing: String) -> Self {
        // The keys of a hasher are the random numbers that the standard library has
        let random = RandomState::new().build_hasher().finish();
        Self {
            id: format!("d-{:06x}", random & 0xff_ffff),
            root: root.to_path_buf(),
            doing,
            subject: None,
            by_hand: BTreeSet::new(),
            added: BTreeMap::new(),
            rules: HashMap::new(),
            needs_compiler: false,
            to_mend: BTreeSet::new(),
            missing: HashMap::new(),
            read: Arc::default(),
            is_told: false,
            compiled: Arc::default(),
            files: Files::new(),
            questions: BTreeMap::new(),
            last_number: 0,
            reserved: VecDeque::new(),
            notes: Vec::new(),
        }
    }

    pub(crate) fn note(&mut self, text: impl Into<String>) {
        self.note_about(text, [String::new()]);
    }

    /// Something that several edits can say of names of their own, which is told once
    pub(crate) fn note_about(
        &mut self,
        text: impl Into<String>,
        names: impl IntoIterator<Item = String>,
    ) {
        let text = text.into();
        let known = self.notes.iter().position(|(known, _)| *known == text);
        let at = known.unwrap_or_else(|| {
            self.notes.push((text, BTreeMap::new()));
            self.notes.len() - 1
        });
        for name in names {
            self.notes[at].1.entry(name).or_insert(false);
        }
    }

    /// The notes that the agent was not told yet
    pub(crate) fn new_notes(&mut self) -> Vec<String> {
        let fresh = self.notes.iter_mut().filter_map(|(text, names)| {
            let mut fresh = Vec::new();
            for (name, is_told) in names.iter_mut().filter(|(_, is_told)| !**is_told) {
                *is_told = true;
                fresh.push(name.as_str());
            }
            match fresh.first()? {
                &"" => Some(text.clone()),
                _ => Some(format!("{text}: {}", listed(&fresh, NAMES, "more"))),
            }
        });
        fresh.collect()
    }

    /// The text of a file, if the draft answers for it
    pub(crate) fn text_of(&self, path: &Path) -> Option<&Arc<str>> {
        self.files.get(path).map(|file| &file.text)
    }

    /// What the disk has for a file that the draft answers for, which is nothing
    /// for a new one
    pub(crate) fn base_of(&self, path: &Path) -> Option<&Arc<str>> {
        self.files.get(path)?.base.as_ref()
    }

    /// Whether the change makes a file
    pub(crate) fn is_new(&self, path: &Path) -> bool {
        let file = self.files.get(path);
        file.is_some_and(|file| file.base.is_none())
    }

    /// Take the text of a file as it is before the change, which is none for a file
    /// that is not there. Until the draft lets go of it, it answers for the file.
    pub(crate) fn start_from(&mut self, path: &Path, base: Option<Arc<str>>) {
        if !self.files.contains_key(path) {
            let text = base.clone().unwrap_or_default();
            let file = FileOfDraft { base, text };
            self.files.insert(path.to_path_buf(), file);
        }
    }

    /// Take the new text of a file, which a refactoring has written
    pub(crate) fn hold(&mut self, path: &Path, text: &str) {
        self.start_from(path, None);
        let changes = changes_by_line(&self.files[path].text, text);
        self.change(path, changes, Todos::AsTheyAre);
    }

    /// Take what a file has on disk by now as what it had before the change: what others
    /// changed in it is changed in the draft too, and the questions about that are asked
    /// again. Returns the names of the declarations that they have changed, or `None` where
    /// that cannot be, because both have changed the same lines.
    pub(crate) fn rebase(&mut self, path: &Path, now: Option<Arc<str>>) -> Option<Vec<String>> {
        let file = self.files.get_mut(path)?;
        let (base, now) = (file.base.clone()?, now?);
        let theirs = changes_beside(&base, &file.text, &now)?;
        file.base = Some(Arc::clone(&now));
        // An answer to one about a Debug.todo takes the place of nothing else
        let asked = self
            .open()
            .filter(|one| one.path == path && !one.is_hole())
            .map(|one| (one.clone(), self.code_asked_about(one)));
        let asked: Vec<_> = asked.collect();
        self.change(path, theirs, Todos::AsTheyAre);
        for (question, before) in asked {
            let now = self.questions.get(&question.number);
            if now.is_none_or(|one| self.code_asked_about(one) != before) {
                self.ask_again(question, before.0);
            }
        }

        Some(self.read.of(&base).differing_from(&self.read.of(&now)))
    }

    /// The name of the declaration that a question is in or about, and the code that an
    /// answer takes the place of
    fn code_asked_about(&self, question: &Question) -> (Option<String>, Option<String>) {
        let Some(text) = self.text_of(&question.path) else {
            return (None, None);
        };
        let file = self.read.of(text);
        let name = question.declaration_in(&file);
        let name = name.map(|index| file.declarations[index].name.clone());
        let code = match &question.span {
            Some(span) => Some(&text[span.clone()]),
            None => file.code_named(name.as_deref()),
        };
        let code = code.map(str::to_string);
        (name, code)
    }

    /// Ask a question again whose code somebody else has changed. Where nothing is left of its
    /// place, it is about the declaration that it was in, and it goes with that one.
    fn ask_again(&mut self, question: Question, declaration: Option<String>) {
        let number = question.number;
        let text = self.text_of(&question.path);
        let file = text.map(|text| self.read.of(text));
        let is_there = file.is_some_and(|it| it.code_named(declaration.as_deref()).is_some());
        if !is_there {
            self.questions.remove(&number);
            self.note(format!(
                "Question {number} is settled, because somebody else took out {}",
                declaration.unwrap_or_default()
            ));
            return;
        }
        let now = self.questions.remove(&number);
        let now = now.unwrap_or_else(|| Question {
            about: About::Declaration {
                name: declaration,
                why: question.reason(),
                places: Vec::new(),
            },
            span: None,
            kept: None,
            ..question
        });
        let question = Question {
            is_shown: false,
            is_overtaken: true,
            ..now
        };
        self.questions.insert(number, question);
    }

    /// The call is over. Let go of the files that the change leaves as they are and
    /// that no question is about.
    pub(crate) fn release(&mut self) {
        let asked: BTreeSet<&PathBuf> = self.questions.values().map(|asked| &asked.path).collect();
        let to_mend = &self.to_mend;
        self.files.retain(|path, FileOfDraft { base, text }| {
            base.as_ref() != Some(text) || asked.contains(path) || to_mend.contains(path)
        });
        let texts = self.files.values();
        let texts = texts.flat_map(|file| file.base.iter().chain([&file.text]));
        self.read.keep(texts);
    }

    /// The files that the draft answers for, whether it changes them or not
    pub(crate) fn files(&self) -> Vec<NewText> {
        let files = self.files.iter();
        let files = files.map(|(path, FileOfDraft { base, text })| NewText {
            path: path.clone(),
            before: base.clone(),
            text: Arc::clone(text),
        });
        files.collect()
    }

    /// The files that the change writes, each with its text
    pub(crate) fn texts(&self) -> impl Iterator<Item = (&PathBuf, &Arc<str>)> {
        self.to_build_with(|_| false)
    }

    /// The files that the compiler has to read, each with its text
    pub(crate) fn to_build(&self) -> impl Iterator<Item = (&PathBuf, &Arc<str>)> {
        self.to_build_with(|path| self.to_mend.contains(path))
    }

    fn to_build_with<'d>(
        &'d self,
        is_wanted: impl Fn(&Path) -> bool + 'd,
    ) -> impl Iterator<Item = (&'d PathBuf, &'d Arc<str>)> {
        let files = self.files.iter();
        let changed = files.filter(move |(path, FileOfDraft { base, text })| {
            base.as_ref() != Some(text) || is_wanted(path)
        });
        changed.map(|(path, file)| (path, &file.text))
    }

    /// The open questions in the order of their numbers
    pub(crate) fn open(&self) -> impl Iterator<Item = &Question> {
        self.questions.values().filter(|question| question.is_open)
    }

    pub(crate) fn is_open(&self, number: usize) -> bool {
        let question = self.questions.get(&number);
        question.is_some_and(|question| question.is_open)
    }

    pub(crate) fn question(&self, number: usize) -> Outcome<&Question> {
        let question = self.questions.get(&number);
        question.ok_or_else(|| "there is no such question, or its code was replaced".into())
    }

    fn question_to_change(&mut self, number: usize) -> Outcome<&mut Question> {
        let question = self.questions.get_mut(&number);
        question.ok_or_else(|| "there is no such question, or its code was replaced".into())
    }

    /// Note that the agent sees a question
    pub(crate) fn shows(&mut self, number: usize) {
        if let Some(question) = self.questions.get_mut(&number) {
            question.is_shown = true;
            question.is_overtaken = false;
        }
    }

    /// Make changes in the text of a file, which the draft has. The questions about
    /// the file move along, and with `Todos::Ask` every Debug.todo that the changes
    /// bring is a question from now on.
    pub(crate) fn change(&mut self, path: &Path, changes: Vec<Change>, todos: Todos) {
        let Some(file) = self.files.get(path).cloned() else {
            return;
        };
        let changes = match todos {
            Todos::AsTheyAre => changes,
            Todos::Ask => self.with_holes(path, &file, changes),
        };
        let text = file.text;
        self.questions.retain(|_, question| {
            if question.path != path {
                return true;
            }
            if let Some(around) = question.around.take() {
                question.is_outdated |= changes.iter().any(|Change { place, .. }| {
                    around.start <= place.start
                        && place.start < around.end
                        && place.end >= around.start
                });
                question.around = moved(&around, &changes);
            }
            if let About::Declaration { places, .. } = &mut question.about {
                *places = places.iter().filter_map(|it| moved(it, &changes)).collect();
            }
            let Some(span) = &question.span else {
                return true;
            };
            question.span = moved(span, &changes);
            // The code that it was about is gone
            question.span.is_some() || !question.is_open || question.is_hole()
        });
        let changed: Arc<str> = Arc::from(with_changes(&text, &changes));
        for question in self.questions.values_mut() {
            let (Some(span), Some(kept)) = (&question.span, &question.kept) else {
                continue;
            };
            if question.path != path || question.is_answered || kept.is_empty() {
                continue;
            }
            // A change inside the code that a question is about, as a new name in it,
            // is there to keep too. The code that was offered in its place does not
            // have it.
            let now = &changed[span.clone()];
            if now != kept {
                question.kept = Some(now.to_string());
                if let About::Code { extended, asks, .. } = &mut question.about {
                    (*extended, *asks) = (None, None);
                }
            }
        }
        self.find_holes(path, &changed, &changes);
        if let Some(file) = self.files.get_mut(path) {
            file.text = changed;
        }
    }

    /// The changes of a file with a question in each Debug.todo that they bring. One that the
    /// file had before the draft can stand in the new code as it was, and so can the one of a
    /// question whose code the changes take the place of.
    fn with_holes(
        &mut self,
        path: &Path,
        FileOfDraft { base, text }: &FileOfDraft,
        mut changes: Vec<Change>,
    ) -> Vec<Change> {
        let code_of = |change: &Change| with_line_ends_of(base.as_deref(), &change.new_text);
        let codes: Vec<String> = changes.iter().map(code_of).collect();
        let given: Vec<_> = codes.iter().map(|code| todos_in(code)).collect();
        // Those that the file had and does not have any more where nothing changes
        let mut before: Vec<String> = Vec::new();
        if given.iter().any(|todos| !todos.is_empty()) {
            let all = todos_in(base.as_deref().unwrap_or_default());
            before.extend(all.into_iter().map(|(_, says)| says));
            let is_replaced = |place: &Span<usize>| {
                let mut places = changes.iter().map(|change| &change.place);
                places.any(|it| it.start <= place.start && place.end <= it.end)
            };
            let beside = todos_in(text).into_iter();
            for (_, says) in beside.filter(|(place, _)| !is_replaced(place)) {
                take_out(&mut before, &says);
            }
        }
        let mut seen = BTreeSet::new();
        let mut asked = Vec::new();
        for (code, todos) in codes.iter().zip(given) {
            let (mut asking, mut last) = (String::new(), 0);
            for (place, says) in todos {
                let number = number_in(&says).filter(|number| {
                    let question = self.questions.get(number).filter(|one| one.is_hole());
                    question.is_some_and(|one| !one.is_beside(path, &changes))
                });
                if number.is_some_and(|number| seen.insert(number)) {
                    continue;
                }
                if take_out(&mut before, &says) {
                    continue;
                }
                let number = self.reserved.pop_front();
                let number = self.ask(number, path, About::Hole { pattern: None }, None);
                asking.push_str(&code[last..place.start]);
                asking.push_str(&todo_of(number));
                last = place.end;
            }
            asked.push(asking + &code[last..]);
        }
        for (change, asking) in changes.iter_mut().zip(asked) {
            change.new_text = asking;
        }
        changes
    }

    /// Ask something, under a number of its own where none is kept for it. The place
    /// is that of the code, with the column that this begins in.
    fn ask(
        &mut self,
        number: Option<usize>,
        path: &Path,
        about: About,
        place: Option<(Span<usize>, usize)>,
    ) -> usize {
        let number = number.unwrap_or_else(|| {
            self.last_number += 1;
            self.last_number
        });
        let (span, indentation) = place.map_or((None, 0), |(span, column)| (Some(span), column));
        let question = Question {
            number,
            path: path.to_path_buf(),
            about,
            span,
            indentation,
            kept: None,
            is_open: true,
            is_shown: false,
            is_overtaken: false,
            is_answered: false,
            problems: Vec::new(),
            last: Default::default(),
            is_about_error: false,
            around: None,
            is_outdated: false,
            is_doubtful: false,
        };
        self.questions.insert(number, question);
        number
    }

    /// Keep the next numbers for the Debug.todos of code that is written later, so
    /// that they come first
    pub(crate) fn reserve<'c>(&mut self, new_code: impl IntoIterator<Item = &'c str>) {
        for code in new_code {
            for _ in todos_in(code) {
                self.last_number += 1;
                self.reserved.push_back(self.last_number);
            }
        }
    }

    /// Each hole is where its Debug.todo is, also where a change has moved that. An
    /// open one that a change left without a place was in code that something else
    /// replaced.
    fn find_holes(&mut self, path: &Path, text: &str, changes: &[Change]) {
        for (todo, says) in todos_near(text, changes) {
            let question = number_in(&says).and_then(|it| self.questions.get_mut(&it));
            let Some(question) = question.filter(|question| question.is_hole()) else {
                continue;
            };
            let (pattern, indentation, span) = place_of(text, &todo);
            question.path = path.to_path_buf();
            question.is_open = true;
            question.about = About::Hole { pattern };
            question.indentation = indentation;
            question.span = Some(span);
        }
        self.questions.retain(|_, question| {
            let is_lost = question.is_hole() && question.is_open && question.span.is_none();
            !(is_lost && question.path == path)
        });
    }

    /// Ask whether the branch at a place of a file, and those below it with the other
    /// patterns of `takers`, are right for the values that they take
    pub(crate) fn ask_about_branch(
        &mut self,
        path: &Path,
        at: usize,
        indentation: usize,
        (takers, partly, pattern): (Vec<String>, bool, Option<String>),
    ) {
        let about = About::Branch {
            takers,
            partly,
            pattern,
        };
        let number = self.ask(None, path, about, Some((at..at, indentation)));
        self.keeps(number, String::new());
    }

    fn keeps(&mut self, number: usize, code: String) {
        if let Some(question) = self.questions.get_mut(&number) {
            question.kept = Some(code);
        }
    }

    /// Ask whether an expression is right as it is, and say why. Where that is known,
    /// `extended` is the code that puts what is new beside the rest, and `asks` which
    /// variants of a value it asks for.
    pub(crate) fn ask_about_code(
        &mut self,
        path: &Path,
        span: Span<usize>,
        why: String,
        extended: Option<String>,
        asks: Option<AsksFor>,
    ) {
        let Some(text) = self.text_of(path).cloned() else {
            return;
        };
        let column = text[line_start(&text, span.start)..span.start]
            .chars()
            .count();
        let about = About::Code {
            why,
            extended,
            asks,
        };
        let kept = text[span.clone()].to_string();
        let number = self.ask(None, path, about, Some((span, column)));
        self.keeps(number, kept);
    }

    /// Ask whether a declaration is right as it is, and say why. `places` are the
    /// spots in it that are why.
    pub(crate) fn ask_about_declaration(
        &mut self,
        path: &Path,
        name: String,
        why: String,
        places: Vec<Span<usize>>,
    ) {
        let about = About::Declaration {
            name: Some(name),
            why: Some(why),
            places,
        };
        self.ask(None, path, about, None);
    }

    /// Ask about an error of the compiler at a place of a file, in the declaration of
    /// that name, which is the stretch `around`, or above the first one. In the code
    /// of an answer it opens that question again.
    pub(crate) fn ask_about_problem(
        &mut self,
        path: &Path,
        at: usize,
        name: Option<&str>,
        around: Option<Span<usize>>,
        problem: Problem,
    ) {
        let is_about_it =
            |asked: &&Question| asked.path == path && asked.declaration() == Some(name);
        let known = self.answer_at(path, at);
        let known = known.or_else(|| self.questions.values().find(is_about_it));
        let number = known.map(|question| question.number).unwrap_or_else(|| {
            let about = About::Declaration {
                name: name.map(str::to_string),
                why: None,
                places: Vec::new(),
            };
            self.ask(None, path, about, None)
        });
        if let Some(question) = self.questions.get_mut(&number) {
            question.is_open = true;
            question.is_shown = false;
            question.is_outdated = false;
            question.is_doubtful = false;
            question.is_about_error = true;
            question.around = around.filter(|_| question.span.is_none());
            question.problems.push(problem);
        }
    }

    /// The question whose answer has the code at a place of a file
    fn answer_at(&self, path: &Path, at: usize) -> Option<&Question> {
        self.questions.values().find(|asked| {
            let has_it = asked.span.as_ref().is_some_and(|span| span.contains(&at));
            asked.path == path && asked.is_answered && has_it
        })
    }

    pub(crate) fn is_in_answer(&self, path: &Path, at: usize) -> bool {
        self.answer_at(path, at).is_some()
    }

    /// Whether a question of the change itself is open about the code in a stretch of
    /// a file, or about the declaration of that name. An error there can come from
    /// what is still asked.
    pub(crate) fn is_asked_about(
        &self,
        path: &Path,
        name: Option<&str>,
        around: Option<&Span<usize>>,
    ) -> bool {
        let mut open = self.open();
        open.any(|question| {
            let is_there = match &question.span {
                Some(span) => around.is_some_and(|around| around.contains(&span.start)),
                None => question.declaration() == Some(name),
            };
            question.path == path && !question.is_about_error && is_there
        })
    }

    /// Forget what the compiler said, before it says it again
    pub(crate) fn forget_problems(&mut self) {
        for question in self.questions.values_mut() {
            question.last = (std::mem::take(&mut question.problems), question.is_shown);
        }
    }

    /// All errors are told. Close the questions about those that are gone, and do not
    /// show one again that the agent has seen with the same errors. What was found in
    /// a file that could not be looked at this time, as `is_unreached` tells, is still
    /// to be answered.
    pub(crate) fn settle_problems(&mut self, is_unreached: impl Fn(&Path) -> bool) {
        for question in self.questions.values_mut() {
            if !question.is_about_error {
                continue;
            }
            let (problems, is_shown) = &question.last;
            if !question.problems.is_empty() {
                question.is_shown |= *is_shown && same_problems(&question.problems, problems);
            } else if !problems.is_empty() && is_unreached(&question.path) {
                (question.problems, question.is_shown) = question.last.clone();
                question.is_open = true;
            } else {
                question.is_open = question.is_hole_yet(&self.files);
            }
        }
    }

    /// Note whether what a call gives can have what the open errors miss, wherever
    /// those are. That is for the compiler to say then.
    pub(crate) fn doubt_errors(&mut self, is_possible: bool) {
        for question in self.questions.values_mut().filter(|asked| asked.is_open) {
            question.is_doubtful = is_possible && question.is_about_error;
        }
    }

    /// Close the questions about errors that the compiler has to look for again before
    /// it has any for the agent: the code around them has changed since it found them,
    /// or other code that they can hang on
    pub(crate) fn close_outdated(&mut self) {
        for question in self.questions.values_mut() {
            if question.is_outdated || question.is_doubtful {
                question.is_open = question.is_hole_yet(&self.files);
                question.is_about_error &= !question.is_outdated;
            }
        }
    }

    /// Take a question as answered by code that is in place already, unless its
    /// Debug.todo is in that code
    pub(crate) fn close(&mut self, number: usize) {
        if let Some(question) = self.questions.get_mut(&number) {
            question.is_open = question.is_hole_yet(&self.files);
            question.is_about_error = false;
        }
    }

    /// Leave the code that a question is about as it was
    pub(crate) fn keep(&mut self, number: usize) -> Outcome<()> {
        let question = self.question(number)?;
        let is_right = question.why().is_some() && question.problems.is_empty();
        if question.kept.is_none() && !is_right {
            // What is given beside it can have the code
            return match question.is_doubtful {
                true => Ok(()),
                false => refused("it needs code, and cannot be kept"),
            };
        }
        if let Some(kept) = question.kept.clone().filter(|_| question.is_answered) {
            self.fill(number, &kept)?;
        }
        let question = self.question_to_change(number)?;
        question.is_open = false;
        question.is_answered = false;
        question.is_about_error = false;
        Ok(())
    }

    /// Put what is new beside the rest in the expression that a question is about
    pub(crate) fn extend(&mut self, number: usize) -> Outcome<()> {
        match self.question(number)?.extended().map(str::to_string) {
            Some(code) => self.fill(number, &code),
            None => refused("\"add\" is not offered there, so give the code"),
        }
    }

    /// Put the call of a function in the place of the code that asks for variants of a
    /// value
    pub(crate) fn call_from(&mut self, number: usize, call: &str) -> Outcome<()> {
        let question = self.question(number)?;
        let (Some(kept), Some(asks)) = (&question.kept, question.asks()) else {
            return refused("it asks for no variants of a value");
        };
        let code = [&kept[..asks.place.start], call, &kept[asks.place.end..]].concat();
        self.fill(number, &code)
    }

    /// The brackets around all of the code that asks for variants, if there are some
    pub(crate) fn brackets_around(&self, question: &Question) -> Option<Span<usize>> {
        let is_all = question.asks()?.place == (0..question.kept.as_ref()?.len());
        self.with_brackets(question).filter(|_| is_all)
    }

    /// The code of a question with the brackets around it, if it stands in some
    fn with_brackets(&self, question: &Question) -> Option<Span<usize>> {
        let (text, span) = (self.text_of(&question.path)?, question.span.as_ref()?);
        let is_in_some = text[..span.start].ends_with('(') && text[span.end..].starts_with(')');
        is_in_some.then(|| span.start - 1..span.end + 1)
    }

    /// Have a question be about the brackets around its code too
    pub(crate) fn take_brackets(&mut self, number: usize) -> Outcome<()> {
        let question = self.question(number)?;
        let Some(span) = self.brackets_around(question) else {
            return Ok(());
        };
        let text = self.text_of(&question.path).cloned().unwrap_or_default();
        let question = self.question_to_change(number)?;
        let kept = text[span.clone()].to_string();
        if let About::Code { extended, asks, .. } = &mut question.about {
            *extended = extended.take().map(|code| format!("({code})"));
            if let Some(asks) = asks {
                asks.place.end = kept.len();
            }
        }
        question.indentation = question.indentation.saturating_sub(1);
        question.kept = Some(kept);
        question.span = Some(span);
        Ok(())
    }

    /// The stretch whose place the code of an answer takes, with the brackets around a
    /// Debug.todo. The new code comes with its own where it needs them.
    pub(crate) fn place_of_answer(&self, question: &Question) -> Outcome<Span<usize>> {
        let Some(span) = question.span.clone() else {
            return refused("its code was replaced by another change. Say it with edits");
        };
        let is_in_brackets = question.is_hole() && question.is_value();
        let brackets = self.with_brackets(question).filter(|_| is_in_brackets);
        Ok(brackets.unwrap_or(span))
    }

    /// Put the code of an answer in its place
    pub(crate) fn answer(&mut self, number: usize, code: &str) -> Outcome<()> {
        let written = without_margin(code);
        if written.is_empty() {
            return refused("the code is empty");
        }
        let question = self.question_to_change(number)?;
        let column = question.indentation;
        let (pattern, is_in_front) = match &mut question.about {
            About::Hole {
                pattern: pattern @ Some(_),
            } => (pattern, false),
            About::Branch { pattern, .. } => (pattern, true),
            _ => return self.fill(number, &indented(&written, column)),
        };
        let given = pattern_of(&written);
        // A second answer can be the code alone
        if let Some(given) = given {
            *pattern = Some(given.to_string());
        }
        let Some(pattern) = pattern else {
            return refused(
                "give the whole branch, with its pattern in front: `( pattern ) -> code`",
            );
        };
        let branch = match given {
            Some(_) => indented(&written, column),
            None => {
                let inner = column + INNER;
                let code = indented(&written, inner);
                format!("{pattern} ->\n{}{code}", " ".repeat(inner))
            }
        };
        // In front of the branch that took the values so far
        let behind = format!("\n\n{}", " ".repeat(column));
        let behind = if is_in_front { behind.as_str() } else { "" };
        self.fill(number, &(branch + behind))
    }

    fn fill(&mut self, number: usize, new_text: &str) -> Outcome<()> {
        let question = self.question(number)?;
        let (path, place) = (question.path.clone(), self.place_of_answer(question)?);
        let question = self.question_to_change(number)?;
        question.is_open = false;
        question.is_answered = true;
        question.is_about_error = false;
        let length = |draft: &Self| draft.text_of(&path).map_or(0, |text| text.len());
        let before = length(self);
        let change = Change {
            place: place.clone(),
            new_text: new_text.to_string(),
        };
        self.change(&path, vec![change], Todos::Ask);
        let end = place.end + length(self) - before;
        // Code that has the Debug.todo of the question in it leaves the question open there
        let question = self.question_to_change(number)?;
        if !question.is_open {
            question.span = Some(place.start..end);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LABEL: &str = "module Label exposing (..)\n\n\nlabel color =\n    case color of\n        Red ->\n            \"red\"\n\n\nisRed color =\n    color == Red\n";

    fn path() -> PathBuf {
        PathBuf::from("/p/src/Label.elm")
    }

    fn draft() -> Draft {
        let mut draft = Draft::new(Path::new("/p"), "add variant Blue".to_string());
        draft.start_from(&path(), Some(Arc::from(LABEL)));
        draft
    }

    fn at(text: &str, code: &str) -> Span<usize> {
        let start = text.find(code).unwrap();
        start..start + code.len()
    }

    fn insert(place: usize, new_text: &str) -> Vec<Change> {
        let place = place..place;
        let new_text = new_text.to_string();
        vec![Change { place, new_text }]
    }

    /// A draft with a new branch, and a question about the comparison below it
    fn with_branch() -> Draft {
        let mut draft = draft();
        let behind = at(LABEL, "\"red\"").end;
        let branch = "\n\n        Blue ->\n            Debug.todo \"Blue\"";
        draft.reserve([branch]);
        let comparison = at(LABEL, "color == Red");
        let why = "compares with Red".to_string();
        let extended = Some("(color == Red || color == Blue)".to_string());
        draft.ask_about_code(&path(), comparison, why, extended, None);
        draft.change(&path(), insert(behind, branch), Todos::Ask);
        draft
    }

    fn text(draft: &Draft) -> &str {
        draft.text_of(&path()).unwrap()
    }

    fn numbers(draft: &Draft) -> Vec<usize> {
        draft.open().map(|question| question.number).collect()
    }

    #[test]
    fn a_debug_todo_of_a_change_is_a_question_and_its_answer_goes_there() {
        let mut draft = with_branch();
        assert_eq!(numbers(&draft), [1, 2]);
        let hole = draft.question(1).unwrap();
        assert_eq!(
            hole.about,
            About::Hole {
                pattern: Some("Blue".to_string())
            }
        );
        assert_eq!(
            &text(&draft)[hole.span.clone().unwrap()],
            "Blue ->\n            Debug.todo \"?1\""
        );
        // The comparison below has moved along
        let comparison = draft.question(2).unwrap().span.clone().unwrap();
        assert_eq!(&text(&draft)[comparison], "color == Red");

        draft.answer(1, "\"blue\"").unwrap();
        assert!(text(&draft).contains("        Blue ->\n            \"blue\"\n"));
        assert_eq!(numbers(&draft), [2]);
        draft.extend(2).unwrap();
        assert!(text(&draft).ends_with("isRed color =\n    (color == Red || color == Blue)\n"));
        assert!(numbers(&draft).is_empty());

        // A second answer takes the place of the first one, also with a pattern
        draft
            .answer(1, "Blue ->\n    case color of\n        _ -> \"b\"")
            .unwrap();
        assert!(text(&draft)
            .contains("        Blue ->\n            case color of\n                _ -> \"b\"\n"));
        draft.keep(2).unwrap();
        assert!(text(&draft).ends_with("isRed color =\n    color == Red\n"));
        assert!(draft.keep(1).is_err());
        assert!(draft.answer(3, "x").is_err());
    }

    #[test]
    fn an_error_in_an_answer_opens_its_question_again() {
        let mut draft = with_branch();
        draft.answer(1, "blue").unwrap();
        draft.keep(2).unwrap();
        let problem = || Problem {
            title: "NAMING ERROR".to_string(),
            message: "I cannot find a `blue` variable\n7| blue".to_string(),
        };
        let error = at(text(&draft), "\n            blue").end - 1;
        let around = at(text(&draft), "label color");
        draft.forget_problems();
        draft.ask_about_problem(
            &path(),
            error,
            Some("label"),
            Some(around.clone()),
            problem(),
        );
        draft.settle_problems(|_| false);
        assert_eq!(numbers(&draft), [1]);
        draft.shows(1);

        // The same error on another line is nothing new
        draft.forget_problems();
        let moved = Problem {
            message: problem().message.replace('7', "9"),
            ..problem()
        };
        draft.ask_about_problem(&path(), error, Some("label"), Some(around), moved);
        draft.settle_problems(|_| false);
        assert!(draft.question(1).unwrap().is_shown);

        // It is gone, or its file could not be looked at
        for (is_unreached, open) in [(true, vec![1]), (false, vec![])] {
            draft.forget_problems();
            draft.settle_problems(|_| is_unreached);
            assert_eq!(numbers(&draft), open);
        }
    }

    #[test]
    fn a_change_of_somebody_else_moves_the_questions_along() {
        let mut draft = with_branch();
        let theirs = LABEL.replace(
            "module Label exposing (..)",
            "module Label exposing (..)\n\nimport Html",
        );
        let names = draft.rebase(&path(), Some(Arc::from(theirs.as_str())));
        assert_eq!(names, Some(Vec::new()));
        assert!(text(&draft).contains("import Html\n\n\nlabel color"));
        let comparison = draft.question(2).unwrap().span.clone().unwrap();
        assert_eq!(&text(&draft)[comparison], "color == Red");
        assert_eq!(draft.base_of(&path()).unwrap().as_ref(), theirs);
        // Both have changed the same line
        draft.extend(2).unwrap();
        let theirs = theirs.replace("color == Red", "color /= Red");
        assert_eq!(draft.rebase(&path(), Some(Arc::from(theirs))), None);
        assert_eq!(draft.rebase(&path(), None), None);
    }

    #[test]
    fn a_question_is_asked_again_where_somebody_else_has_changed_its_code() {
        let theirs = |old: &str, new: &str| {
            let mut draft = with_branch();
            draft.shows(1);
            draft.shows(2);
            let now = LABEL.replace(old, new);
            let names = draft.rebase(&path(), Some(Arc::from(now)));
            (names.unwrap(), draft)
        };
        let is_red = vec!["isRed".to_string()];
        // Beside the code, in it, and all of it
        let (names, draft) = theirs("color == Red", "color == Red -- checked");
        assert_eq!(names, is_red);
        assert!(draft.open().all(|one| one.is_shown && !one.is_overtaken));

        let (_, mut draft) = theirs("color == Red", "color == deep Red");
        let asked = draft.question(2).unwrap();
        assert!(asked.is_overtaken && !asked.is_shown && asked.extended().is_none());
        assert_eq!(asked.kept.as_deref(), Some("color == deep Red"));
        draft.shows(2);
        assert!(!draft.question(2).unwrap().is_overtaken);
        assert!(draft.question(1).unwrap().is_shown);

        let (_, mut draft) = theirs("color == Red", "isDeep color");
        let asked = draft.question(2).unwrap();
        assert_eq!(asked.declaration(), Some(Some("isRed")));
        assert_eq!(asked.why(), Some("compares with Red"));
        assert!(asked.is_overtaken);
        draft.keep(2).unwrap();
        assert_eq!(numbers(&draft), [1]);

        // With the declaration goes what was asked about it
        let (names, mut draft) = theirs("isRed color =\n    color == Red\n", "");
        assert_eq!((names, numbers(&draft)), (is_red, vec![1]));
        assert_eq!(
            draft.new_notes(),
            ["Question 2 is settled, because somebody else took out isRed"]
        );
    }

    #[test]
    fn a_debug_todo_that_is_nothing_new_is_no_question() {
        let mut draft = with_branch();
        let mut add = |code: &str| {
            let end = text(&draft).len();
            draft.change(&path(), insert(end, code), Todos::Ask);
            (text(&draft)[end..].to_string(), numbers(&draft))
        };
        // The number of another question that is open, and of one that is about no such thing
        let (written, open) = add("a =\n    Debug.todo \"?1\"\n");
        assert_eq!(written, "a =\n    Debug.todo \"?3\"\n");
        assert_eq!(open, [1, 2, 3]);
        let (written, _) = add("b =\n    f (Debug.todo \"?2\") (Debug.todo \"?2\")\n");
        assert_eq!(
            written,
            "b =\n    f (Debug.todo \"?4\") (Debug.todo \"?5\")\n"
        );
        // What only reads like one
        let plain = "-- Debug.todo \"c\"\nc =\n    \"\"\"Debug.todo \"?1\" \"\"\"\n";
        assert_eq!(add(plain), (plain.to_string(), vec![1, 2, 3, 4, 5]));
        let hole = draft.question(1).unwrap().span.clone().unwrap();
        assert!(text(&draft)[hole].starts_with("Blue ->"));
        // One that has its code by now is open again in the place of that, and nowhere else
        draft.answer(1, "deep").unwrap();
        let end = text(&draft).len();
        let elsewhere = insert(end, "d =\n    Debug.todo \"?1\"\n");
        draft.change(&path(), elsewhere, Todos::Ask);
        assert_eq!(numbers(&draft), [2, 3, 4, 5, 6]);
        draft.answer(1, "deep (Debug.todo \"?1\")").unwrap();
        assert_eq!(numbers(&draft), [1, 2, 3, 4, 5, 6]);

        // One of the project itself can go to another place, and none comes to it
        let mut draft = Draft::new(Path::new("/p"), String::new());
        let own = "a =\n    f 1 (Debug.todo \"later\")\n";
        draft.start_from(&path(), Some(Arc::from(own)));
        let mut write = |old: &str, new: &str| {
            let (place, new_text) = (at(text(&draft), old), new.to_string());
            draft.change(&path(), vec![Change { place, new_text }], Todos::Ask);
            (text(&draft).to_string(), numbers(&draft))
        };
        let (moved, open) = write("1 (Debug.todo \"later\")", "(Debug.todo \"later\") 1");
        assert_eq!(moved, "a =\n    f (Debug.todo \"later\") 1\n");
        assert!(open.is_empty());
        let (more, open) = write("1", "(Debug.todo \"later\")");
        assert_eq!(
            more,
            "a =\n    f (Debug.todo \"later\") (Debug.todo \"?1\")\n"
        );
        assert_eq!(open, [1]);
        // It is the same one when it comes back
        write("(Debug.todo \"later\")", "0");
        let (back, open) = write("(Debug.todo \"?1\")", "(Debug.todo \"later\")");
        assert_eq!(back, "a =\n    f 0 (Debug.todo \"later\")\n");
        assert!(open.is_empty());
    }

    #[test]
    fn a_question_goes_with_its_code_and_a_file_that_nothing_is_about_too() {
        let mut draft = with_branch();
        let all = 0..text(&draft).len();
        let change = Change {
            place: all,
            new_text: LABEL.to_string(),
        };
        draft.change(&path(), vec![change], Todos::Ask);
        assert!(numbers(&draft).is_empty());
        assert_eq!(draft.texts().count(), 0);
        draft.release();
        assert!(draft.files().is_empty());
    }

    #[test]
    fn code_in_a_file_with_other_line_ends_has_those() {
        let mut draft = Draft::new(Path::new("/p"), String::new());
        let text = "module A exposing (..)\r\n\r\n\r\na =\r\n    1\r\n";
        draft.start_from(&path(), Some(Arc::from(text)));
        let end = text.len();
        let code = "\n\nb =\n    Debug.todo \"b\"\n";
        draft.change(&path(), insert(end, code), Todos::Ask);
        assert!(super::tests::text(&draft).ends_with("\r\n\r\nb =\r\n    Debug.todo \"?1\"\r\n"));
        draft.answer(1, "2").unwrap();
        assert!(super::tests::text(&draft).ends_with("b =\r\n    2\r\n"));
    }

    #[test]
    fn a_debug_todo_in_brackets_takes_code_with_or_without_them() {
        let mut draft = draft();
        let place = at(LABEL, "\"red\"");
        let change = Change {
            place,
            new_text: "text (Debug.todo \"x\")".to_string(),
        };
        draft.change(&path(), vec![change], Todos::Ask);
        draft.answer(1, "red").unwrap();
        assert!(text(&draft).contains("            text red\n"));
        draft.answer(1, "(f red)").unwrap();
        assert!(text(&draft).contains("            text (f red)\n"));
    }
}
