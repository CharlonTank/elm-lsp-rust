//! A value that another thread works out

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

/// The value for all who wait for it. It is none where nobody could work it out.
#[derive(Debug)]
pub(crate) struct Later<T>(Arc<State<T>>);

#[derive(Debug)]
struct State<T> {
    value: OnceLock<Option<T>>,
    has_begun: AtomicBool,
}

/// What whoever works it out has to keep
pub(crate) struct Promise<T>(Later<T>);

impl<T> Clone for Later<T> {
    fn clone(&self) -> Self {
        Later(Arc::clone(&self.0))
    }
}

impl<T> Later<T> {
    fn of(value: OnceLock<Option<T>>) -> Self {
        let has_begun = AtomicBool::new(value.get().is_some());
        Later(Arc::new(State { value, has_begun }))
    }

    pub(crate) fn promised() -> (Self, Promise<T>) {
        let later = Later::of(OnceLock::new());
        (later.clone(), Promise(later))
    }

    /// One that is there already
    pub(crate) fn is(value: T) -> Self {
        Later::of(OnceLock::from(Some(value)))
    }

    pub(crate) fn wait(&self) -> Option<&T> {
        self.0.value.wait().as_ref()
    }

    /// The value if it is there by now
    pub(crate) fn now(&self) -> Option<&T> {
        self.0.value.get()?.as_ref()
    }

    /// Whether somebody is at work on it, or was
    pub(crate) fn has_begun(&self) -> bool {
        self.0.has_begun.load(Ordering::Relaxed)
    }
}

impl<T> Promise<T> {
    pub(crate) fn begins(&self) {
        self.0 .0.has_begun.store(true, Ordering::Relaxed);
    }

    pub(crate) fn keep(self, value: T) {
        let _ = self.0 .0.value.set(Some(value));
    }
}

/// One that is let go before it is kept, as by a thread that stops, leaves nobody waiting
impl<T> Drop for Promise<T> {
    fn drop(&mut self) {
        let _ = self.0 .0.value.set(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_who_wait_get_the_value_or_hear_that_there_is_none() {
        let (later, promise) = Later::promised();
        assert_eq!((later.now(), later.has_begun()), (None, false));
        promise.begins();
        assert!(later.has_begun());
        let other = later.clone();
        let waiting = std::thread::spawn(move || other.wait().copied());
        promise.keep(3);
        assert_eq!(waiting.join().unwrap(), Some(3));
        assert_eq!((later.now(), later.wait()), (Some(&3), Some(&3)));

        let (later, promise) = Later::<u8>::promised();
        let stopped = std::thread::spawn(move || {
            let _promise = promise;
            panic!("a thread that stops");
        });
        assert_eq!(later.wait(), None);
        assert!(stopped.join().is_err());
        let there = Later::is(1);
        assert_eq!((there.now(), there.has_begun()), (Some(&1), true));
    }
}
