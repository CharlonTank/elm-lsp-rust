//! What a running call does with its project. It reads the files as they are, on
//! disk or in the draft that it works on, and makes the changes of a refactoring
//! in them.

use lsp_types::{Position, TextEdit, Url};
use std::cell::{Cell, RefCell, RefMut};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::kept_types::warning_about;
use crate::asking::draft::{Draft, Todos};
use crate::failure::{refused, Outcome};
use crate::files;
use crate::parallel::in_parallel;
use crate::project::{uri_of, Project};
use crate::service::{Call, Service};
use crate::system::{hold, Held};
use crate::text::changes::{changes_of, with_edits};
use crate::text::head_form::head_in_order;
use crate::wording::name_from;
use crate::workspace::Changes;
use crate::writing::{write_all, NewText};

pub(crate) struct Work<'c> {
    pub service: &'c Service,
    pub call: &'c Call,
    /// The change that no file has yet, for a call that works on one
    draft: Option<&'c RefCell<Draft>>,
    /// The files whose texts the index has from the draft, each with the one on
    /// disk. `None` until the call has brought the index in step with that.
    shown: RefCell<Option<HashMap<PathBuf, Option<Arc<str>>>>>,
    /// Whether the call has made its edits, and every file has the text it had
    is_without_effect: Cell<bool>,
}

/// A file that a call starts from, in the project that it belongs to
pub(crate) struct Opened {
    pub project: Arc<Project>,
    pub uri: Url,
    pub path: PathBuf,
    pub text: Arc<str>,
}

/// A file that a change was made in
struct Changed {
    path: PathBuf,
    edits: usize,
    /// Those that the edits begin in, as they were before
    lines: BTreeSet<u32>,
}

/// What a change was made in
pub(crate) struct Applied {
    root: PathBuf,
    files: Vec<Changed>,
    /// What to know about values that Lamdera has stored, or nothing
    pub warning: String,
}

/// How many files an answer names, and of how many lines of each
const FILES_NAMED: usize = 10;
const LINES_NAMED: usize = 8;

impl Applied {
    pub(crate) fn count(&self) -> usize {
        self.files.len()
    }

    pub(crate) fn edits(&self) -> usize {
        self.files.iter().map(|file| file.edits).sum()
    }

    /// The files by their paths, each with its number of edits
    pub(crate) fn paths(&self) -> impl Iterator<Item = (&Path, usize)> {
        let files = self.files.iter();
        files.map(|file| (file.path.as_path(), file.edits))
    }

    fn named(&self, describe: impl Fn(&Changed) -> String) -> String {
        let shown = self.files.iter().take(FILES_NAMED);
        let mut lines: Vec<String> = shown
            .map(|file| format!("  {}:{}", name_from(&self.root, &file.path), describe(file)))
            .collect();
        if self.files.len() > lines.len() {
            let others = self.files.len() - lines.len();
            lines.push(format!("  ... and {others} more file(s)"));
        }
        lines.join("\n")
    }

    /// The files with the number of edits in each
    pub(crate) fn summary(&self) -> String {
        self.named(|file| format!(" {} edits", file.edits))
    }

    /// The files with the lines that were edited
    pub(crate) fn lines(&self) -> String {
        self.named(|file| {
            let lines = file.lines.iter().take(LINES_NAMED);
            let lines: Vec<String> = lines.map(|line| (line + 1).to_string()).collect();
            let is_all = file.lines.len() <= LINES_NAMED;
            lines.join(",") + if is_all { "" } else { ",..." }
        })
    }
}

/// The edits of each file. Two that spell the same path are one, and an edit that is
/// listed twice is made once.
fn by_path(changes: &Changes) -> BTreeMap<PathBuf, Vec<TextEdit>> {
    let mut files: BTreeMap<PathBuf, Vec<TextEdit>> = BTreeMap::new();
    let mut uris: Vec<&Url> = changes.keys().collect();
    uris.sort();
    for uri in uris {
        let Ok(path) = uri.to_file_path() else {
            continue;
        };
        let known = files.entry(path).or_default();
        let mut seen: BTreeSet<_> = known.iter().map(key_of).collect();
        let edits = changes[uri].iter();
        let fresh: Vec<TextEdit> = edits
            .filter(|edit| seen.insert(key_of(edit)))
            .cloned()
            .collect();
        known.extend(fresh);
    }
    files
}

