//! An Elm project that calls are for, with an index that is in step with its
//! files on disk.

use lsp_types::Url;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Arc, Mutex, RwLock, RwLockWriteGuard};
use std::thread;
use std::time::{Duration, Instant};

use crate::diagnostics::{get_diagnostics, CompileReport, NoVerdict};
use crate::draft::{self, Draft, DraftProblem, Errors};
use crate::failure::{refused, Outcome};
use crate::files;
use crate::later::Later;
use crate::parallel::{in_parallel, locked, STACK_SIZE};
use crate::programs::Programs;
use crate::system::hold;
use crate::workspace::{unreadable_elm_json, Workspace, FILES_PER_GROUP};

/// How long a call waits for the index. The first one of a large project takes
/// seconds to build, and minutes on a busy machine. It goes on without the call,
/// and the next one finds it done, or waits for it.
const PATIENCE_WITH_READING: Duration = Duration::from_secs(30);

pub(crate) struct Project {
    pub root: PathBuf,
    pub programs: Programs,
    /// `None` until a call needs it, and while elm.json cannot be read
    index: RwLock<Option<Workspace>>,
    /// The files beyond the source directories that the last index held, kept
    /// while there is none, for the next one to take over
    beyond_the_walk: Mutex<Vec<PathBuf>>,
    /// Held while the index is brought in step with the disk
    reading: Mutex<()>,
    /// Held while the compiler runs. Two at once would clash in the project's elm-stuff.
    building: Mutex<()>,
    /// All its errors, with what stands for the files that have them
    errors: Mutex<Option<(String, Later<Errors>)>>,
    last_use: Mutex<Instant>,
}

/// A file that a call starts from, with its text
#[derive(Debug, Clone)]
pub(crate) struct OpenFile {
    pub uri: Url,
    pub text: Arc<str>,
}

pub(crate) fn uri_of(path: &Path) -> Outcome<Url> {
    let uri = Url::from_file_path(path);
    uri.map_err(|()| format!("{} is no path of a file", path.display()).into())
}

impl Project {
    pub(crate) fn new(root: &Path, programs: Programs) -> Self {
        Self {
            root: root.to_path_buf(),
            programs,
            index: RwLock::new(None),
            beyond_the_walk: Mutex::default(),
            reading: Mutex::default(),
            building: Mutex::default(),
            errors: Mutex::default(),
            last_use: Mutex::new(Instant::now()),
        }
    }

    /// Note that a call works on the project now
    pub(crate) fn is_used(&self) {
        *locked(&self.last_use) = Instant::now();
    }

    /// Let the index go where no call has needed it for some time. The next call
    /// builds it anew. Tells whether there was one.
    pub(crate) fn forget_after(&self, idle: Duration) -> bool {
        if locked(&self.last_use).elapsed() < idle {
            return false;
        }
        locked(&self.beyond_the_walk).clear();
        self.index_to_change().take().is_some()
    }

    /// Run on the index, which `sync` has built
    pub(crate) fn index<T>(&self, run: impl FnOnce(&Workspace) -> T) -> Outcome<T> {
        let index = self.index.read();
        match index.as_ref().ok().and_then(|index| index.as_ref()) {
            Some(index) => Ok(run(index)),
            None => refused("The index of the project is gone. Repeat the call to build it again."),
        }
    }

