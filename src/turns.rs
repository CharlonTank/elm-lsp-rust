//! The order in which the calls for one project run

use std::sync::{Arc, Condvar, Mutex};

use crate::parallel::locked;

/// The calls of a project, in the order in which they came. One that may write
/// runs alone. Those that only read run together, so that none waits for the
/// compiler that another one started.
#[derive(Default)]
pub(crate) struct Turns {
    calls: Mutex<Calls>,
    ended: Condvar,
}

#[derive(Default)]
struct Calls {
    next: u64,
    /// Those that have not ended, each with whether it only reads
    open: Vec<(u64, bool)>,
}

impl Calls {
    fn may_run(&self, call: u64, reads: bool) -> bool {
        let mut before = self.open.iter().take_while(|(other, _)| *other != call);
        before.all(|(_, other_reads)| reads && *other_reads)
    }
}

/// The place of a call in that order, until it is dropped
pub(crate) struct Turn {
    turns: Arc<Turns>,
    call: u64,
    reads: bool,
}

impl Turns {
    /// Take a place behind the calls that are there. Whoever hands out the calls
    /// does this as they come, before each goes on by itself.
    pub(crate) fn line_up(self: &Arc<Self>, reads: bool) -> Turn {
        let mut calls = locked(&self.calls);
        let call = calls.next;
        calls.next += 1;
        calls.open.push((call, reads));
        Turn {
            turns: Arc::clone(self),
            call,
            reads,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        locked(&self.calls).open.is_empty()
    }
}

impl Turn {
    /// Wait until the calls in front have ended that this one cannot run beside
    pub(crate) fn wait(&self) {
        let calls = locked(&self.turns.calls);
        let waits = |calls: &mut Calls| !calls.may_run(self.call, self.reads);
        let calls = self.turns.ended.wait_while(calls, waits);
        drop(calls.unwrap_or_else(|error| error.into_inner()));
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut calls = locked(&self.turns.calls);
        calls.open.retain(|(call, _)| *call != self.call);
        self.turns.ended.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{channel, RecvTimeoutError};
    use std::time::Duration;

    #[test]
    fn a_call_that_writes_runs_alone_and_readers_run_together() {
        let turns = Arc::new(Turns::default());
        let (told, order) = channel();
        let calls = [
            ("one", true),
            ("two", true),
            ("three", false),
            ("four", true),
        ];
        let (ends, workers): (Vec<_>, Vec<_>) = calls
            .into_iter()
            .map(|(name, reads)| {
                let turn = turns.line_up(reads);
                let (end, ended) = channel::<()>();
                let told = told.clone();
                let worker = std::thread::spawn(move || {
                    turn.wait();
                    told.send(name).unwrap();
                    let _ = ended.recv();
                });
                (end, worker)
            })
            .unzip();
        let next = || order.recv_timeout(Duration::from_millis(200));
        let mut first = [next().unwrap(), next().unwrap()];
        first.sort_unstable();
        assert_eq!(first, ["one", "two"]);
        assert_eq!(next(), Err(RecvTimeoutError::Timeout));
        let mut ends = ends.into_iter();
        drop(ends.next());
        assert_eq!(next(), Err(RecvTimeoutError::Timeout));
        drop(ends.next());
        assert_eq!(next(), Ok("three"));
        assert_eq!(next(), Err(RecvTimeoutError::Timeout));
        drop(ends.next());
        assert_eq!(next(), Ok("four"));
        drop(ends);
        for worker in workers {
            worker.join().unwrap();
        }
        assert!(turns.is_empty());
    }
}
