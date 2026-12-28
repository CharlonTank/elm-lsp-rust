//! The runs of the Elm compiler that calls ask for

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use crate::failure::{refused, Outcome};
use crate::parallel::{locked, STACK_SIZE};
use crate::service::Call;

/// How long the next build waits for a compiler that goes on after its call has
/// been answered. One that hangs must not keep the other projects from building.
const LONGEST_WAIT: Duration = Duration::from_secs(5 * 60);

/// How often one that waits looks whether its call was given up, or whether the build in
/// front of it has had its time
const LOOK: Duration = Duration::from_millis(100);

/// The builds of all projects, one at a time. The compiler of a large application
/// takes gigabytes of memory, and the agents that share a server call it together.
#[derive(Default)]
pub(crate) struct Builds {
    builds: Mutex<Queue>,
    changed: Condvar,
    /// The memory that has to be available for a build to start, in gigabytes
    memory_needed: f64,
}

#[derive(Default)]
struct Queue {
    next: u64,
    open: Vec<Build>,
}

struct Build {
    number: u64,
    project: PathBuf,
    /// Whether it is made ahead of a question. It lets those pass that somebody waits for.
    is_ahead: bool,
    started: Option<Instant>,
}

impl Queue {
    /// Since when the compiler is at work on a project, if it is
    fn at_work_on(&self, project: &Path) -> Option<Instant> {
        let of_project = self.open.iter().filter(|build| build.project == project);
        of_project.filter_map(|build| build.started).min()
    }

    /// Whether a build can start: the compiler has nothing else to do, or has hung on it for
    /// long, and of the builds that wait for no other one of their project it is the first
    fn may_start(&self, number: u64) -> bool {
        let mut started = self.open.iter().filter_map(|build| build.started);
        if started.any(|started| started.elapsed() < LONGEST_WAIT) {
            return false;
        }
        let waiting = self.open.iter().filter(|build| build.started.is_none());
        let free = waiting.filter(|build| self.at_work_on(&build.project).is_none());
        let next = free.min_by_key(|build| (build.is_ahead, build.number));
        next.is_some_and(|build| build.number == number)
    }
}

/// The turn of a build, until it is dropped
struct Turn {
    builds: Arc<Builds>,
    number: u64,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut queue = self.builds.queue();
        queue.open.retain(|build| build.number != self.number);
        self.builds.changed.notify_all();
    }
}

/// A build that a call asks for
pub(crate) struct Asked<'c> {
    pub call: &'c Call,
    pub project: &'c Path,
    /// Whether nobody waits for it yet
    pub is_ahead: bool,
    /// How long the compiler may be at work on the project before the call goes on without
    /// what it says
    pub patience: Duration,
}

impl Builds {
    pub(crate) fn new(memory_needed: f64) -> Self {
        Self {
            memory_needed,
            ..Self::default()
        }
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        locked(&self.builds)
    }

    /// Wait until a build can start. `None` where an earlier one of the same project keeps
    /// the compiler for too long.
    fn turn(self: &Arc<Self>, asked: &Asked) -> Outcome<Option<Turn>> {
        let since = Instant::now();
        let mut queue = self.queue();
        let number = queue.next;
        queue.next += 1;
        queue.open.push(Build {
            number,
            project: asked.project.to_path_buf(),
            is_ahead: asked.is_ahead,
            started: None,
        });
        drop(queue);
        // Dropped with its place in the queue, if this thread does not come to the end
        let turn = Turn {
            builds: Arc::clone(self),
            number,
        };
        let mut queue = self.queue();
        loop {
            // One that was given up starts no compiler, however soon its turn comes
            let refusal = asked.call.check();
            if refusal.is_ok() && queue.may_start(number) {
                let build = queue.open.iter_mut().find(|build| build.number == number);
                if let Some(build) = build {
                    build.started = Some(Instant::now());
                }
                drop(queue);
                return Ok(Some(turn));
            }
            let is_too_long = |start: Instant| start.max(since).elapsed() > asked.patience;
            let is_too_slow = queue.at_work_on(asked.project).is_some_and(is_too_long);
            if is_too_slow || refusal.is_err() {
                // The turn takes the queue to leave it
                drop(queue);
                return refusal.map(|()| None);
            }
            let waited = self.changed.wait_timeout(queue, LOOK);
            queue = waited.unwrap_or_else(|error| error.into_inner()).0;
        }
    }

    fn check_memory(&self) -> Outcome<()> {
        if self.memory_needed <= 0.0 {
            return Ok(());
        }
        match available_memory() {
            Some(available) if available < self.memory_needed => refused(format!(
                "Not compiled: this machine has {available:.1} GB of memory available, and the server starts the compiler from {} GB on. This says nothing about the code. Repeat the call later.",
                self.memory_needed
            )),
            _ => Ok(()),
        }
    }

