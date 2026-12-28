//! Finding the Elm project that a file belongs to, and writing its files

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use walkdir::{DirEntry, WalkDir};

use crate::failure::{refused, Outcome};
use crate::paths::{as_spelled_on_disk, normalized, resolved_from, says_nothing_is_there};
use crate::system::{may_change, reason_of};
use crate::text::code::is_upper_name;

/// A path from the root of the file system on, without "." and ".." in it. A
/// relative one starts at the working directory.
pub(crate) fn absolute(path: impl AsRef<Path>) -> PathBuf {
    let from = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    normalized(&from.join(path))
}

/// A path with every part of it that exists spelled as the disk spells it. A
/// file system that ignores letter case takes src/utils.elm for src/Utils.elm,
/// and the index knows a file by one spelling. A link on the way keeps its place
/// in the path and its own name. What is not there yet, as in the target of a
/// move, stays as it is written.
pub(crate) fn as_spelled(path: &Path) -> PathBuf {
    as_spelled_on_disk(path, Path::new("/"))
}

/// The nearest directory above a file that holds an elm.json
pub(crate) fn project_of(file: &Path) -> Option<PathBuf> {
    let file = absolute(file);
    let mut above = file.ancestors().skip(1);
    let project = above.find(|directory| directory.join("elm.json").exists())?;
    project.parent().map(|_| project.to_path_buf())
}

/// The path of a file that is there
pub(crate) fn existing_file(given: impl AsRef<Path>) -> Outcome<PathBuf> {
    let path = absolute(given);
    let because = match fs::metadata(&path) {
        Ok(found) if found.is_file() => return Ok(path),
        Ok(_) => "it is not a file".to_string(),
        Err(error) if says_nothing_is_there(&error) => "it does not exist".to_string(),
        // Such as a directory above it without search permission, or a link to itself
        Err(error) => reason_of(&error),
    };
    refused(format!("Cannot read {}: {because}", path.display()))
}

/// The path in the message shows the caller how a relative path was resolved
pub(crate) fn no_project<T>(path: &Path) -> Outcome<T> {
    refused(format!(
        "No elm.json found in the parent directories of {}",
        path.display()
    ))
}

/// The path of a file that is there, and the root of the project that contains it
pub(crate) fn located(given: impl AsRef<Path>) -> Outcome<(PathBuf, PathBuf)> {
    let path = as_spelled(&existing_file(given)?);
    match project_of(&path) {
        Some(root) => Ok((path, root)),
        None => no_project(&path),
    }
}

/// The directories that hold a project's files: its root, and the source
/// directories of its elm.json. One of those can lie outside of the root, as
/// "../shared" does in a repository of several applications.
pub(crate) fn directories_of(root: &Path) -> Vec<PathBuf> {
    let root = absolute(root);
    // An elm.json that cannot be read is reported where the index is built. The
    // root is all there is to go by.
    let listed = fs::read_to_string(root.join("elm.json")).ok();
    let listed = listed.and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
    let listed = listed
        .as_ref()
        .and_then(|it| it["source-directories"].as_array());
    let listed = listed.into_iter().flatten().filter_map(|it| it.as_str());
    let listed: Vec<PathBuf> = listed
        .map(|directory| as_spelled(&resolved_from(&root, Path::new(directory))))
        .collect();
    [vec![root], listed].concat()
}