    /// A change that stopped with a panic can have left half of an index
    fn index_to_change(&self) -> RwLockWriteGuard<'_, Option<Workspace>> {
        self.index.write().unwrap_or_else(|error| {
            let mut index = error.into_inner();
            *index = None;
            self.index.clear_poison();
            index
        })
    }

    pub(crate) fn change_index<T>(&self, change: impl FnOnce(&mut Workspace) -> T) -> Option<T> {
        self.index_to_change().as_mut().map(change)
    }

    /// Compare the index with the project's files and read the ones that changed,
    /// or all of them where there is no index yet. An agent edits, creates and
    /// deletes files with its own tools between calls, and a refactoring that is
    /// computed from the old text would put its edits in the wrong places. The
    /// program can stay after the call or end with it.
    pub(crate) fn sync(self: &Arc<Self>, ends_with_the_call: bool) -> Outcome<()> {
        let (send, receive) = channel();
        let is_given_up = Arc::new(AtomicBool::new(false));
        let (project, is_past) = (Arc::clone(self), Arc::clone(&is_given_up));
        let read = move || send.send(project.read_changes(&is_past));
        let started = thread::Builder::new().stack_size(STACK_SIZE).spawn(read);
        started.map_err(|error| format!("Could not read the project: {error}"))?;
        match receive.recv_timeout(PATIENCE_WITH_READING) {
            Ok(read) => Ok(read?),
            Err(RecvTimeoutError::Timeout) => {
                is_given_up.store(true, Ordering::Relaxed);
                let next = match ends_with_the_call {
                    true => "It stopped with this command. Run the command again when the machine is less busy",
                    false => "The server goes on reading it. Make the same call again: it waits for that work instead of starting over",
                };
                refused(format!(
                    "The project could not be read within {} seconds, so nothing was done. {next}",
                    PATIENCE_WITH_READING.as_secs()
                ))
            }
            Err(RecvTimeoutError::Disconnected) => refused("The project could not be read. This is a fault of the server, which says more in its log"),
        }
    }

    fn read_changes(&self, is_given_up: &AtomicBool) -> Result<(), String> {
        let _alone = locked(&self.reading);
        // One that has not begun yet would change the index under the call that has it by then
        if is_given_up.load(Ordering::Relaxed) {
            return Ok(());
        }
        // There is no index while elm.json cannot be read, and the one there is was
        // built from elm.json as it read at the time
        let is_current = self
            .index(|index| !index.elm_json_changed())
            .unwrap_or(false);
        // Calls that need no newer index go on while this one is built
        let rebuilt = (!is_current).then(|| {
            let mut fresh = Workspace::new(self.root.clone());
            fresh.programs = self.programs.clone();
            let read = fresh.initialize();
            (fresh, read)
        });

        let mut index = self.index_to_change();
        if let Some((mut fresh, read)) = rebuilt {
            // A test or another file beyond the source directories, which a call was
            // for, stays in the index. With no index to ask, as after an elm.json that
            // could not be read, the list that was kept from the last one stands in.
            let mut kept = locked(&self.beyond_the_walk);
            if let Some(index) = index.as_mut() {
                *kept = index.files_beyond_the_walk();
            }
            if let Err(error) = read {
                // An index of another elm.json would answer for a project that no longer is
                *index = None;
                return Err(unreadable_elm_json(&self.root, error));
            }
            fresh.adopt(&kept);
            kept.clear();
            *index = Some(fresh);
        }
        let Some(index) = index.as_mut() else {
            return Ok(());
        };
        // No half of what another server writes
        let _held = hold([self.root.as_path()], false);
        // A new index is compared as well: it takes seconds to build on a large
        // project, and a file can change or go after it was listed or read
        let changes = index.take_disk_changes();
        // Deletions first, so that a file which is gone has given up its module name
        // before the files that changed are read
        for path in &changes.deleted {
            if let Ok(uri) = Url::from_file_path(path) {
                index.remove_file(&uri);
            }
        }
        read_files(index, &changes.changed);
        // A file the index could not read is a file a refactoring would pass over
        index.unreadable_files().map_or(Ok(()), Err)
    }

    /// A file that a call starts from. One beyond the source directories, such as
    /// an Evergreen snapshot, is in the index from then on.
    pub(crate) fn open(&self, path: &Path) -> Outcome<OpenFile> {
        let uri = uri_of(path)?;
        let known = self.index(|index| index.source_arc(uri.as_str()))?;
        let text = match known {
            Some(text) => text,
            None => {
                let text = std::fs::read_to_string(path);
                let text =
                    text.map_err(|error| format!("Cannot read {}: {error}", path.display()))?;
                let text: Arc<str> = Arc::from(text);
                self.take_in(&[(path.to_path_buf(), Arc::clone(&text))], false);
                text
            }
        };
        Ok(OpenFile { uri, text })
    }

    /// The path of a file that a call names to change it. A module has the one of the index,
    /// and any other file has to lie in the project.
    pub(crate) fn place_of(&self, path: PathBuf) -> Outcome<PathBuf> {
        match self.index(|index| index.module_path(&path))? {
            Some(own) => Ok(own),
            None => files::check_in_project(&path, &self.root).map(|()| path),
        }
    }

    /// Refuse to work with a file that waits for its module name, such as a copy of
    /// another one. The index has nothing of it.
    pub(crate) fn check_known(&self, uri: &Url) -> Outcome<()> {
        match self.index(|index| index.why_it_waits(uri))? {
            Some(reason) => refused(reason),
            None => Ok(()),
        }
    }

    /// Give the index the new texts of files. It is back at those on disk after
    /// the next `sync` where they are `unwritten`.
    pub(crate) fn take_in(&self, files: &[(PathBuf, Arc<str>)], unwritten: bool) {
        let mut index = self.index_to_change();
        let Some(index) = index.as_mut() else {
            return;
        };
        for group in files.chunks(FILES_PER_GROUP) {
            let known = &*index;
            let news = in_parallel(group, |(path, text)| {
                let uri = Url::from_file_path(path).ok()?;
                let is_known = known.source_of(uri.as_str()) == Some(&**text);
                let read = || Workspace::scan_or_parse_file(&known.parser, text);
                (!is_known).then(|| (uri, read()))
            });
            for ((path, text), news) in group.iter().zip(news) {
                if let Some((uri, parsed)) = news {
                    index.update_parsed_file(&uri, Arc::clone(text), parsed);
                }
                if unwritten {
                    index.mark_unwritten(path);
                }
            }
        }
    }

    /// Compile a file, and the modules that it imports
    pub(crate) fn diagnostics(&self, uri: &Url) -> Result<CompileReport, NoVerdict> {
        let _alone = locked(&self.building);
        get_diagnostics(&self.root, &self.programs, uri)
    }

    /// The errors that the project has with its files in a state, if somebody looks or has
    /// looked for them
    pub(crate) fn errors_in(&self, state: &str) -> Option<Later<Errors>> {
        let errors = locked(&self.errors);
        let known = errors.as_ref().filter(|(known, _)| known == state);
        known.map(|(_, errors)| errors.clone())
    }

    pub(crate) fn has_errors(&self, state: String, errors: Later<Errors>) {
        *locked(&self.errors) = Some((state, errors));
    }

    /// Compile the project with a draft in it
    pub(crate) fn check(&self, draft: &Draft) -> Result<Vec<DraftProblem>, NoVerdict> {
        let _alone = locked(&self.building);
        draft::check(draft)
    }
}

