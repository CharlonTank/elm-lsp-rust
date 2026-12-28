//! How a path names a file: what it says without its "." and "..", how the disk
//! spells it, and whether two paths lead to one file.

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

use crate::system::FileId;

/// The path without its "." and ".." parts, worked out from the text alone.
pub(crate) fn normalized(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                plain.pop();
            }
            other => plain.push(other.as_os_str()),
        }
    }
    plain
}

/// The place that `listed` names when it is read from the directory `from`,
/// without "." and ".." in it, so a file there has one name in the index.
/// ".." is read as the file system reads it, and as the compiler therefore
/// does: behind a link it is the directory above the one the link leads to,
/// where the text alone says it is the one the link lies in. With
/// home/app a link to data/app, "../shared" is data/shared.
pub(crate) fn resolved_from(from: &Path, listed: &Path) -> PathBuf {
    let mut place = from.to_path_buf();
    for component in listed.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if place.is_symlink() {
                    if let Ok(real) = place.canonicalize() {
                        place = real;
                    }
                }
                place.pop();
            }
            Component::Normal(part) => place.push(part),
            // A path that starts at the root of the file system leaves `from` behind
            start => place = PathBuf::from(start.as_os_str()),
        }
    }
    place
}

/// What tells a file from every other on this machine, however its path is
/// spelled. A link has one of its own, apart from the file it leads to.
/// `None` where nothing is at the path.
#[cfg(unix)]
fn identity_of(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    let entry = path.symlink_metadata().ok()?;
    Some((entry.dev(), entry.ino()))
}

/// The real path of a file is the same for all of its spellings
#[cfg(not(unix))]
fn identity_of(path: &Path) -> Option<FileId> {
    match path.symlink_metadata().ok()?.is_symlink() {
        true => Some(path.to_path_buf()),
        false => path.canonicalize().ok(),
    }
}

/// True when two paths name one file: they are one path, or two spellings of
/// it on a file system that ignores letter case, or the form an accent is
/// written in. A file is no copy of itself, whatever a client calls it.
pub(crate) fn is_same_file(one: &Path, other: &Path) -> bool {
    one == other || identity_of(one).is_some_and(|identity| identity_of(other) == Some(identity))
}

/// True when two paths are one, spelled in two ways. A file that a link leads to has two.
pub(crate) fn is_same_path(one: &Path, other: &Path) -> bool {
    let spelled = |path: &Path| as_spelled_on_disk(path, Path::new("/"));
    one == other || is_same_file(one, other) && spelled(one) == spelled(other)
}

/// `path` with its parts as the disk spells them, from where it leaves
/// `known`, a path that is spelled as its files are. A file system that
/// ignores case reads "SRC" in elm.json as the directory src, and the index
/// knows a file by one spelling, the one a client names it by.
pub(crate) fn as_spelled_on_disk(path: &Path, known: &Path) -> PathBuf {
    let shared = path
        .components()
        .zip(known.components())
        .take_while(|(ours, theirs)| ours == theirs)
        .count();
    let mut spelled: PathBuf = path.components().take(shared).collect();
    for component in path.components().skip(shared) {
        let part = component.as_os_str();
        let known = match component {
            Component::Normal(name) => name_on_disk(&spelled, name),
            // The root, and in front of it the drive on Windows
            _ => None,
        };
        spelled.push(known.as_deref().unwrap_or(part));
    }
    spelled
}

/// The name that the disk has for the entry it finds under `name`, or `None`
/// where nothing is found. The real path of an entry says that. That of a link
/// has the name of what it leads to, so the link's own name is read from the
/// directory it lies in.
fn name_on_disk(directory: &Path, name: &OsStr) -> Option<OsString> {
    let entry = directory.join(name);
    if entry.symlink_metadata().ok()?.is_symlink() {
        return name_listed_in(directory, name);
    }
    let real = entry.canonicalize().ok()?;
    real.file_name().map(OsStr::to_os_string)
}

/// The name that a directory lists for the entry it also finds under `name`,
/// another spelling of it. `None` where the directory lists `name` itself,
/// and where nothing is found under it: a file system that tells "SRC" from
/// "src" has no SRC to offer when it holds a src.
fn name_listed_in(directory: &Path, name: &OsStr) -> Option<OsString> {
    let wanted = identity_of(&directory.join(name))?;
    let mut listed = Vec::new();
    for entry in std::fs::read_dir(directory).ok()?.flatten() {
        if entry.file_name() == name {
            return None;
        }
        listed.push(entry.file_name());
    }
    let is_wanted =
        |other: &OsString| identity_of(&directory.join(other)).as_ref() == Some(&wanted);
    listed.into_iter().find(is_wanted)
}

/// Whether an error says that nothing is at a path: no entry of that name,
/// or a plain file where one of the directories on the way would have to be.
pub(crate) fn says_nothing_is_there(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}