fn key_of(edit: &TextEdit) -> (Position, Position, String) {
    (edit.range.start, edit.range.end, edit.new_text.clone())
}

impl<'c> Work<'c> {
    pub(crate) fn new(service: &'c Service, call: &'c Call) -> Self {
        Self {
            service,
            call,
            draft: None,
            shown: RefCell::default(),
            is_without_effect: Cell::default(),
        }
    }

    /// Work on a draft: read the texts that it has, and make every change in it
    pub(crate) fn on(service: &'c Service, call: &'c Call, draft: &'c RefCell<Draft>) -> Self {
        Self {
            draft: Some(draft),
            ..Self::new(service, call)
        }
    }

    pub(crate) fn draft(&self) -> Option<RefMut<'_, Draft>> {
        self.draft.map(RefCell::borrow_mut)
    }

    pub(crate) fn is_in_draft(&self) -> bool {
        self.draft.is_some()
    }

    pub(crate) fn is_without_effect(&self) -> bool {
        self.is_without_effect.get()
    }

    /// The project at `root` with an index that is in step with its files on disk
    /// right now, and with the draft
    pub(crate) fn project(&self, root: &Path) -> Outcome<Arc<Project>> {
        let project = self.service.project(root);
        self.bring_in_step(&project)?;
        Ok(project)
    }

    /// Have the index compared with the disk once more, as the first look of a call does. It
    /// gets the texts of the draft again on top of what the files have.
    pub(crate) fn look_again(&self, project: &Arc<Project>) -> Outcome<()> {
        self.shown.take();
        self.bring_in_step(project)
    }

    /// Give the index what others wrote since the last call, and what the draft has
    /// by now
    pub(crate) fn bring_in_step(&self, project: &Arc<Project>) -> Outcome<()> {
        let mut shown = self.shown.borrow_mut();
        let Some(draft) = self.draft() else {
            if shown.is_none() {
                project.sync(self.service.options.ends_with_the_call)?;
                *shown = Some(HashMap::new());
            }
            return Ok(());
        };
        if shown.is_none() {
            project.sync(self.service.options.ends_with_the_call)?;
        }
        let shown = shown.get_or_insert_with(HashMap::new);
        // A file that the draft has let go of has its text from the disk again
        let gone = shown
            .iter()
            .filter(|(path, _)| draft.text_of(path).is_none());
        let gone = gone.map(|(path, base)| (path.clone(), base.clone().unwrap_or_default()));
        let texts = draft.texts();
        let texts = texts.map(|(path, text)| (path.clone(), Arc::clone(text)));
        let back = shown.keys().filter_map(|path| {
            let text = draft.text_of(path)?;
            Some((path.clone(), Arc::clone(text)))
        });
        let texts: BTreeMap<PathBuf, Arc<str>> = gone.chain(texts).chain(back).collect();
        let is_news = |(path, text): &(PathBuf, Arc<str>)| -> bool {
            let uri = uri_of(path);
            let known = uri.and_then(|uri| project.index(|index| index.source_arc(uri.as_str())));
            known.map_or(true, |known| known.as_ref() != Some(text))
        };
        let news: Vec<(PathBuf, Arc<str>)> = texts.into_iter().filter(is_news).collect();
        project.take_in(&news, true);
        for (path, _) in news {
            let base = draft.base_of(&path).cloned();
            shown.entry(path).or_insert(base);
        }
        Ok(())
    }

    /// The file at a path that a call names, whose text the index has. A file that
    /// waits for its module name is none to start from.
    pub(crate) fn open(&self, given: &str) -> Outcome<Opened> {
        let (path, root) = files::located(given)?;
        let project = self.project(&root)?;
        let own = project.index(|index| index.module_path(&path))?;
        let file = self.opened(project, own.unwrap_or(path))?;
        file.project.check_known(&file.uri)?;
        Ok(file)
    }

    /// The same for the very file at that path, also for one that waits, which a call can
    /// give a name of its own
    pub(crate) fn open_any(&self, given: &str) -> Outcome<Opened> {
        let (path, root) = files::located(given)?;
        self.opened(self.project(&root)?, path)
    }

    fn opened(&self, project: Arc<Project>, path: PathBuf) -> Outcome<Opened> {
        let drafted = self.draft().and_then(|draft| draft.text_of(&path).cloned());
        let (uri, text) = match drafted {
            Some(text) => (uri_of(&path)?, text),
            None => {
                let open = project.open(&path)?;
                (open.uri, open.text)
            }
        };
        Ok(Opened {
            project,
            uri,
            path,
            text,
        })
    }

    /// The text of a file that a change is about to be made in. The draft answers
    /// for the file from then on, for a call that works on one.
    pub(crate) fn text_of(&self, project: &Project, path: &Path) -> Outcome<Arc<str>> {
        let text = self.read(project, path)?;
        if let Some(mut draft) = self.draft() {
            if draft.text_of(path).is_none() {
                draft.start_from(path, Some(Arc::clone(&text)));
            }
        }
        Ok(text)
    }

    /// The text of a file for this call, which the draft can have changed
    pub(crate) fn read(&self, project: &Project, path: &Path) -> Outcome<Arc<str>> {
        let drafted = self.draft().and_then(|draft| draft.text_of(path).cloned());
        if let Some(text) = drafted {
            return Ok(text);
        }
        // What is computed from the index is for the texts that it has
        let uri = uri_of(path)?;
        let known = project.index(|index| index.source_arc(uri.as_str()));
        if let Some(text) = known.ok().flatten() {
            return Ok(text);
        }
        let text = std::fs::read_to_string(path);
        let text = text.map_err(|error| {
            let path = path.display();
            format!("Cannot read {path}, so no file was changed. {error}")
        })?;
        Ok(Arc::from(text))
    }

    /// Make the edits of a refactoring in the files of a project
    pub(crate) fn apply(&self, project: &Arc<Project>, changes: &Changes) -> Outcome<Applied> {
        self.apply_with(project, changes, false)
    }

    fn apply_with(
        &self,
        project: &Arc<Project>,
        changes: &Changes,
        is_read_after: bool,
    ) -> Outcome<Applied> {
        let warning = self.warning_about(project, changes)?;
        let edits = by_path(changes);
        // A change that names a file outside of the project is not one to make in
        // part. Leaving that file as it is would break the build as surely as a file
        // that cannot be written.
        let directories = files::directories_of(&project.root);
        let is_inside = |path: &Path| directories.iter().any(|one| path.starts_with(one));
        let strangers: Vec<&PathBuf> = edits.keys().filter(|path| !is_inside(path)).collect();
        if let [stranger, others @ ..] = strangers.as_slice() {
            let others = match others.len() {
                0 => String::new(),
                more => format!(" and {more} more"),
            };
            return refused(format!(
                "The change reaches {}{others}, outside the project and the source directories of its elm.json, so no file was changed.",
                stranger.display()
            ));
        }

        let mut files = Vec::new();
        for (path, edits) in &edits {
            files.push((path, self.text_of(project, path)?, edits));
        }
        if let Some(mut draft) = self.draft() {
            let paths = edits.keys().map(PathBuf::as_path);
            files::check_writable(paths.map(|path| (path, draft.is_new(path))))?;
            for (path, text, edits) in files {
                // Its files get their heads in order once they are written
                draft.change(path, changes_of(&text, edits), Todos::Ask);
            }
        } else {
            let edited = in_parallel(&files, |(path, text, edits)| NewText {
                path: path.to_path_buf(),
                before: Some(Arc::clone(text)),
                text: head_in_order(Some(text), &with_edits(text, edits)).into(),
            });
            let changed: Vec<NewText> = edited.into_iter().filter(NewText::is_change).collect();
            self.is_without_effect.set(changed.is_empty());
            self.write(project, changed, is_read_after)?;
        }
        let changed = |(path, edits): (PathBuf, Vec<TextEdit>)| Changed {
            path,
            edits: edits.len(),
            lines: edits.iter().map(|edit| edit.range.start.line).collect(),
        };
        Ok(Applied {
            root: project.root.clone(),
            files: edits.into_iter().map(changed).collect(),
            warning,
        })
    }

    /// What the agent has to know about edits that affect the values which Lamdera
    /// has stored. A refusal where the project takes no such change.
    pub(crate) fn warning_about(&self, project: &Project, changes: &Changes) -> Outcome<String> {
        let kept = project.index(|index| index.kept_types_changed(changes))?;
        let kept = kept.map_err(|error| format!("No file was changed. {error}"))?;
        let warning = warning_about(&kept, self.service, &project.root)?;
        if let Some(mut draft) = self.draft().filter(|_| !warning.is_empty()) {
            draft.note(warning.trim());
        }
        Ok(warning)
    }

    /// The same with what is left of a `name` in the project then, as a line of the
    /// answer
    pub(crate) fn apply_and_count(
        &self,
        project: &Arc<Project>,
        changes: &Changes,
        name: &str,
    ) -> Outcome<(Applied, String)> {
        let applied = self.apply_with(project, changes, true)?;
        // In a draft, the index has the texts from before the change
        if self.is_in_draft() {
            return Ok((applied, String::new()));
        }
        let left = project.index(|index| index.leftovers(name))?;
        let kinds = [
            (left.code_count, "unrelated symbol(s) in other scopes"),
            (left.comment_count, "comment(s)"),
            (left.string_count, "string literal(s)"),
        ];
        let kinds = kinds.iter().filter(|(count, _)| *count > 0);
        let kinds = kinds.map(|(count, kind)| format!("{count} {kind} (intentionally kept)"));
        let kinds: Vec<String> = kinds.collect();
        let left = match kinds.is_empty() {
            true => format!("\nRemaining \"{name}\" in Elm files: 0."),
            false => format!("\nUntouched \"{name}\" in Elm files: {}.", kinds.join("; ")),
        };
        Ok((applied, left))
    }

    /// Write the files of a change, or have the draft take them. What cannot be written is
    /// found before the first file is, because a call that stops after that leaves a project
    /// that does not compile.
    pub(crate) fn write(
        &self,
        project: &Arc<Project>,
        files: Vec<NewText>,
        is_read_after: bool,
    ) -> Outcome<()> {
        {
            let draft = self.draft();
            let is_new = |NewText { path, before, .. }: &NewText| {
                before.is_none() || draft.as_ref().is_some_and(|draft| draft.is_new(path))
            };
            let paths = files.iter().map(|file| (file.path.as_path(), is_new(file)));
            files::check_writable(paths)?;
        }
        if self.is_in_draft() {
            for NewText { path, before, text } in &files {
                // The draft knows what a file has before it takes the new text
                if before.is_some() {
                    self.text_of(project, path)?;
                }
                if let Some(mut draft) = self.draft() {
                    draft.hold(path, text);
                }
            }
            return Ok(());
        }
        self.put_on_disk(&files, &hold_for(project, &files))?;
        if is_read_after || !self.service.options.ends_with_the_call {
            project.take_in(&texts_of(files), false);
        }
        Ok(())
    }

    /// Write files that can be written, for a call that holds their directories
    pub(crate) fn put_on_disk(&self, files: &[NewText], _: &Held) -> Outcome<()> {
        let _change = self.service.changes.begin();
        // The last moment to give up: once the first file is written, the others follow
        write_all(files, || self.call.check())
    }
}

