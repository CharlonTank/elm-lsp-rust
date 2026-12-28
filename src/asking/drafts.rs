//! What a call does with a draft: make a change in it, or take the answers to its
//! questions, and go on with it as far as that goes

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::answering::{Answers, Edit};
use super::describing::{describe_questions, how_to_answer, Described, Files};
use super::draft::{Draft, Question, Subject};
use super::formatting::formatted_as_before;
use super::numbers::{from_ranges, in_ranges, not_numbers};
use super::verdict::Verdict;
use super::{Asking, Fate};
use crate::failure::{refused, Failure, Outcome};
use crate::files;
use crate::later::Later;
use crate::parallel::{in_parallel, locked};
use crate::project::{uri_of, Project};
use crate::service::{Call, Service};
use crate::telling::subject::{describe_companions, describe_type};
use crate::text::head_form::head_in_order;
use crate::tools::work::{hold_for, texts_of, Work};
use crate::wording::{in_files, listed, name_from, nothing_to_do, NAMES};
use crate::writing::{check_current, NewText};

/// How long a draft is kept that nobody answers, and how many there are at most
const LIFE: Duration = Duration::from_secs(6 * 60 * 60);
const MOST_DRAFTS: usize = 50;

/// How often a call has a draft compiled where other files change every time
const MOST_BUILDS: usize = 3;

/// How many files a draft of other code is called by
const FILES_NAMED: usize = 3;

/// The drafts that wait for the agent, the one that was answered last at the end
#[derive(Default)]
pub(crate) struct Drafts {
    waiting: Mutex<Vec<(Instant, Draft)>>,
}

impl Drafts {
    fn keep(&self, draft: Draft) {
        let mut waiting = locked(&self.waiting);
        waiting.retain(|(_, one)| one.id != draft.id);
        waiting.push((Instant::now(), draft));
        if waiting.len() > MOST_DRAFTS {
            let (_, oldest) = waiting.remove(0);
            oldest.compiled.needs_none_ahead();
        }
    }

    fn forget(&self, id: &str) {
        self.retain(|_, draft| draft.id != id);
    }

    fn retain(&self, is_kept: impl Fn(&Instant, &Draft) -> bool) {
        locked(&self.waiting).retain(|(since, draft)| {
            let is_kept = is_kept(since, draft);
            if !is_kept {
                draft.compiled.needs_none_ahead();
            }
            is_kept
        });
    }

    /// Let those go that nobody has answered for a long time
    pub(crate) fn tidy(&self) {
        self.retain(|since, _| since.elapsed() < LIFE);
    }

    fn named(&self, id: &str) -> Outcome<Draft> {
        self.tidy();
        let waiting = locked(&self.waiting);
        match waiting.iter().find(|(_, draft)| draft.id == id) {
            Some((_, draft)) => Ok(draft.clone()),
            None => refused(format!(
                "There is no draft {id}. It was written or cancelled, or the server no longer has it, as after a restart. Where the files lack the change, make it again."
            )),
        }
    }

    /// The project of a draft, if it is there
    pub(crate) fn root_of(&self, id: &str) -> Option<PathBuf> {
        let waiting = locked(&self.waiting);
        let draft = waiting.iter().find(|(_, draft)| draft.id == id);
        draft.map(|(_, draft)| draft.root.clone())
    }
}

/// What an agent says to the questions of a draft
#[derive(Default)]
pub(super) struct Said {
    pub answers: Answers,
    /// Other code that changes along
    pub edits: Vec<Edit>,
    /// The questions to show with the whole declarations that they are about
    pub more: String,
    pub cancel: bool,
}

/// Work on a draft with an index that has its texts. The agent hears nothing of a call that
/// is cancelled, and will make it again, so that one leaves the draft as it was. So does one
/// that starts over.
fn on_draft(
    service: &Service,
    call: &Call,
    (draft, fate): (Draft, Fate),
    run: impl FnOnce(&Asking) -> Outcome<String>,
) -> Outcome<String> {
    let root = draft.root.clone();
    let draft = RefCell::new(draft);
    let work = Work::on(service, call, &draft);
    let asking = Asking {
        project: work.project(&root)?,
        work,
        draft: &draft,
        fate: Cell::new(fate),
        overtaken: RefCell::default(),
    };
    let said = run(&asking);
    let fate = asking.fate.get();
    drop(asking);
    let is_past = matches!(said, Err(Failure::FilesChanged(_))) || call.is_cancelled();
    let mut draft = draft.into_inner();
    match fate {
        Fate::Over => service.drafts.forget(&draft.id),
        Fate::Kept if !is_past => {
            draft.release();
            service.drafts.keep(draft);
        }
        _ => {}
    }
    said
}

