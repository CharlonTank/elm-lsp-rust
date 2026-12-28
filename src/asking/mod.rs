//! Changes that are asked about and compiled before they are written.
//!
//! A refactoring runs on a draft instead of the files. What it cannot know becomes a
//! question to the agent: the code of a new case branch, whether a place that picks out
//! some variants is right about a new one, what to do about an error of the compiler. Once
//! no question is left and the project compiles, all the files are written together. Until
//! then none of them has changed.

use std::cell::{Cell, RefCell, RefMut};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod answering;
mod describing;
pub(crate) mod draft;
pub(crate) mod drafts;
mod formatting;
mod marks;
mod numbers;
pub(crate) mod raising;
mod rules;
pub(crate) mod tools;
pub(crate) mod verdict;

use crate::failure::Outcome;
use crate::project::Project;
use crate::text::file::FileText;
use crate::tools::work::Work;
use draft::Draft;

/// What becomes of a draft once a call on it has ended
#[derive(Clone, Copy, PartialEq)]
enum Fate {
    /// Nobody knows of it yet
    New,
    /// It waits for the next answer
    Kept,
    /// It is written, or changes nothing
    Over,
}

/// A call that works on a draft. Its steps borrow the draft for a moment each.
struct Asking<'c> {
    work: Work<'c>,
    project: Arc<Project>,
    draft: &'c RefCell<Draft>,
    fate: Cell<Fate>,
    /// The declarations by their files that others have changed, as this call has found and
    /// the agent does not know yet
    overtaken: RefCell<HashMap<PathBuf, Vec<String>>>,
}

impl Asking<'_> {
    fn draft(&self) -> RefMut<'_, Draft> {
        self.draft.borrow_mut()
    }

    /// Have the index hold what the draft has by now
    fn bring_in_step(&self) -> Outcome<()> {
        self.work.bring_in_step(&self.project)
    }

    /// The text of a file that is about to change, which the draft answers for from then on
    fn text(&self, path: &Path) -> Outcome<Arc<str>> {
        self.work.text_of(&self.project, path)
    }

    /// The text of a file with its declarations
    fn file(&self, path: &Path) -> Outcome<Arc<FileText>> {
        let text = self.work.read(&self.project, path)?;
        Ok(self.draft().read.of(&text))
    }
}