/// Have the directories of some files to oneself, and the root of the project, which another
/// server holds while it reads what has changed
pub(crate) fn hold_for(project: &Project, files: &[NewText]) -> Held {
    let directories = files.iter().filter_map(|file| file.path.parent());
    hold(directories.chain([project.root.as_path()]), true)
}

/// The files of a change with their new texts
pub(crate) fn texts_of(files: Vec<NewText>) -> Vec<(PathBuf, Arc<str>)> {
    let texts = files.into_iter().map(|file| (file.path, file.text));
    texts.collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::failure::Failure;
    use crate::service::Options;
    use crate::test_support::{real_place, write};
    use lsp_types::Range;
    use std::fs;
    use tempfile::TempDir;

    const TEXT: &str = "module A exposing (..)\n\n\na =\n    1\n";

    fn project(files: &[(&str, &str)]) -> (TempDir, PathBuf) {
        let directory = TempDir::new().unwrap();
        let root = real_place(directory.path());
        let elm_json = r#"{ "type": "application", "source-directories": ["src"], "dependencies": { "direct": {}, "indirect": {} } }"#;
        write(&root.join("elm.json"), elm_json);
        for (name, text) in files {
            write(&root.join(name), text);
        }
        (directory, root)
    }

    fn at(line: u32, start: u32, end: u32) -> Range {
        Range::new(Position::new(line, start), Position::new(line, end))
    }

    fn edit(path: &Path, range: Range, new_text: &str) -> (Url, Vec<TextEdit>) {
        let edit = TextEdit::new(range, new_text.to_string());
        (uri_of(path).unwrap(), vec![edit.clone(), edit])
    }

    #[test]
    fn a_change_is_written_once_and_the_index_has_it() {
        let (_keep, root) = project(&[("src/A.elm", TEXT)]);
        let (service, call) = (Service::new(Options::default()), Call::default());
        let work = Work::new(&service, &call);
        let path = root.join("src/A.elm");
        let opened = work.open(path.to_str().unwrap()).unwrap();
        assert_eq!(&*opened.text, TEXT);
        let changes = Changes::from([edit(&path, at(4, 4, 5), "2")]);
        let (applied, left) = work
            .apply_and_count(&opened.project, &changes, "a")
            .unwrap();
        assert_eq!((applied.count(), applied.edits()), (1, 1));
        assert_eq!(applied.summary(), "  src/A.elm: 1 edits");
        assert_eq!(applied.lines(), "  src/A.elm:5");
        assert_eq!(applied.warning, "");
        assert_eq!(
            left,
            "\nUntouched \"a\" in Elm files: 1 unrelated symbol(s) in other scopes (intentionally kept)."
        );
        let text = TEXT.replace('1', "2");
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        assert_eq!(&*opened.project.open(&path).unwrap().text, text);
    }

    #[test]
    fn nothing_is_written_where_a_part_of_it_cannot_be() {
        let (_keep, root) = project(&[("src/A.elm", TEXT)]);
        let (_other, elsewhere) = project(&[("src/B.elm", TEXT)]);
        let (service, call) = (Service::new(Options::default()), Call::default());
        let work = Work::new(&service, &call);
        let path = root.join("src/A.elm");
        let project = work.open(path.to_str().unwrap()).unwrap().project;
        let own = || edit(&path, at(4, 4, 5), "2");
        let said = |changes: Changes| {
            let said = work.apply(&project, &changes).err().unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), TEXT);
            said
        };

        let stranger = edit(&elsewhere.join("src/B.elm"), at(4, 4, 5), "2");
        let told = said(Changes::from([own(), stranger])).to_string();
        assert!(told.contains("outside the project and the source directories"));
        let missing = edit(&root.join("src/C.elm"), at(4, 4, 5), "2");
        let told = said(Changes::from([own(), missing])).to_string();
        assert!(told.contains("so no file was changed"), "{told}");

        // Somebody else writes the file, and then the call is given up
        let theirs = TEXT.replace('1', "10");
        fs::write(&path, &theirs).unwrap();
        let told = work.apply(&project, &Changes::from([own()])).err().unwrap();
        assert!(matches!(told, Failure::FilesChanged(_)), "{told}");
        assert_eq!(fs::read_to_string(&path).unwrap(), theirs);
        let work = Work::new(&service, &call);
        work.project(&root).unwrap();
        call.cancel();
        let told = work.apply(&project, &Changes::from([own()])).err().unwrap();
        assert!(told.to_string().contains("cancelled"), "{told}");
        assert_eq!(fs::read_to_string(&path).unwrap(), theirs);
    }

    #[test]
    fn a_call_on_a_draft_changes_no_file_and_reads_what_the_draft_has() {
        let (_keep, root) = project(&[("src/A.elm", TEXT)]);
        let (service, call) = (Service::new(Options::default()), Call::default());
        let draft = RefCell::new(Draft::new(&root, "change a".to_string()));
        let work = Work::on(&service, &call, &draft);
        let path = root.join("src/A.elm");
        let project = work.open(path.to_str().unwrap()).unwrap().project;
        let changes = Changes::from([edit(&path, at(4, 4, 5), "Debug.todo \"a\"")]);
        work.apply(&project, &changes).unwrap();
        let made: Arc<str> = Arc::from("module B exposing (..)\n\n\nb =\n    2\n");
        let new = root.join("src/New/B.elm");
        let file = NewText {
            path: new.clone(),
            before: None,
            text: Arc::clone(&made),
        };
        work.write(&project, vec![file], false).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), TEXT);
        assert!(!new.exists());

        let opened = work.open(path.to_str().unwrap()).unwrap();
        assert!(opened.text.ends_with("a =\n    Debug.todo \"?1\"\n"));
        let uri = uri_of(&new).unwrap();
        let known = project.index(|index| index.source_arc(uri.as_str()));
        assert_eq!(known, Ok(Some(made)));
        assert!(draft.borrow().is_open(1) && draft.borrow().is_new(&new));

        // The next call without the draft finds the project as it is on disk
        let work = Work::new(&service, &call);
        assert_eq!(&*work.open(path.to_str().unwrap()).unwrap().text, TEXT);
    }
}
