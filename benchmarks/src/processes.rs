//! Programs that end with all that they started. A build or a shell command of a session would
//! otherwise live on, write to a checkout that is being judged, and slow the next session down.
//!
//! Each program leads a process group, which one signal reaches as a whole. Claude Code starts
//! its shell commands in groups of their own, so what a program starts is looked for as well.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::thread;
use std::time::{Duration, Instant};

/// How long a program has to end by itself once it is asked to
const GRACE: Duration = Duration::from_secs(5);
/// How often the processes that it started are looked for
const WATCH: Duration = Duration::from_secs(1);
/// How long the rest of its output is waited for. A process that got away unseen can hold that
/// open for as long as it lives.
const DRAIN: Duration = Duration::from_secs(2);
const TICK: Duration = Duration::from_millis(20);

/// How often this program was told to end
static STOPS: AtomicUsize = AtomicUsize::new(0);

pub fn is_stopped() -> bool {
    STOPS.load(Ordering::Relaxed) > 0
}

/// Ends all that runs in order when this program is told to end, and at once the second time
pub fn stop_on_signals() {
    extern "C" fn told(_: libc::c_int) {
        STOPS.fetch_add(1, Ordering::Relaxed);
    }
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only counts
        unsafe { libc::signal(signal, told as *const () as libc::sighandler_t) };
    }
}

/// Every process of this machine by its number, with that of the one that started it
fn all_running() -> HashMap<i32, i32> {
    let mut ps = Command::new("ps");
    ps.args(["-A", "-o", "pid=", "-o", "ppid="]);
    // In a group of its own, as Ctrl-C reaches every process of this one
    let listed = ps.process_group(0).output();
    let listed = listed.map_or(Vec::new(), |listed| listed.stdout);
    let process = |line: &str| {
        let (id, parent) = line.trim().split_once(' ')?;
        Some((id.parse().ok()?, parent.trim().parse().ok()?))
    };
    let listed = String::from_utf8_lossy(&listed);
    listed.lines().filter_map(process).collect()
}

/// Fails where the processes of this machine cannot be listed: a shell command of a session
/// could outlive it then, and nobody would know
pub fn check_that_processes_are_seen() -> Result<(), String> {
    let is_seen = all_running().contains_key(&(std::process::id() as i32));
    let problem = "\"ps -A\" does not list this process. What a session starts could outlive it.";
    is_seen.then_some(()).ok_or(problem.to_string())
}

/// A program and what it started
struct Family {
    leader: i32,
    others: HashSet<i32>,
}

impl Family {
    /// Takes in what it has started since. A process whose parent has ended stays known.
    fn look(&mut self) {
        let running = all_running();
        // The number of one that has ended can come to another program. Where ps fails, the next
        // look makes up for it.
        let is_running = |known: &i32| running.is_empty() || running.contains_key(known);
        self.others.retain(is_running);
        let mut parents: Vec<i32> = self.others.iter().copied().collect();
        parents.push(self.leader);
        while let Some(parent) = parents.pop() {
            for (child, _) in running.iter().filter(|(_, of)| **of == parent) {
                if self.others.insert(*child) {
                    parents.push(*child);
                }
            }
        }
    }

    fn signal(&mut self, signal: libc::c_int) {
        self.look();
        for id in self.others.iter().copied().chain([-self.leader]) {
            // SAFETY: it takes numbers only. A process that has just ended is no matter.
            unsafe { libc::kill(id, signal) };
        }
    }
}

/// How a program ended
#[derive(Debug, Default)]
pub struct Ended {
    /// None where a signal ended it
    pub code: Option<i32>,
    /// Whether it was ended as its time was up
    pub is_late: bool,
    pub seconds: f64,
    /// The lines that it printed
    pub said: Vec<String>,
}

impl Ended {
    /// What went wrong with a build, or None for one that ended well. One that catches the
    /// signal at its limit can end as if it had.
    pub fn problem(&self) -> Option<String> {
        let last = &self.said[self.said.len().saturating_sub(40)..];
        match (self.is_late, self.code) {
            (true, _) => Some("the build did not end in time".to_string()),
            (false, Some(0)) => None,
            (false, _) => Some(format!("the build fails:\n{}", last.join("\n"))),
        }
    }
}

/// Sends the lines of a pipe on, in a thread of its own
fn read_aside(pipe: Option<impl Read + Send + 'static>, to: Sender<String>) {
    let split = |pipe| BufReader::new(pipe).split(b'\n');
    let lines = pipe.into_iter().flat_map(split).map_while(Result::ok);
    let mut lines = lines.map(|line| String::from_utf8_lossy(&line).into_owned());
    thread::spawn(move || lines.try_for_each(|line| to.send(line)));
}

