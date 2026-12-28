//! The new texts of a change on their way to the files of a project: all of them or none,
//! and never over what somebody else wrote in the meantime

use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::failure::{refused, Failure, Outcome};
use crate::parallel::in_parallel;
use crate::system::can_replace;

/// A file of a change
pub(crate) struct NewText {
    pub path: PathBuf,
    /// The text that the change was made from, or none where it makes the file
    pub before: Option<Arc<str>>,
    pub text: Arc<str>,
}

impl NewText {
    pub(crate) fn is_change(&self) -> bool {
        self.before.as_ref() != Some(&self.text)
    }

    /// Whether the file has what the change was made from. One that the change makes is
    /// looked at as it is made.
    fn is_current(&self) -> bool {
        let is_same =
            |before: &Arc<str>| fs::read(&self.path).is_ok_and(|it| *it == *before.as_bytes());
        self.before.as_ref().is_none_or(is_same)
    }
}

/// A file that is made for a change, and goes again unless it is kept
pub(crate) struct Made {
    path: PathBuf,
    is_kept: bool,
}

impl Made {
    /// Fails where there is something at the path. Nobody else can put anything there from
    /// then on.
    pub(crate) fn with(path: &Path, text: &str) -> io::Result<Self> {
        if let Some(directory) = path.parent() {
            // A file that has the name of a directory is nothing at the path
            fs::create_dir_all(directory).map_err(|error| match error.kind() {
                ErrorKind::AlreadyExists => ErrorKind::NotADirectory.into(),
                _ => error,
            })?;
        }
        let mut file = File::create_new(path)?;
        let made = Self {
            path: path.to_path_buf(),
            is_kept: false,
        };
        file.write_all(text.as_bytes())?;
        Ok(made)
    }

    pub(crate) fn keep(mut self) {
        self.is_kept = true;
    }
}

