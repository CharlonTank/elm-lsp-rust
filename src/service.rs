//! What the calls of a program share: the projects with their indexes, the order
//! of the calls for each project, and the builds

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::asking::drafts::Drafts;
use crate::builds::Builds;
use crate::failure::{refused, Outcome};
use crate::parallel::{locked, Tally};
use crate::programs::Programs;
use crate::project::Project;
use crate::telling::told::Told;
use crate::turns::{Turn, Turns};

/// How whoever starts the program wants it
#[derive(Debug, Clone, Default)]
pub(crate) struct Options {
    /// Whether the compiler and elm-format may come from the project's node_modules
    pub project_tools: bool,
    /// The memory that has to be available for a build to start, in gigabytes
    pub build_memory: f64,
    /// What the paths of the projects start with where no change may need a
    /// migration of what Lamdera has stored
    pub no_migrations: Vec<String>,
    /// Whether the program ends with its first call, as the command line does
    pub ends_with_the_call: bool,
}

/// One call of a tool. The harness can give it up before it has ended, because
/// the user stopped the agent or because it has waited long enough. The agent
/// goes on without the call then, so that this must not change a file later.
#[derive(Default)]
pub(crate) struct Call {
    is_cancelled: AtomicBool,
    /// What its client has been told so far
    pub told: Arc<Mutex<Told>>,
}

impl Call {
    pub(crate) fn of(told: &Arc<Mutex<Told>>) -> Self {
        Self {
            told: Arc::clone(told),
            ..Self::default()
        }
    }

    pub(crate) fn cancel(&self) {
        self.is_cancelled.store(true, Ordering::Relaxed);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.is_cancelled.load(Ordering::Relaxed)
    }

    /// Every wait that is followed by the start of a program or by a change to a
    /// file ends in this
    pub(crate) fn check(&self) -> Outcome<()> {
        match self.is_cancelled() {
            true => refused("The call was cancelled, so no file was changed."),
            false => Ok(()),
        }
    }
}

/// End the program with `code`, once none of these changes is under way
pub(crate) fn end_after(changes: &Tally, code: i32) -> ! {
    let _none = changes.wait(Duration::MAX);
    std::process::exit(code)
}

pub(crate) struct Service {
    pub options: Options,
    pub builds: Arc<Builds>,
    pub drafts: Drafts,
    /// The changes to files of projects that are under way. The program does not end in
    /// the middle of one, which would leave a project half as it was.
    pub changes: Arc<Tally>,
    /// By the root of each as its first call spells it. The index knows a file by
    /// its path, so a project that is reached through a link has one of its own
    /// for each spelling.
    projects: Mutex<HashMap<PathBuf, Arc<Project>>>,
    /// By where the root of each really is, so that the calls of one project take
    /// turns however they spell it
    turns: Mutex<HashMap<PathBuf, Arc<Turns>>>,
}

impl Service {
    pub(crate) fn new(options: Options) -> Self {
        Self {
            builds: Arc::new(Builds::new(options.build_memory)),
            drafts: Drafts::default(),
            changes: Arc::default(),
            options,
            projects: Mutex::default(),
            turns: Mutex::default(),
        }
    }

    pub(crate) fn programs_of(&self, directory: &Path) -> Programs {
        Programs::of(directory, self.options.project_tools)
    }

    pub(crate) fn project(&self, root: &Path) -> Arc<Project> {
        let mut projects = locked(&self.projects);
        let new = || Arc::new(Project::new(root, self.programs_of(root)));
        let project = projects.entry(root.to_path_buf()).or_insert_with(new);
        project.is_used();
        Arc::clone(project)
    }

    /// Whether a change that affects the values which Lamdera has stored is refused
    /// in the project at `root`
    pub(crate) fn guards(&self, root: &Path) -> bool {
        let root = root.to_string_lossy();
        let mut guarded = self.options.no_migrations.iter();
        guarded.any(|start| root.starts_with(start.as_str()))
    }

    /// Let go of the indexes that no call has needed for some time. Tells whether
    /// there were any.
    pub(crate) fn forget_after(&self, idle: Duration) -> bool {
        self.drafts.tidy();
        let projects: Vec<Arc<Project>> = locked(&self.projects).values().cloned().collect();
        let forgotten = projects.iter().map(|project| {
            // A call can wait for the compiler longer than an index is kept
            if self.has_calls(&project.root) {
                project.is_used();
            }
            project.forget_after(idle)
        });
        forgotten.collect::<Vec<bool>>().contains(&true)
    }

    fn has_calls(&self, root: &Path) -> bool {
        let turns = locked(&self.turns);
        let turns = turns.get(&place_of(root));
        turns.is_some_and(|turns| !turns.is_empty())
    }

    /// Take a place behind the calls for the project at `root` that are there.
    /// Whoever hands out the calls does this as they come.
    pub(crate) fn line_up(&self, root: &Path, reads: bool) -> Turn {
        let mut turns = locked(&self.turns);
        turns.retain(|_, turns| !turns.is_empty());
        turns.entry(place_of(root)).or_default().line_up(reads)
    }
}

/// Where the root of a project really is
fn place_of(root: &Path) -> PathBuf {
    root.canonicalize().unwrap_or(root.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{real_place, write};
    use std::thread;
    use tempfile::TempDir;

    #[test]
    fn a_project_is_one_for_all_of_its_calls_and_its_turns_too() {
        let service = Service::new(Options::default());
        let root = Path::new("/p");
        assert!(Arc::ptr_eq(&service.project(root), &service.project(root)));
        assert!(!Arc::ptr_eq(
            &service.project(root),
            &service.project(Path::new("/q"))
        ));
        let one = service.line_up(root, true);
        let other = service.line_up(root, true);
        drop(service.line_up(Path::new("/q"), false));
        assert_eq!(locked(&service.turns).len(), 2);
        one.wait();
        other.wait();
        drop((one, other));
        drop(service.line_up(root, false));
        assert_eq!(locked(&service.turns).len(), 1);
    }

    #[test]
    fn an_index_stays_while_a_call_is_on_its_way_that_may_need_it() {
        let directory = TempDir::new().unwrap();
        let root = real_place(directory.path());
        write(
            &root.join("elm.json"),
            r#"{ "source-directories": ["src"] }"#,
        );
        let service = Service::new(Options::default());
        service.project(&root).sync(false).unwrap();
        let turn = service.line_up(&root, true);
        let idle = Duration::from_millis(200);
        thread::sleep(2 * idle);
        assert!(!service.forget_after(idle));
        drop(turn);
        thread::sleep(2 * idle);
        assert!(service.forget_after(idle));
    }

    #[test]
    fn a_cancelled_call_goes_no_further() {
        let call = Call::default();
        assert_eq!(call.check(), Ok(()));
        call.cancel();
        assert_eq!(
            call.check(),
            refused("The call was cancelled, so no file was changed.")
        );
    }
}