/// Make a change in a draft of the project at `root`. `doing` says what it does, as in "add
/// variant Blue to Color", `change` runs the refactoring, and `edits` have other code that
/// changes along. `joined` names a draft that has changes already, which is compiled and
/// written with this one. Returns the questions, or what was written.
pub(super) fn propose(
    (service, call): (&Service, &Call),
    root: &Path,
    doing: String,
    change: impl FnOnce(&Work) -> Outcome<String>,
    edits: Vec<Edit>,
    joined: Option<&str>,
) -> Outcome<String> {
    let draft = match joined {
        None => (Draft::new(root, doing.clone()), Fate::New),
        Some(id) => (service.drafts.named(id)?, Fate::Kept),
    };
    let (id, of) = (&draft.0.id, &draft.0.root);
    if of != root {
        let of = of.display();
        return refused(format!("Draft {id} is of another project, {of}"));
    }
    on_draft(service, call, draft, |asking| {
        if joined.is_some() {
            asking.take_disk_changes()?;
        }
        let before = asking.draft().clone();
        let changed = asking.change_more(change);
        if !matches!(changed, Ok(true)) {
            // With what the tool has told about its change
            *asking.draft() = before;
        }
        let is_changed = changed?;
        let without_effect = nothing_to_do(&doing);
        if !is_changed && edits.is_empty() {
            return Ok(format!("{without_effect}. No file was changed."));
        }
        {
            let mut draft = asking.draft();
            if !is_changed {
                draft.note(without_effect);
                if joined.is_none() {
                    draft.doing = changing(root, &edits);
                }
            } else if joined.is_some() {
                draft.doing = format!("{}, {doing}", draft.doing);
                draft.is_told = false;
            }
        }
        asking.take_and_settle(Answers::new(), edits)
    })
}

/// What a draft does that has edits alone
fn changing(root: &Path, edits: &[Edit]) -> String {
    let mut names: Vec<String> = Vec::new();
    for Edit { file, .. } in edits {
        let name = name_from(root, &files::absolute(root.join(file)));
        if !names.contains(&name) {
            names.push(name);
        }
    }
    format!("change {}", listed(&names, FILES_NAMED, "more file(s)"))
}

/// Change code of the project at `root` in a draft. The compiler reads the project with
/// these edits before any file is written.
pub(super) fn propose_edits(
    (service, call): (&Service, &Call),
    root: &Path,
    edits: Vec<Edit>,
) -> Outcome<String> {
    let draft = (Draft::new(root, changing(root, &edits)), Fate::New);
    on_draft(service, call, draft, |asking| {
        asking.take_and_settle(Answers::new(), edits)
    })
}

/// Take what an agent says to a draft
pub(super) fn answer((service, call): (&Service, &Call), id: &str, said: Said) -> Outcome<String> {
    let draft = service.drafts.named(id)?;
    if said.cancel {
        service.drafts.forget(id);
        return Ok(format!("Cancelled: {}. No file was changed.", draft.doing));
    }
    on_draft(service, call, (draft, Fate::Kept), |asking| {
        asking.take_disk_changes()?;
        let wanted = match said.more.as_str() {
            "" => Vec::new(),
            more => from_ranges(more).ok_or_else(|| not_numbers(more))?,
        };
        let is_given = !said.answers.is_empty() || !said.edits.is_empty();
        let mut parts = Vec::new();
        if is_given || wanted.is_empty() {
            parts.push(asking.take_and_settle(said.answers, said.edits)?);
        }
        let questions = {
            let draft = asking.draft();
            // What was asked about can be settled by the answers beside it
            let wanted = wanted.iter().filter(|it| !is_given || draft.is_open(**it));
            let questions = wanted.map(|number| draft.question(*number).cloned());
            questions.collect::<Outcome<Vec<Question>>>()?
        };
        let Described { text, left, .. } = asking.describe(&questions, true)?;
        parts.push(text);
        if !left.is_empty() {
            let left = in_ranges(&left);
            parts.push(format!(
                "Too long to show at once, so ask for these again: {left}"
            ));
        }
        parts.retain(|part| !part.is_empty());
        Ok(parts.join("\n\n"))
    })
}