impl Drop for Made {
    fn drop(&mut self) {
        if !self.is_kept {
            // Where it stays, nothing is lost
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Where a new text waits until those of all the other files are on the disk as well
enum Waiting {
    /// Where it belongs, as the change makes the file
    There(Made),
    /// Beside the file, with where that one really is
    Beside(Made, PathBuf),
    /// Nowhere, in a directory that takes no other file
    Nowhere,
}

impl Waiting {
    fn of(new: &NewText) -> io::Result<Self> {
        if new.before.is_none() {
            return Made::with(&new.path, &new.text).map(Waiting::There);
        }
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let name = format!(".elm-lsp-{}-{count}", std::process::id());
        // A link stays one
        let place = new.path.canonicalize()?;
        match Made::with(&place.with_file_name(name), &new.text) {
            Ok(made) => Ok(Waiting::Beside(made, place)),
            Err(error) if error.kind() == ErrorKind::PermissionDenied => Ok(Waiting::Nowhere),
            Err(error) => Err(error),
        }
    }

    /// Put the text where it belongs. Nobody finds half of a file that gives its place to
    /// another one. Where that is not possible, the text goes into the file as it stands.
    fn put(self, new: &NewText) -> io::Result<()> {
        match self {
            Waiting::There(made) => {
                made.keep();
                return Ok(());
            }
            Waiting::Beside(made, place) => {
                if take_place(&made.path, &place).is_ok() {
                    return Ok(());
                }
                // It gives its room on the disk back here
            }
            Waiting::Nowhere => {}
        }
        fs::write(&new.path, &*new.text)
    }
}

/// Have the file at `made` take the place of another one, where that is no loss to anybody
fn take_place(made: &Path, place: &Path) -> io::Result<()> {
    let old = place.metadata()?;
    fs::set_permissions(made, old.permissions())?;
    match can_replace(&made.metadata()?, &old) {
        true => fs::rename(made, place),
        false => Err(ErrorKind::Unsupported.into()),
    }
}

/// What a change is told whose files are no longer what it was made from
fn overtaken(first: &Path, others: usize) -> Failure {
    let more = match others {
        0 => String::new(),
        others => format!(" and {others} more file(s)"),
    };
    Failure::FilesChanged(format!(
        "No file was changed: somebody else wrote {}{more} in the meantime. Repeat the call.",
        first.display()
    ))
}

/// Refuse a change where one of its files is another one by now
pub(crate) fn check_current(files: &[NewText]) -> Outcome<()> {
    let current = files.iter().zip(in_parallel(files, NewText::is_current));
    let mut others = current.filter_map(|(file, is_current)| (!is_current).then_some(&file.path));
    match others.next() {
        Some(first) => Err(overtaken(first, others.count())),
        None => Ok(()),
    }
}

/// Why a change cannot begin, by what went wrong with the text of a file
fn cannot_begin(NewText { path, before, .. }: &NewText, error: &io::Error) -> Failure {
    // Somebody else has taken the file away, or has made it
    let others = match before {
        Some(_) => ErrorKind::NotFound,
        None => ErrorKind::AlreadyExists,
    };
    if error.kind() == others {
        return overtaken(path, 0);
    }
    let path = path.display();
    Failure::from(format!(
        "Cannot write {path}, so no file was changed. {error}"
    ))
}

/// Write the files of a change. Whatever can go wrong, such as a disk that is full, does so
/// before the first of them changes. `check` is asked right before that.
pub(crate) fn write_all(files: &[NewText], check: impl FnOnce() -> Outcome<()>) -> Outcome<()> {
    let waiting = files.iter().zip(in_parallel(files, Waiting::of));
    let waiting =
        waiting.map(|(file, waiting)| waiting.map_err(|error| cannot_begin(file, &error)));
    let waiting = waiting.collect::<Outcome<Vec<Waiting>>>()?;
    check_current(files)?;
    check()?;
    let put = files.iter().zip(waiting).map(|(file, waiting)| {
        let put = waiting.put(file);
        put.map_err(|error| format!("Cannot write {}: {error}", file.path.display()))
    });
    let failed: Vec<String> = put.filter_map(Result::err).collect();
    match failed.as_slice() {
        [] => Ok(()),
        failed => refused(format!(
            "{}. All else of the change is written.",
            failed.join(". ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::write;
    use tempfile::TempDir;

    fn new_text(path: &Path, before: Option<&str>, text: &str) -> NewText {
        NewText {
            path: path.to_path_buf(),
            before: before.map(Arc::from),
            text: Arc::from(text),
        }
    }

    /// A directory with A and B, which hold their names, and C, which is no directory
    fn sources() -> (TempDir, [PathBuf; 4]) {
        let directory = TempDir::new().unwrap();
        let paths = ["A.elm", "B.elm", "C", "New/D.elm"].map(|name| directory.path().join(name));
        for (path, text) in paths.iter().zip(["A", "B", "C"]) {
            write(path, text);
        }
        (directory, paths)
    }

    fn entries_of(directory: &TempDir) -> Vec<String> {
        let entries = fs::read_dir(directory.path()).unwrap();
        let names = entries.map(|entry| entry.unwrap().file_name().into_string().unwrap());
        let mut names: Vec<String> = names.collect();
        names.sort();
        names
    }

    fn assert_as_before(directory: &TempDir, [a, b, ..]: &[PathBuf; 4]) {
        assert_eq!(fs::read_to_string(a).unwrap(), "A");
        assert_eq!(fs::read_to_string(b).unwrap(), "B");
        let mut entries = entries_of(directory);
        // A directory that was made for a new file does no harm
        entries.retain(|name| name != "New");
        assert_eq!(entries, ["A.elm", "B.elm", "C"]);
    }

    #[test]
    fn files_are_written_together_or_not_at_all() {
        let (directory, paths) = sources();
        let [a, b, c, d] = &paths;
        let all = || {
            [
                new_text(a, Some("A"), "a"),
                new_text(d, None, "d"),
                new_text(b, Some("B"), "b"),
            ]
        };
        let below_a_file = new_text(&c.join("E.elm"), None, "e");
        let files: Vec<NewText> = all().into_iter().chain([below_a_file]).collect();
        let refused = write_all(&files, || Ok(())).unwrap_err().to_string();
        let start = format!(
            "Cannot write {}, so no file was changed. ",
            c.join("E.elm").display()
        );
        assert!(refused.starts_with(&start), "{refused}");
        assert_as_before(&directory, &paths);

        let given_up = Failure::from("The call was cancelled");
        assert_eq!(write_all(&all(), || Err(given_up.clone())), Err(given_up));
        assert_as_before(&directory, &paths);

        write_all(&all(), || Ok(())).unwrap();
        for (path, text) in [(a, "a"), (b, "b"), (d, "d")] {
            assert_eq!(fs::read_to_string(path).unwrap(), text);
        }
        assert_eq!(entries_of(&directory), ["A.elm", "B.elm", "C", "New"]);
    }

    #[test]
    fn what_somebody_else_wrote_meanwhile_is_not_written_over() {
        let (directory, paths) = sources();
        let [a, b, c, _] = &paths;
        let gone = directory.path().join("Gone.elm");
        // B is another one, C is there by now, and the last one is not there any more
        for other in [
            new_text(b, Some("Z"), "b"),
            new_text(c, None, "c"),
            new_text(&gone, Some("G"), "g"),
        ] {
            let path = other.path.clone();
            let files = [new_text(a, Some("A"), "a"), other];
            let told = write_all(&files, || Ok(())).unwrap_err();
            let reason = "in the meantime. Repeat the call.";
            let said = format!(
                "No file was changed: somebody else wrote {} {reason}",
                path.display()
            );
            assert_eq!(told, Failure::FilesChanged(said));
            assert_as_before(&directory, &paths);
        }
        assert_eq!(check_current(&[new_text(a, Some("A"), "a")]), Ok(()));
    }

    #[cfg(unix)]
    #[test]
    fn a_file_stays_what_it_is_beside_its_text() {
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
        let (directory, [a, b, ..]) = sources();
        let [link, second] = ["Link.elm", "Second.elm"].map(|name| directory.path().join(name));
        symlink("A.elm", &link).unwrap();
        fs::hard_link(&b, &second).unwrap();
        fs::set_permissions(&a, fs::Permissions::from_mode(0o640)).unwrap();
        let before = a.metadata().unwrap().ino();
        let files = [
            new_text(&link, Some("A"), "a"),
            new_text(&b, Some("B"), "b"),
        ];
        write_all(&files, || Ok(())).unwrap();
        assert!(link.is_symlink());
        assert_eq!(fs::read_to_string(&a).unwrap(), "a");
        let after = a.metadata().unwrap();
        assert_eq!(after.permissions().mode() & 0o777, 0o640);
        // Whoever reads it meanwhile has the old one or the new one whole
        assert_ne!(after.ino(), before);
        assert_eq!(fs::read_to_string(&second).unwrap(), "b");

        // A directory that takes no other file
        let mode = |mode| fs::set_permissions(directory.path(), fs::Permissions::from_mode(mode));
        mode(0o555).unwrap();
        let written = write_all(&[new_text(&a, Some("a"), "again")], || Ok(()));
        mode(0o755).unwrap();
        written.unwrap();
        assert_eq!(fs::read_to_string(&a).unwrap(), "again");
        assert_eq!(entries_of(&directory).len(), 5);
    }
}