/// What lies below a directory of sources, found the way the compiler finds a module: a
/// link counts as the file or the directory that it leads to. `is_entered` can leave out
/// some of it.
pub(crate) fn below<'f>(
    directory: &Path,
    is_entered: impl Fn(&DirEntry) -> bool + 'f,
) -> impl Iterator<Item = Result<DirEntry, walkdir::Error>> + 'f {
    // No part of a module's name starts with a dot, so nothing that does is a module or
    // leads to one. macOS keeps ._Main.elm beside Main.elm on a volume without extended
    // attributes, and it is no text. A link can lead to much that is no source, so its own
    // name has to be one that leads to a module.
    let may_lead_to_one = |path: &Path, is_link: bool| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        !name.starts_with('.') && (!is_link || is_upper_name(&name) || name.ends_with(".elm"))
    };
    // What a link has that leads to a directory above it is found without that link
    let leads_back = |entry: &DirEntry| {
        let to = entry.path().canonicalize();
        let from = entry.path().parent().map(Path::canonicalize);
        let ends = to.ok().zip(from.and_then(Result::ok));
        ends.is_some_and(|(to, from)| from.starts_with(to))
    };
    let walk = WalkDir::new(directory).follow_links(true).into_iter();
    let walk = walk.filter_entry(move |entry| {
        entry.depth() == 0
            || may_lead_to_one(entry.path(), entry.path_is_symlink())
                && is_entered(entry)
                && !(entry.path_is_symlink() && leads_back(entry))
    });
    walk.filter(move |entry| match entry {
        Ok(_) => true,
        // Links that lead back only together
        Err(error) if error.loop_ancestor().is_some() => false,
        Err(error) if error.depth() == 0 => true,
        Err(error) => error
            .path()
            .is_none_or(|path| may_lead_to_one(path, path.is_symlink())),
    })
}

/// The real place of a path whose last parts may not exist yet: links in the
/// part that exists are followed
fn real_place(path: &Path) -> PathBuf {
    let known = path
        .ancestors()
        .find_map(|above| Some((above, above.canonicalize().ok()?)));
    known.map_or(path.to_path_buf(), |(above, real)| {
        path.strip_prefix(above)
            .map_or(real.clone(), |rest| real.join(rest))
    })
}

/// Refuse a path that does not lie in the project, both as it is spelled and
/// where it really is. A directory in the project can be a link to one outside
/// of it, and a file that is moved "into" it would leave the project.
pub(crate) fn check_in_project(path: &Path, root: &Path) -> Outcome<()> {
    let directories = directories_of(root);
    let (path, root) = (absolute(path), absolute(root));
    if !directories
        .iter()
        .any(|directory| path.starts_with(directory))
    {
        return refused(format!(
            "Path {} is outside workspace {}",
            path.display(),
            root.display()
        ));
    }
    let real = real_place(&path);
    if directories
        .iter()
        .any(|directory| real.starts_with(real_place(directory)))
    {
        return Ok(());
    }
    refused(format!(
        "Path {} leads out of workspace {}, through a link to {}",
        path.display(),
        root.display(),
        real.display()
    ))
}

/// The Elm file of a project that is given by its path, as "src/Page/Home.elm",
/// or by its module, as "Page.Home"
pub(crate) fn source_file_of(place: &str, root: &Path) -> Outcome<PathBuf> {
    let is_path = place.ends_with(".elm");
    let file = match is_path {
        true => place.to_string(),
        false => format!("{}.elm", place.replace('.', "/")),
    };
    let directories = directories_of(root).into_iter();
    let mut paths = directories.map(|directory| normalized(&directory.join(&file)));
    let Some(path) = paths.find(|path| path.is_file()) else {
        return refused(match is_path {
            true => format!("There is no file {place}"),
            false => format!("The project has no module {place}"),
        });
    };
    check_in_project(&path, root)?;
    Ok(path)
}

/// Whether a file lies under Evergreen, where Lamdera keeps the types of the
/// versions that are deployed and the migrations between them
pub(crate) fn is_evergreen(path: &Path) -> bool {
    path.iter().any(|part| part == "Evergreen")
}

/// Whether a file holds the types of a deployed version. The migrations beside
/// those are there to be written.
fn is_deployed(path: &Path) -> bool {
    let parts: Vec<_> = path.iter().collect();
    let mut pairs = parts.windows(2);
    pairs.any(|pair| pair[0] == "Evergreen" && pair[1] != "Migrate")
}

/// The directory that a new file goes into, or the nearest above that is there already
fn standing_directory(path: &Path) -> &Path {
    let mut above = path.ancestors().skip(1);
    above.find(|directory| directory.exists()).unwrap_or(path)
}