    /// Run a build once the one before it has ended, whichever project that one
    /// is for, on a thread of its own. The answer is `None` where it takes longer
    /// than the call has patience: the compiler goes on then, and the next build waits for
    /// that. Right before the start, `ready` gives what to build, or refuses.
    pub(crate) fn run<I: Send + 'static, T: Send + 'static>(
        self: &Arc<Self>,
        asked: &Asked,
        ready: impl FnOnce() -> Outcome<I>,
        build: impl FnOnce(I) -> T + Send + 'static,
    ) -> Outcome<Option<T>> {
        let Some(turn) = self.turn(asked)? else {
            return Ok(None);
        };
        let input = ready()?;
        self.check_memory()?;
        let (send, receive) = channel();
        let work = move || {
            let _turn = turn;
            let _ = send.send(build(input));
        };
        let started = thread::Builder::new().stack_size(STACK_SIZE).spawn(work);
        started.map_err(|error| format!("Could not start a build: {error}"))?;
        let start = Instant::now();
        loop {
            let left = asked.patience.saturating_sub(start.elapsed());
            match receive.recv_timeout(left.min(LOOK)) {
                Ok(answer) => return Ok(Some(answer)),
                Err(RecvTimeoutError::Timeout) if left.is_zero() => return Ok(None),
                Err(RecvTimeoutError::Timeout) => asked.call.check()?,
                Err(RecvTimeoutError::Disconnected) => return refused("The build stopped"),
            }
        }
    }
}

const GIGABYTE: f64 = (1u64 << 30) as f64;

/// The memory that programs can still take, in gigabytes, where the system tells
#[cfg(target_os = "linux")]
fn available_memory() -> Option<f64> {
    let told = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = told
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kilobytes: f64 = line.trim().trim_end_matches("kB").trim().parse().ok()?;
    Some(kilobytes * 1024.0 / GIGABYTE)
}

/// The memory that programs can still take, in gigabytes, where the system tells
#[cfg(not(target_os = "linux"))]
fn available_memory() -> Option<f64> {
    let output = std::process::Command::new("vm_stat").output().ok()?;
    of_vm_stat(&String::from_utf8(output.stdout).ok()?)
}

