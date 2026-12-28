//! What the standard library does not offer of the system

use std::fs::{File, Metadata};
use std::io;
use std::path::Path;

/// Whether this process has some rights to a file or a directory
#[cfg(unix)]
fn may(path: &Path, mode: libc::c_int) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: the path ends in a null byte, and lives until the call returns
    match unsafe { libc::access(path.as_ptr(), mode) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Whether this process may write to a file, or make and remove entries in a directory
pub(crate) fn may_change(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return match path.is_dir() {
        true => may(path, libc::W_OK | libc::X_OK),
        false => may(path, libc::W_OK),
    };
    #[cfg(not(unix))]
    match path.metadata()?.permissions().readonly() && !path.is_dir() {
        true => Err(io::ErrorKind::PermissionDenied.into()),
        false => Ok(()),
    }
}

/// Whether a path leads to a program that this process can start
pub(crate) fn is_program(path: &Path) -> bool {
    #[cfg(unix)]
    let may_run = may(path, libc::X_OK).is_ok();
    #[cfg(not(unix))]
    let may_run = true;
    may_run && path.is_file()
}

/// What tells a file from all others, whatever name leads to it
#[cfg(unix)]
pub(crate) type FileId = (u64, u64);
#[cfg(not(unix))]
pub(crate) type FileId = std::path::PathBuf;

/// The file that a path leads to, which a link to it and a second name of it do as
/// well. `None` for what is no file.
pub(crate) fn file_at(path: &Path) -> io::Result<Option<FileId>> {
    let found = path.metadata()?;
    if !found.is_file() {
        return Ok(None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(Some((found.dev(), found.ino())))
    }
    #[cfg(not(unix))]
    path.canonicalize().map(Some)
}

/// Whether a file can take the place of another one without a loss: both belong to the
/// same user and group, and the other one has no second name
pub(crate) fn can_replace(new: &Metadata, old: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (new.uid(), new.gid(), 1) == (old.uid(), old.gid(), old.nlink())
    }
    // The drafts there have second names of files. One that a program has open gives its
    // place to no other.
    #[cfg(not(unix))]
    {
        let _ = (new, old);
        false
    }
}

/// Directories that no other server writes to, for as long as the value lives
#[derive(Default)]
pub(crate) struct Held {
    _directories: Vec<File>,
}

/// Have directories to oneself where files in them are about to be written, or else as they
/// are. Each agent can have a server of its own for the same project, and one would write
/// over what another one has just written. What cannot be had is left out: all on Windows
/// and on some disks, and what somebody goes on holding for some other purpose.
#[cfg(unix)]
pub(crate) fn hold<'p>(directories: impl IntoIterator<Item = &'p Path>, is_to_write: bool) -> Held {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs::TryLockError;
    use std::os::unix::fs::MetadataExt;
    use std::thread;
    use std::time::{Duration, Instant};

    const PATIENCE: Duration = Duration::from_secs(5);
    let until = Instant::now() + PATIENCE;
    let directories: BTreeSet<&Path> = directories.into_iter().collect();
    // All take them in one order, so that no two wait for each other
    let mut open = BTreeMap::new();
    for directory in directories.into_iter().map(File::open) {
        if let Ok((directory, found)) = directory.and_then(|it| Ok((it.metadata()?, it))) {
            open.insert((directory.dev(), directory.ino()), found);
        }
    }
    let is_held = |directory: &File| loop {
        let held = match is_to_write {
            true => directory.try_lock(),
            false => directory.try_lock_shared(),
        };
        match held {
            Err(TryLockError::WouldBlock) if Instant::now() < until => {
                thread::sleep(Duration::from_millis(2));
            }
            held => break held.is_ok(),
        }
    };
    Held {
        _directories: open.into_values().filter(is_held).collect(),
    }
}

#[cfg(not(unix))]
pub(crate) fn hold<'p>(_: impl IntoIterator<Item = &'p Path>, _: bool) -> Held {
    Held::default()
}