/// Refuse to write files where one of them cannot be, before the first is
/// written: a call that stops after that leaves a project that does not compile.
/// Beside the path of each is whether the change makes it. Lamdera compares the types of
/// the deployed versions with what is deployed, so they stay as they are.
pub(crate) fn check_writable<'p>(files: impl IntoIterator<Item = (&'p Path, bool)>) -> Outcome<()> {
    for (path, is_new) in files {
        if is_deployed(path) {
            return refused(format!(
                "The change reaches {}, which belongs to a deployed version, so no file was changed.",
                path.display()
            ));
        }
        let may = match is_new {
            // A file in the place of the directory is none
            true => match standing_directory(path) {
                directory if directory.is_dir() => may_change(directory),
                _ => Err(io::Error::from(io::ErrorKind::NotADirectory)),
            },
            false => may_change(path),
        };
        if let Err(error) = may {
            return refused(format!(
                "Cannot write {}, so no file was changed. {error}",
                path.display()
            ));
        }
    }
    Ok(())
}

/// Refuse to take an entry out of a directory and put it into another where that
/// cannot be done. Both need the permission to change the directory. The target
/// directory may not exist yet, and then its nearest ancestor that does has to
/// take a new entry.
pub(crate) fn check_relocatable(from: &Path, to: &Path, verb: &str) -> Outcome<()> {
    let source = from.parent().unwrap_or(from);
    for directory in [source, standing_directory(to)] {
        let may = match directory.metadata() {
            Ok(found) if !found.is_dir() => Err(io::Error::other("it is not a directory")),
            Ok(_) => may_change(directory),
            Err(error) => Err(error),
        };
        if let Err(error) = may {
            return refused(format!(
                "Cannot {verb} file: nothing can be changed in {}, so no file was changed. {error}",
                directory.display()
            ));
        }
    }
    Ok(())
}