impl Asking<'_> {
    /// Run a refactoring on the draft, which may not take away code that a question is about.
    /// Tells whether it has changed anything.
    fn change_more(&self, change: impl FnOnce(&Work) -> Outcome<String>) -> Outcome<bool> {
        let (texts, open) = {
            let draft = self.draft();
            let texts = draft.texts();
            let texts = texts.map(|(path, text)| (path.clone(), Arc::clone(text)));
            let open = draft.open().map(|one| (one.number, one.places().len()));
            (texts.collect::<Vec<_>>(), open.collect::<Vec<_>>())
        };
        change(&self.work)?;
        let draft = self.draft();
        let known = texts.iter().map(|(path, text)| (path, text));
        if draft.texts().eq(known) && draft.open().count() == open.len() {
            return Ok(false);
        }
        let is_lost = |(number, places): &(usize, usize)| {
            let question = draft.question(*number).ok().filter(|one| one.is_open);
            question.is_none_or(|one| one.places().len() < *places)
        };
        let lost: Vec<usize> = open.into_iter().filter(is_lost).map(|(it, _)| it).collect();
        if !lost.is_empty() {
            return refused(format!(
                "This changes the code that question(s) {} of draft {} are about, so answer those first",
                in_ranges(&lost),
                draft.id
            ));
        }
        Ok(true)
    }

    /// Put the answers into the draft and go on with it, unless its changes were for files
    /// that are others by now
    fn take_and_settle(&self, answers: Answers, edits: Vec<Edit>) -> Outcome<String> {
        let refusals = self.take_answers(answers, edits)?;
        check_current(&self.draft().files())?;
        self.fate.set(Fate::Kept);
        self.settle(refusals)
    }

    /// Take what others wrote since into the files of the draft. Writing them as they were
    /// would undo it. Tells whether there is any.
    fn take_disk_changes(&self) -> Outcome<bool> {
        let files = self.draft().files();
        let now = in_parallel(&files, |NewText { path, before, .. }| {
            let now = std::fs::read_to_string(path).ok();
            let is_same = now.as_deref() == before.as_deref();
            (!is_same).then(|| now.map(Arc::<str>::from))
        });
        let changed = files.iter().zip(now);
        let changed = changed.filter_map(|(file, now)| Some((&file.path, now?)));
        let mut draft = self.draft();
        let (mut files, mut contested) = (Vec::new(), Vec::new());
        for (path, now) in changed {
            let name = name_from(&draft.root, path);
            match draft.rebase(path, now) {
                Some(names) => {
                    files.push((name, names.clone()));
                    self.overtaken.borrow_mut().insert(path.clone(), names);
                }
                None => contested.push(name),
            }
        }
        if !contested.is_empty() {
            let (id, contested) = (&draft.id, contested.join(", "));
            return refused(format!(
                "Nothing was written: {contested} changed on disk since draft {id} was made, in the lines that it changes too. \
                 Cancel it with elm_answer({{\"draft\": \"{id}\", \"cancel\": true}}) and make the change again."
            ));
        }
        let is_changed = !files.is_empty();
        if is_changed {
            draft.note(format!(
                "Changed on disk since the draft was made, which has those changes too: {}",
                in_files(files)
            ));
        }
        Ok(is_changed)
    }

    /// Go on with the draft as far as it goes without the agent: to its questions, or to the
    /// files
    fn settle(&self, refusals: Vec<String>) -> Outcome<String> {
        for builds in 1.. {
            let verdict = self.verdict(!refusals.is_empty())?;
            let is_done = refusals.is_empty() && self.draft().open().next().is_none();
            let verdict = match verdict {
                Some(verdict) if is_done && verdict.outside.is_empty() => verdict,
                verdict => {
                    let outside = verdict.map_or(Vec::new(), |verdict| verdict.outside);
                    return self.ask(refusals, outside);
                }
            };
            if let Some(written) = self.write(&verdict, builds)? {
                return Ok(written);
            }
            // There can be another module now that uses what the draft changes
            self.work.look_again(&self.project)?;
        }
        unreachable!("the last build ends in an answer")
    }

    /// The questions as text, with the code that they are about
    fn describe(&self, questions: &[Question], whole: bool) -> Outcome<Described> {
        let mut files = Files::new();
        for question in questions {
            if !files.contains_key(&question.path) {
                files.insert(question.path.clone(), self.file(&question.path)?);
            }
        }
        let asked: Vec<&Question> = questions.iter().collect();
        let described = describe_questions(&asked, &self.project.root, &files, whole);
        for number in &described.shown {
            self.draft().shows(*number);
        }
        Ok(described)
    }

    /// Tell what there is to answer
    fn ask(&self, refusals: Vec<String>, outside: Vec<String>) -> Outcome<String> {
        let (seen, fresh): (Vec<Question>, Vec<Question>) = {
            let draft = self.draft();
            draft
                .open()
                .cloned()
                .partition(|question| question.is_shown)
        };
        let count = seen.len() + fresh.len();
        let described = self.describe(&fresh, false)?;
        // Told once
        let subject = self.draft().subject.take();
        let about = match &subject {
            Some(subject) => self.about_subject(subject)?,
            None => Vec::new(),
        };

        let mut draft = self.draft();
        let id = draft.id.clone();
        let mut parts = vec![match (draft.is_told, count) {
            (true, 0) => format!("Draft {id}: no question is open. No file is changed yet."),
            (true, count) => format!("Draft {id}: {count} question(s) open. No file is changed yet."),
            (false, count) => format!(
                "Draft {id}: {}. No file is changed until its {count} question(s) are answered and the project compiles.",
                draft.doing
            ),
        }];
        parts.extend(about);
        parts.extend(draft.new_notes());
        if !refusals.is_empty() {
            let go_on = match count {
                0 => format!("\nGive these again, or go on without them: elm_answer({{\"draft\": \"{id}\"}})."),
                _ => String::new(),
            };
            parts.push(format!("Not taken:\n{}{go_on}", refusals.join("\n")));
        }
        if !outside.is_empty() {
            parts.push(format!(
                "The project does not compile with this change. Mend it with \"edits\", or cancel:\n{}",
                outside.join("\n\n")
            ));
        }
        parts.push(described.text.clone());
        if let Some(subject) = &subject {
            let is_shown = |uri: &lsp_types::Url, name: &str| {
                let path = uri.to_file_path();
                path.is_ok_and(|path| described.has(&path, name))
            };
            let companions = describe_companions(&draft.root, &subject.companions, is_shown);
            if !companions.is_empty() {
                let Subject {
                    type_name, variant, ..
                } = subject;
                parts.push(format!(
                    "Names that go with the other variants, though nothing links them to {type_name}. See which of them {variant} needs too:\n{companions}"
                ));
            }
        }
        if !described.left.is_empty() {
            let left = in_ranges(&described.left);
            parts.push(format!(
                "Too long to show at once, and shown when these are answered: {left}"
            ));
        }
        if !seen.is_empty() {
            let seen: Vec<usize> = seen.iter().map(|question| question.number).collect();
            parts.push(format!("Still open from before: {}", in_ranges(&seen)));
        }
        if !fresh.is_empty() {
            let fresh: Vec<&Question> = fresh.iter().collect();
            parts.push(how_to_answer(&id, &fresh, &described));
        }
        draft.is_told = true;
        parts.retain(|part| !part.is_empty());
        Ok(parts.join("\n\n"))
    }

    /// The code of a type that gets a variant, and whether every place is told of
    fn about_subject(&self, subject: &Subject) -> Outcome<Vec<String>> {
        let Subject {
            path, type_name, ..
        } = subject;
        let (file, uri) = (self.file(path)?, uri_of(path)?);
        let code = describe_type(&self.project.root, &uri, type_name, &file);
        let is_all = subject.is_all.then(|| {
            format!("Every place in the project that names a variant of {type_name} is asked about or named here, so there is none to search for.")
        });
        Ok(code.into_iter().chain(is_all).collect())
    }

    /// Write the files of the draft, which compiles. `None` where it has to be compiled again
    /// with what others wrote meanwhile. `builds` is how many times the call has had it
    /// compiled.
    fn write(&self, verdict: &Verdict, builds: usize) -> Outcome<Option<String>> {
        if self.draft().texts().next().is_none() {
            self.fate.set(Fate::Over);
            return Ok(Some(
                "It compiles as it is. No file was changed.".to_string(),
            ));
        }
        let files = self.files_to_write();
        let held = hold_for(&self.project, &files);
        let state = self.disk_state()?;
        // The project with what others wrote meanwhile is not the one that was compiled
        let is_past = state != verdict.state;
        if self.take_disk_changes()? || (is_past && builds < MOST_BUILDS) {
            return Ok(None);
        }
        let known = self.project.errors_in(&state).filter(|_| !is_past);
        // One that is still to come is not worth the wait
        let known = known.as_ref().and_then(Later::now).cloned();
        let paths = files
            .iter()
            .map(|file| (file.path.as_path(), file.before.is_none()));
        files::check_writable(paths)?;
        self.work.put_on_disk(&files, &held)?;
        drop(held);
        self.fate.set(Fate::Over);
        let files = texts_of(files);
        self.project.take_in(&files, false);
        self.keep_errors(known, verdict)?;

        let names = files
            .iter()
            .map(|(path, _)| name_from(&self.project.root, path));
        let mut names: Vec<String> = names.collect();
        names.sort();
        let written = format!(
            "Written: {}, in {} file(s): {}.",
            self.draft().doing,
            names.len(),
            listed(&names, NAMES, "more")
        );
        let result = match is_past {
            true => format!(
                "It compiled, but other files of the project changed during each of {builds} builds. Compile it again once they rest."
            ),
            false => self.describe_verdict(verdict),
        };
        let parts = [written, result]
            .into_iter()
            .chain(self.draft().new_notes());
        Ok(Some(parts.collect::<Vec<_>>().join("\n")))
    }

    /// The files that the draft changes as they are written: the code of the agent in the
    /// layout of elm-format, and each with its head in order
    fn files_to_write(&self) -> Vec<NewText> {
        let (mut files, by_hand, read) = {
            let draft = self.draft();
            (
                draft.files(),
                draft.by_hand.clone(),
                Arc::clone(&draft.read),
            )
        };
        files.retain(NewText::is_change);
        let Project { programs, root, .. } = &*self.project;
        let formatted = in_parallel(&files, |NewText { path, before, text }| {
            let (text, note) = match by_hand.contains(path) {
                true => {
                    let name = name_from(root, path);
                    formatted_as_before(programs, &read, before.as_ref(), text, &name)
                }
                false => (Arc::clone(text), None),
            };
            (head_in_order(before.as_deref(), &text), note)
        });
        for (file, (text, note)) in files.iter_mut().zip(formatted) {
            file.text = text.into();
            if let Some(note) = note {
                self.draft().note(note);
            }
        }
        files
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_draft_waits_until_it_is_forgotten_or_there_are_too_many() {
        let drafts = Drafts::default();
        let draft = |name: &str| {
            let mut draft = Draft::new(Path::new("/p"), format!("change {name}"));
            draft.id = name.to_string();
            draft
        };
        drafts.keep(draft("a"));
        drafts.keep(draft("b"));
        assert_eq!(drafts.root_of("a"), Some(PathBuf::from("/p")));
        drafts.forget("a");
        assert_eq!(drafts.root_of("a"), None);
        assert!(drafts.named("a").is_err());
        for number in 1..MOST_DRAFTS {
            drafts.keep(draft(&number.to_string()));
        }
        // One that is answered goes to the end
        drafts.keep(draft("b"));
        drafts.keep(draft("c"));
        assert!(drafts.named("1").is_err());
        assert_eq!(drafts.named("b").unwrap().doing, "change b");
    }
}