/// Give the memory back that this process has freed. The allocator keeps it
/// otherwise, and the index of a large project takes hundreds of megabytes.
pub(crate) fn give_memory_back() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: it only takes a number, and any thread can call it at any time
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Do something each time the program is told to end, by a signal that would stop it at
/// once otherwise
#[cfg(unix)]
pub(crate) fn when_told_to_end(mut leave: impl FnMut() + Send + 'static) -> io::Result<()> {
    use std::io::Read;
    use std::os::fd::IntoRawFd;
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::thread;

    static TOLD: AtomicI32 = AtomicI32::new(-1);
    extern "C" fn tell(_: libc::c_int) {
        // SAFETY: a handler may call this, and the byte lives for as long as the program
        unsafe { libc::write(TOLD.load(Ordering::Relaxed), b".".as_ptr().cast(), 1) };
    }

    let (mut heard, told) = io::pipe()?;
    TOLD.store(told.into_raw_fd(), Ordering::Relaxed);
    let listener = thread::Builder::new();
    listener.spawn(move || {
        while heard.read_exact(&mut [0]).is_ok() {
            leave();
        }
    })?;
    // The programs that this one starts do not have the handler, as it is not in them
    let tell = tell as *const () as libc::sighandler_t;
    // The last of them comes when a terminal closes
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the handler only writes to a pipe that stays open
        let before = unsafe { libc::signal(signal, tell) };
        if before == libc::SIG_ERR {
            return Err(io::Error::last_os_error());
        }
        if before == libc::SIG_IGN {
            // Whoever started the program wants it to go on, as nohup does
            // SAFETY: this is how it was
            unsafe { libc::signal(signal, libc::SIG_IGN) };
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn when_told_to_end(_: impl FnMut() + Send + 'static) -> io::Result<()> {
    Ok(())
}

/// Why the system did not do something, in its words
pub(crate) fn reason_of(error: &io::Error) -> String {
    let text = error.to_string();
    let text = text.split(" (os error ").next().unwrap_or_default();
    let mut letters = text.chars();
    let first = letters.next().map(|first| first.to_lowercase().to_string());
    first.unwrap_or_default() + letters.as_str()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_directory_is_held_by_all_that_read_it_or_by_one_that_writes() {
        use std::thread;
        use std::time::Duration;
        let directory = tempfile::TempDir::new().unwrap();
        let root = directory.path();
        let below = root.join("below");
        std::fs::create_dir(&below).unwrap();
        let count = |held: &Held| held._directories.len();
        let readers = [hold([root], false), hold([root, &below, root], false)];
        assert_eq!(readers.each_ref().map(count), [1, 2]);
        thread::scope(|scope| {
            let writer = scope.spawn(|| hold([&*below, root], true));
            thread::sleep(Duration::from_millis(50));
            assert!(!writer.is_finished());
            drop(readers);
            assert_eq!(count(&writer.join().unwrap()), 2);
        });
        assert_eq!(count(&hold([&*root.join("none")], true)), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_reason_is_told_without_its_number() {
        let missing = std::fs::metadata("/no/such/file").unwrap_err();
        assert_eq!(reason_of(&missing), "no such file or directory");
        assert_eq!(reason_of(&io::Error::other("Too late")), "too late");
    }

    #[cfg(unix)]
    #[test]
    fn a_file_is_the_same_under_all_its_names() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = |name: &str| directory.path().join(name);
        std::fs::write(path("file"), "").unwrap();
        std::fs::write(path("other"), "").unwrap();
        std::fs::hard_link(path("file"), path("second")).unwrap();
        std::os::unix::fs::symlink(path("file"), path("link")).unwrap();
        std::os::unix::fs::symlink(path("nothing"), path("lost")).unwrap();
        let file = file_at(&path("file")).unwrap();
        assert!(file.is_some());
        assert_eq!(file_at(&path("second")).unwrap(), file);
        assert_eq!(file_at(&path("link")).unwrap(), file);
        assert_ne!(file_at(&path("other")).unwrap(), file);
        assert_eq!(file_at(directory.path()).unwrap(), None);
        assert_eq!(
            file_at(&path("lost")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[cfg(unix)]
    #[test]
    fn what_may_be_changed_is_told_apart() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::TempDir::new().unwrap();
        let file = directory.path().join("file");
        std::fs::write(&file, "").unwrap();
        assert!(may_change(&file).is_ok() && may_change(directory.path()).is_ok());
        assert_eq!(
            may_change(&directory.path().join("none"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        // Root may change what nobody may
        std::fs::set_permissions(&file, PermissionsExt::from_mode(0o444)).unwrap();
        if std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .is_err()
        {
            assert_eq!(
                reason_of(&may_change(&file).unwrap_err()),
                "permission denied"
            );
        }
    }
}