/// Whether something is at `path` that is not the entry at `original`. On a file
/// system that ignores case, Api.elm and API.elm name one file, and renaming it
/// from one spelling to the other has to stay possible: the disk spells the two
/// alike. Two links to one file are two entries, and so are two names of one
/// file. Neither may take the place of the other.
pub(crate) fn is_another_entry(path: &Path, original: &Path) -> bool {
    path.symlink_metadata().is_ok() && as_spelled(path) != as_spelled(original)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{real_place, write};
    use tempfile::TempDir;

    /// A directory with these files, by its real place
    fn directory(files: &[(&str, &str)]) -> (TempDir, PathBuf) {
        let directory = TempDir::new().unwrap();
        let place = real_place(directory.path());
        for (name, text) in files {
            write(&place.join(name), text);
        }
        (directory, place)
    }

    fn said<T: std::fmt::Debug>(outcome: Outcome<T>) -> String {
        outcome.unwrap_err().to_string()
    }

    #[test]
    fn a_file_belongs_to_the_nearest_project_above_it() {
        let (_keep, at) = directory(&[
            ("elm.json", "{}"),
            ("src/A.elm", ""),
            ("inner/elm.json", "{}"),
            ("inner/src/B.elm", ""),
        ]);
        assert_eq!(project_of(&at.join("src/A.elm")), Some(at.clone()));
        assert_eq!(
            project_of(&at.join("inner/src/B.elm")),
            Some(at.join("inner"))
        );
        assert_eq!(
            project_of(&at.join("inner/new/../C.elm")),
            Some(at.join("inner"))
        );
        assert_eq!(project_of(Path::new("/A.elm")), None);
        assert_eq!(
            located(at.join("src/A.elm")),
            Ok((at.join("src/A.elm"), at.clone()))
        );
        let missing = normalized(&at.join("src/None.elm"));
        assert_eq!(
            said(located(&missing)),
            format!("Cannot read {}: it does not exist", missing.display())
        );
        assert_eq!(
            said(existing_file(at.join("src"))),
            format!("Cannot read {}: it is not a file", at.join("src").display())
        );
    }

    #[test]
    fn a_path_leaves_the_project_by_its_text_or_through_a_link() {
        let (_keep, at) = directory(&[
            (
                "app/elm.json",
                r#"{ "source-directories": ["src", "../shared/src"] }"#,
            ),
            ("app/src/A.elm", ""),
            ("shared/src/Page/B.elm", ""),
            ("elsewhere/C.elm", ""),
        ]);
        let app = at.join("app");
        let shared = at.join("shared/src");
        assert_eq!(
            directories_of(&app),
            [app.clone(), app.join("src"), shared.clone()]
        );
        assert_eq!(check_in_project(&app.join("src/New/D.elm"), &app), Ok(()));
        assert_eq!(check_in_project(&shared.join("D.elm"), &app), Ok(()));
        let outside = normalized(&at.join("elsewhere/D.elm"));
        assert_eq!(
            said(check_in_project(&outside, &app)),
            format!(
                "Path {} is outside workspace {}",
                outside.display(),
                app.display()
            )
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(at.join("elsewhere"), app.join("src/Link")).unwrap();
            let linked = app.join("src/Link/D.elm");
            assert_eq!(
                said(check_in_project(&linked, &app)),
                format!(
                    "Path {} leads out of workspace {}, through a link to {}",
                    linked.display(),
                    app.display(),
                    outside.display()
                )
            );
        }
        assert_eq!(
            source_file_of("Page.B", &app),
            Ok(shared.join("Page/B.elm"))
        );
        assert_eq!(source_file_of("src/A.elm", &app), Ok(app.join("src/A.elm")));
        assert_eq!(
            said(source_file_of("Page.C", &app)),
            "The project has no module Page.C"
        );
        assert_eq!(
            said(source_file_of("src/C.elm", &app)),
            "There is no file src/C.elm"
        );
    }

    #[test]
    fn a_file_that_cannot_be_written_is_told_before_any_is() {
        let (_keep, at) = directory(&[("src/A.elm", ""), ("src/B", "")]);
        let check = |name: &str, is_new: bool| {
            let path = at.join(name);
            check_writable([(path.as_path(), is_new)])
        };
        assert_eq!(check("src/A.elm", false), Ok(()));
        assert_eq!(check("src/New/Page/A.elm", true), Ok(()));
        assert!(said(check("src/None.elm", false)).contains("so no file was changed."));
        assert!(said(check("src/B/A.elm", true)).contains("Cannot write"));
        for (name, is_kept) in [
            ("src/Evergreen/V1/Types.elm", true),
            ("src/Evergreen/Migrate/V2.elm", false),
        ] {
            assert_eq!(check(name, true).is_err(), is_kept, "{name}");
        }
        assert_eq!(
            check_relocatable(&at.join("src/A.elm"), &at.join("src/X/Y/A.elm"), "move"),
            Ok(())
        );
        assert!(said(check_relocatable(
            &at.join("src/A.elm"),
            &at.join("src/B/A.elm"),
            "move"
        ))
        .contains("nothing can be changed in"));
    }

    #[cfg(unix)]
    #[test]
    fn an_entry_is_known_by_the_name_that_its_directory_lists() {
        let (_keep, at) = directory(&[("src/Api.elm", "")]);
        std::os::unix::fs::symlink(at.join("src/Api.elm"), at.join("src/Link.elm")).unwrap();
        assert_eq!(
            as_spelled(&at.join("src/Link.elm")),
            at.join("src/Link.elm")
        );
        assert_eq!(
            as_spelled(&at.join("src/new/X.elm")),
            at.join("src/new/X.elm")
        );
        assert!(is_another_entry(
            &at.join("src/Link.elm"),
            &at.join("src/Api.elm")
        ));
        assert!(!is_another_entry(
            &at.join("src/Api.elm"),
            &at.join("src/Api.elm")
        ));
        assert!(!is_another_entry(
            &at.join("src/None.elm"),
            &at.join("src/Api.elm")
        ));
    }
}