/// Runs a program until it has ended with all that it started. `hear` gets each line that it
/// prints. Once it answers no, or the time is up, the program is asked to end.
pub fn run(
    command: &mut Command,
    limit: Duration,
    mut hear: impl FnMut(&str) -> bool,
) -> Result<Ended, String> {
    let interrupted = Err("interrupted".to_string());
    if is_stopped() {
        return interrupted;
    }
    let name = command.get_program().to_string_lossy().into_owned();
    let because = |error| format!("{name}: {error}");
    command.process_group(0).stdin(Stdio::null());
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(because)?;
    let (send, lines) = channel();
    read_aside(child.stdout.take(), send.clone());
    read_aside(child.stderr.take(), send.clone());
    let (leader, others) = (child.id() as i32, HashSet::new());
    let mut family = Family { leader, others };
    let (mut ended, mut is_wanted) = (Ended::default(), true);
    let (begun, mut looked, mut asked) = (Instant::now(), Instant::now(), None);
    let status = loop {
        if let Some(status) = child.try_wait().map_err(because)? {
            break status;
        }
        if let Ok(line) = lines.recv_timeout(TICK) {
            is_wanted &= hear(&line);
            ended.said.push(line);
        }
        if looked.elapsed() > WATCH {
            family.look();
            looked = Instant::now();
        }
        let is_late = begun.elapsed() > limit;
        if asked.is_none() && (is_late || !is_wanted || is_stopped()) {
            (ended.is_late, asked) = (is_late, Some(Instant::now()));
            // As Ctrl-C asks it. Claude Code still tells then what the session cost.
            family.signal(libc::SIGINT);
        }
        let is_overdue = asked.is_some_and(|asked| asked.elapsed() > GRACE);
        if is_overdue || STOPS.load(Ordering::Relaxed) > 1 {
            family.signal(libc::SIGKILL);
        }
    };
    (ended.code, ended.seconds) = (status.code(), begun.elapsed().as_secs_f64());
    family.signal(libc::SIGKILL);
    // The lines end with the threads that read them
    drop(send);
    let until = Instant::now() + DRAIN;
    while let Ok(line) = lines.recv_timeout(until.saturating_duration_since(Instant::now())) {
        hear(&line);
        ended.said.push(line);
    }
    match is_stopped() {
        true => interrupted,
        false => Ok(ended),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(30);

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    fn is_running(id: &str) -> bool {
        all_running().contains_key(&id.parse().unwrap())
    }

    #[test]
    fn a_program_is_heard_line_by_line() {
        let mut heard = Vec::new();
        let mut command = shell("echo one; echo oh >&2; printf 'twö'; exit 3");
        let ended = run(&mut command, LONG, |line| {
            heard.push(line.to_string());
            true
        });
        let mut ended = ended.unwrap();
        assert_eq!((ended.code, ended.is_late), (Some(3), false));
        ended.said.sort();
        heard.sort();
        assert_eq!(heard, ["oh", "one", "twö"]);
        assert_eq!(ended.said, heard);
        let mut long = shell("yes | head -n 5000; echo last; exit 1");
        let problem = run(&mut long, LONG, |_| true).unwrap().problem().unwrap();
        assert_eq!(
            (problem.lines().count(), problem.lines().last()),
            (41, Some("last"))
        );
        let missing = run(&mut Command::new("no-such-program"), LONG, |_| true);
        assert!(missing.unwrap_err().starts_with("no-such-program: "));
    }

    #[test]
    fn a_program_ends_when_its_time_is_up_or_when_it_is_not_wanted() {
        let begun = Instant::now();
        let limit = Duration::from_millis(300);
        let ended = run(&mut shell("exec sleep 60"), limit, |_| true).unwrap();
        assert_eq!((ended.code, ended.is_late), (None, true));
        assert_eq!(ended.problem().unwrap(), "the build did not end in time");
        // It is asked first, and ends in its own way
        let polite = "trap 'echo bye; exit 7' INT; echo ready; while :; do sleep 0.05; done";
        let ended = run(&mut shell(polite), LONG, |line| line != "ready").unwrap();
        assert_eq!((ended.code, ended.is_late), (Some(7), false));
        assert_eq!(ended.said, ["ready", "bye"]);
        let deaf = "trap '' INT; echo ready; while :; do sleep 0.05; done";
        let ended = run(&mut shell(deaf), LONG, |line| line != "ready").unwrap();
        assert_eq!((ended.code, ended.is_late), (None, false));
        assert!(begun.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn what_a_program_started_ends_with_it_also_outside_of_its_group() {
        // The first one leaves the group, with four others between it and the program
        let far =
            r#"for (1..4) { if (fork) { wait; exit } } setsid; print "$$\n"; exec "sleep", 60"#;
        let script = &format!("perl -MPOSIX -e '{far}' & sleep 60 & echo $!; sleep 2");
        let mut started = Vec::new();
        let ended = run(&mut shell(script), LONG, |line| {
            started.push(line.to_string());
            true
        });
        assert_eq!(ended.unwrap().code, Some(0));
        assert_eq!(started.len(), 2);
        let mut looks = (0..50).map(|_| {
            thread::sleep(Duration::from_millis(100));
            started.iter().any(|id| is_running(id))
        });
        assert!(looks.any(|is_there| !is_there));
        assert_eq!(check_that_processes_are_seen(), Ok(()));
    }
}