/// Read files into the index: a group at a time on several threads, and then one
/// by one in their order. One whose text the index has already, as after a change
/// that this program wrote, is read for that alone.
fn read_files(index: &mut Workspace, paths: &[PathBuf]) {
    for group in paths.chunks(FILES_PER_GROUP) {
        let known = &*index;
        let read = in_parallel(group, |path| {
            let text = std::fs::read_to_string(path)?;
            let Ok(uri) = Url::from_file_path(path) else {
                return Ok(None);
            };
            if known.source_of(uri.as_str()) == Some(&text) {
                return Ok(None);
            }
            let parsed = Workspace::scan_or_parse_file(&known.parser, &text);
            Ok::<_, std::io::Error>(Some((uri, Arc::from(text), parsed)))
        });
        for (path, read) in group.iter().zip(read) {
            match read {
                Ok(news) => {
                    if let Some((uri, text, parsed)) = news {
                        index.update_parsed_file(&uri, text, parsed);
                    }
                    index.mark_read(path);
                }
                Err(error) => index.mark_unreadable(path, error.to_string()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn project(files: &[(&str, &str)]) -> (TempDir, Arc<Project>) {
        let directory = TempDir::new().unwrap();
        for (name, text) in files {
            crate::test_support::write(&directory.path().join(name), text);
        }
        let project = Project::new(directory.path(), Programs::default());
        (directory, Arc::new(project))
    }

    const ELM_JSON: (&str, &str) = ("elm.json", r#"{ "source-directories": ["src"] }"#);

    fn text_of(project: &Project, name: &str) -> Option<String> {
        let uri = uri_of(&project.root.join(name)).unwrap();
        let text = project.index(|index| index.source_of(uri.as_str()).map(str::to_string));
        text.unwrap()
    }

    #[test]
    fn the_index_follows_the_files_on_disk() {
        let (at, project) = project(&[ELM_JSON, ("src/A.elm", "module A exposing (..)\n")]);
        assert!(project.index(|_| ()).is_err());
        project.sync(false).unwrap();
        assert_eq!(
            text_of(&project, "src/A.elm").unwrap(),
            "module A exposing (..)\n"
        );

        fs::write(at.path().join("src/B.elm"), "module B exposing (..)\n").unwrap();
        fs::remove_file(at.path().join("src/A.elm")).unwrap();
        project.sync(false).unwrap();
        assert_eq!(text_of(&project, "src/A.elm"), None);
        assert!(text_of(&project, "src/B.elm").is_some());

        // A text that the disk does not have goes with the next comparison
        let draft = [(
            at.path().join("src/B.elm"),
            Arc::from("module B exposing (b)\n"),
        )];
        project.take_in(&draft, true);
        assert_eq!(
            text_of(&project, "src/B.elm").unwrap(),
            "module B exposing (b)\n"
        );
        project.sync(false).unwrap();
        assert_eq!(
            text_of(&project, "src/B.elm").unwrap(),
            "module B exposing (..)\n"
        );
    }

    #[test]
    fn an_elm_json_that_cannot_be_read_leaves_no_index_and_a_file_from_beyond_comes_back() {
        let (at, project) = project(&[
            ELM_JSON,
            ("src/A.elm", "module A exposing (..)\n"),
            ("script/Own.elm", "module Own exposing (..)\n"),
        ]);
        project.sync(false).unwrap();
        let beyond = at.path().join("script/Own.elm");
        assert_eq!(
            &*project.open(&beyond).unwrap().text,
            "module Own exposing (..)\n"
        );
        fs::write(at.path().join("elm.json"), "{").unwrap();
        let answer = project.sync(false).unwrap_err().to_string();
        assert!(
            answer.starts_with("Cannot read ") && answer.contains("elm.json: "),
            "{answer}"
        );
        assert!(project.index(|_| ()).is_err());
        fs::write(at.path().join("elm.json"), ELM_JSON.1).unwrap();
        project.sync(false).unwrap();
        assert!(text_of(&project, "script/Own.elm").is_some());
    }

    #[test]
    fn an_index_that_nobody_uses_goes() {
        let (_at, project) = project(&[ELM_JSON, ("src/A.elm", "module A exposing (..)\n")]);
        project.sync(false).unwrap();
        assert!(!project.forget_after(Duration::from_secs(60)));
        assert!(project.forget_after(Duration::ZERO));
        assert!(!project.forget_after(Duration::ZERO));
        project.sync(false).unwrap();
        assert!(text_of(&project, "src/A.elm").is_some());
    }
}