/// What macOS can hand out at once: the pages that are free, those that hold what it has
/// read of files, which are most of them after a while, and those that programs have
/// given up until somebody needs them
#[cfg(any(test, not(target_os = "linux")))]
fn of_vm_stat(told: &str) -> Option<f64> {
    let number = |text: &str| -> Option<f64> {
        let digits: String = text.chars().filter(char::is_ascii_digit).collect();
        digits.parse().ok()
    };
    let pages_of = |name: &str| {
        let line = told.lines().find_map(|line| line.strip_prefix(name));
        line.and_then(number)
    };
    let page = number(told.lines().next()?)?;
    let free = pages_of("Pages free:")?;
    let others = ["File-backed pages:", "Pages purgeable:"];
    let others: f64 = others.into_iter().filter_map(pages_of).sum();
    Some((free + others) * page / GIGABYTE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const LONG: Duration = Duration::from_secs(20);

    #[test]
    fn what_macos_keeps_of_files_can_still_be_taken() {
        let told = "Mach Virtual Memory Statistics: (page size of 16384 bytes)
Pages free:                                    14761.
Pages active:                                 642744.
Pages inactive:                               639420.
Pages speculative:                              2180.
Pages purgeable:                               13922.
File-backed pages:                            503223.
Anonymous pages:                              781121.
";
        let known = of_vm_stat(told).unwrap();
        assert_eq!(format!("{known:.1}"), "8.1");
        assert_eq!(of_vm_stat("vm_stat: command not found"), None);
    }

    /// A build of a project, for a call that waits this long
    fn of<'c>(project: &'c str, call: &'c Call, patience: Duration) -> Asked<'c> {
        Asked {
            call,
            project: Path::new(project),
            is_ahead: false,
            patience,
        }
    }

    /// Wait until so many builds have asked for a turn
    fn wait_for(builds: &Builds, count: u64) {
        while builds.queue().next < count {
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn builds_run_one_at_a_time_and_those_ahead_let_others_pass() {
        let builds = Arc::new(Builds::default());
        let order = Arc::new(Mutex::new(Vec::new()));
        let running = Arc::new(AtomicUsize::new(0));
        let (opened, gate) = channel::<()>();
        let start =
            |name: &'static str, is_ahead: bool, gate: Option<std::sync::mpsc::Receiver<()>>| {
                let (builds, order, running) = (builds.clone(), order.clone(), running.clone());
                let before = builds.queue().next;
                let known = builds.clone();
                let call = thread::spawn(move || {
                    let build = move |()| {
                        assert_eq!(running.fetch_add(1, Ordering::SeqCst), 0);
                        if let Some(gate) = gate {
                            let _ = gate.recv();
                        }
                        order.lock().unwrap().push(name);
                        running.fetch_sub(1, Ordering::SeqCst);
                        name
                    };
                    let call = Call::default();
                    let asked = Asked {
                        is_ahead,
                        ..of(name, &call, LONG)
                    };
                    builds.run(&asked, || Ok(()), build)
                });
                // The next one lines up behind it
                wait_for(&known, before + 1);
                call
            };
        let calls = [
            start("first", false, Some(gate)),
            start("ahead", true, None),
            start("second", false, None),
            start("third", false, None),
        ];
        drop(opened);
        let answers = calls.map(|call| call.join().unwrap());
        assert_eq!(
            answers,
            ["first", "ahead", "second", "third"].map(|name| Ok(Some(name)))
        );
        assert_eq!(
            *order.lock().unwrap(),
            ["first", "second", "third", "ahead"]
        );
    }

    #[test]
    fn a_build_that_takes_too_long_goes_on_and_the_next_one_waits_for_it() {
        let builds = Arc::new(Builds::default());
        let call = Call::default();
        let is_over = Arc::new(AtomicUsize::new(0));
        let over = is_over.clone();
        let (opened, gate) = channel::<()>();
        let long = move |()| {
            let _ = gate.recv();
            over.store(1, Ordering::SeqCst);
        };
        let soon = Duration::from_millis(10);
        assert_eq!(
            builds.run(&of("/a", &call, soon), || Ok(()), long),
            Ok(None)
        );
        // Another one of the same project has as much patience with it
        let again = builds.run(&of("/a", &call, soon), || Ok(()), |()| 1);
        assert_eq!(again, Ok(None));
        thread::scope(|scope| {
            let seen = move |()| is_over.load(Ordering::SeqCst);
            let next = scope.spawn(|| builds.run(&of("/b", &call, LONG), || Ok(()), seen));
            wait_for(&builds, 3);
            drop(opened);
            assert_eq!(next.join().unwrap(), Ok(Some(1)));
        });
    }

    #[test]
    fn a_project_whose_compiler_hangs_keeps_no_other_one_waiting() {
        let builds = Arc::new(Builds::default());
        let mut queue = builds.queue();
        let build = |number, project: &str, started| Build {
            number,
            project: PathBuf::from(project),
            is_ahead: false,
            started,
        };
        let now = Instant::now();
        queue.open = vec![
            build(0, "/a", Some(now)),
            build(1, "/a", None),
            build(2, "/b", None),
        ];
        assert!(!queue.may_start(1) && !queue.may_start(2));
        // A machine that started a moment ago has no time so long ago
        let Some(long_ago) = now.checked_sub(LONGEST_WAIT) else {
            return;
        };
        queue.open[0].started = Some(long_ago);
        assert!(!queue.may_start(1) && queue.may_start(2));
        queue.open.remove(0);
        assert!(queue.may_start(1) && !queue.may_start(2));
    }

    #[test]
    fn a_call_that_is_given_up_waits_for_no_compiler() {
        let builds = Arc::new(Builds::default());
        let (opened, gate) = channel::<()>();
        let cancelled = refused("The call was cancelled, so no file was changed.");
        let calls = [Call::default(), Call::default()];
        thread::scope(|scope| {
            let builds = &builds;
            let [first, second] = &calls;
            let hangs = move |()| {
                let _ = gate.recv();
            };
            let at_work = scope.spawn(move || builds.run(&of("/a", first, LONG), || Ok(()), hangs));
            wait_for(builds, 1);
            let behind =
                scope.spawn(move || builds.run(&of("/b", second, LONG), || Ok(()), |()| ()));
            wait_for(builds, 2);
            calls.iter().for_each(Call::cancel);
            assert_eq!(behind.join().unwrap(), cancelled);
            assert_eq!(at_work.join().unwrap(), cancelled);
        });
        // The compiler of the first goes on all the same
        assert_eq!(builds.queue().open.len(), 1);
        drop(opened);
        let call = Call::default();
        let asked = of("/b", &call, LONG);
        assert_eq!(builds.run(&asked, || Ok(()), |()| 2), Ok(Some(2)));
        // Its turn has come, and it starts nothing
        call.cancel();
        assert_eq!(builds.run(&asked, || Ok(()), |()| ()), cancelled);
    }

    #[test]
    fn a_build_that_may_not_start_or_stops_leaves_its_turn() {
        let builds = Arc::new(Builds::default());
        let call = Call::default();
        let asked = of("/a", &call, LONG);
        assert_eq!(
            builds.run(&asked, || refused::<()>("no"), |()| 1),
            refused("no")
        );
        let stopped = builds.run(&asked, || Ok(()), |()| panic!("a build that stops"));
        assert_eq!(stopped, refused::<Option<()>>("The build stopped"));
        assert_eq!(builds.run(&asked, || Ok(()), |()| 2), Ok(Some(2)));
    }

    #[cfg(unix)]
    #[test]
    fn a_build_that_needs_more_memory_than_there_is_does_not_start() {
        let builds = Arc::new(Builds::new(1e9));
        let answer = builds.run(&of("/a", &Call::default(), LONG), || Ok(()), |()| 1);
        let answer = answer.unwrap_err().to_string();
        assert!(
            answer.starts_with("Not compiled: this machine has "),
            "{answer}"
        );
        assert!(
            answer.contains(" GB on. This says nothing about the code."),
            "{answer}"
        );
    }
}
