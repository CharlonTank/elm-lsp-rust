//! The tools that give a file another place, or another layout

use serde::Deserialize;
use std::ffi::OsStr;
use std::fmt::Display;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::shape::{Field, Shape};
use super::work::{Opened, Work};
use super::{elm_file, Tool};
use crate::failure::{refused, Failure, Outcome};
use crate::files;
use crate::programs::elm_format;
use crate::system::hold;
use crate::workspace::{FileOperationResult, Workspace};
use crate::writing::{check_current, Made, NewText};

/// Move a file to where the index has worked out that it goes, with the edits of its
/// module line and of every import. `verb` and `done` are the words of the answer, as
/// in "rename" and "Renamed".
fn relocate(
    work: &Work,
    file: &Opened,
    found: Outcome<FileOperationResult>,
    (verb, done): (&str, &str),
) -> Outcome<String> {
    let found = found.map_err(|error| format!("Error: {error}"))?;
    let (from, to) = (Path::new(&found.old_path), Path::new(&found.new_path));
    let cannot = |reason: &dyn Display| refused(format!("Cannot {verb} file: {reason}"));
    // The file itself moves last, after the edits. Whether it can is found out now,
    // while nothing has changed.
    files::check_relocatable(from, to, verb)?;
    let _change = work.service.changes.begin();
    // An empty file holds the new name until then, as the move takes the place of any other
    let holder = match Made::with(to, "") {
        Ok(holder) => Some(holder),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            if files::is_another_entry(to, from) {
                return cannot(&format!("{} already exists", found.new_path));
            }
            // On a file system that ignores case, the file itself has that name
            None
        }
        Err(error) => return cannot(&error),
    };
    let applied = work.apply(&file.project, &found.changes)?;
    let moved = fs::rename(from, to).or_else(|error| match error.kind() {
        ErrorKind::CrossesDevices => fs::copy(from, to).and_then(|_| fs::remove_file(from)),
        _ => Err(error),
    });
    if let Err(error) = moved {
        return refused(format!(
            "Applied {} edit(s) but failed to {verb} file: {error}\nPlease manually {verb} {} to {}",
            applied.edits(),
            found.old_path,
            found.new_path
        ));
    }
    if let Some(holder) = holder {
        holder.keep();
    }
    let moved = |index: &mut Workspace| index.notify_file_renamed(from, to);
    // What the index could not take in, the next call reads
    let _ = file.project.change_index(moved);
    Ok(format!(
        "{done} {} to {}\n- {done} file: {} → {}\n- Updated module declaration\n- Updated {} import(s) in {} file(s)",
        found.old_module_name,
        found.new_module_name,
        found.old_path,
        found.new_path,
        found.files_updated,
        applied.count()
    ))
}

#[derive(Deserialize)]
struct RenameFile {
    file_path: String,
    new_name: String,
}

pub(super) fn rename_file() -> Tool {
    let run = |work: &Work,
               RenameFile {
                   file_path,
                   new_name,
               }: RenameFile| {
        if !new_name.ends_with(".elm") {
            return refused("New name must end with .elm");
        }
        // The file stays in its directory. A path here could also lead out of the project.
        if Path::new(&new_name).file_name() != Some(OsStr::new(&new_name)) {
            return refused("New name must be a file name without a directory. move_file moves a file to another directory.");
        }
        let file = work.open_any(&file_path)?;
        let index = |index: &Workspace| index.rename_file(&file.uri, &new_name);
        let found = file.project.index(index)?;
        relocate(work, &file, found, ("rename", "Renamed"))
    };
    let input = vec![
        elm_file("Path to the Elm file to rename"),
        Field::new(
            "new_name",
            Shape::Text,
            "New filename (just the name, e.g., \"NewName.elm\")",
        ),
    ];
    Tool::new(
        "elm_rename_file",
        "Rename an Elm file and update its module declaration + all imports across the project, and its name in the exposed-modules of a package's elm.json",
        input,
        run,
    )
}

#[derive(Deserialize)]
struct MoveFile {
    file_path: String,
    target_path: String,
}

pub(super) fn move_file() -> Tool {
    let run = |work: &Work,
               MoveFile {
                   file_path,
                   target_path,
               }: MoveFile| {
        if !target_path.ends_with(".elm") {
            return refused("Target path must end with .elm");
        }
        // A relative target starts at the root of the project, unlike every other
        // path, so that "src/Utils/Helper.elm" means the same wherever the server was
        // started. One with ".." in it, or through a linked directory, could lead out
        // of the project.
        let (_, root) = files::located(&file_path)?;
        let given = files::absolute(root.join(&target_path));
        // The directories on the way are spelled as the disk has them, so that
        // "src/API" names the module Api where the directory is src/Api. The name of
        // the file itself is the caller's to choose.
        let target = match (given.parent(), given.file_name()) {
            (Some(directory), Some(name)) => files::as_spelled(directory).join(name),
            _ => given,
        };
        files::check_in_project(&target, &root)?;
        let file = work.open_any(&file_path)?;
        let target = target.to_string_lossy();
        let index = |index: &Workspace| index.move_file(&file.uri, &target);
        let found = file.project.index(index)?;
        relocate(work, &file, found, ("move", "Moved"))
    };
    let input = vec![
        elm_file("Path to the Elm file to move"),
        Field::new(
            "target_path",
            Shape::Text,
            "Where the file goes: an absolute path, or one relative to the project root, the directory with elm.json (e.g., \"src/Utils/Helper.elm\")",
        ),
    ];
    Tool::new(
        "elm_move_file",
        "Move an Elm file to a new location and update its module declaration + all imports across the project, and its name in the exposed-modules of a package's elm.json",
        input,
        run,
    )
}

#[derive(Deserialize)]
struct Moved {
    old_path: String,
    new_path: String,
}

pub(super) fn notify_file_changed() -> Tool {
    let run = |work: &Work, Moved { old_path, new_path }: Moved| {
        let spelled = |path: &str| files::as_spelled(&files::absolute(path));
        let (from, to): (PathBuf, PathBuf) = (spelled(&old_path), spelled(&new_path));
        let Some(root) = files::project_of(&to).or_else(|| files::project_of(&from)) else {
            return files::no_project(&to);
        };
        let project = work.project(&root)?;
        let moved = |index: &mut Workspace| index.notify_file_renamed(&from, &to);
        match project.change_index(moved) {
            Some(Ok(())) => Ok(format!("The index knows that {old_path} is {new_path} now")),
            Some(Err(error)) => refused(format!("Error: {error}")),
            None => refused("Error: the project has no index"),
        }
    };
    let input = vec![
        Field::new("old_path", Shape::Text, "Original file path"),
        Field::new("new_path", Shape::Text, "New file path"),
    ];
    Tool::new(
        "elm_notify_file_changed",
        "Tell the index that a file was renamed or moved by other means than these tools",
        input,
        run,
    )
    .that_reads()
}

#[derive(Deserialize)]
struct Format {
    file_path: String,
}

pub(super) fn format_file() -> Tool {
    let run = |work: &Work, Format { file_path }: Format| {
        // elm-format formats every Elm file below a directory, and needs no project for
        // a file. It gets an absolute path, which it cannot read as an option.
        let path = files::existing_file(&file_path)?;
        if path.extension().is_none_or(|ending| ending != "elm") {
            return refused(format!(
                "Cannot format {}: the name of an Elm file ends in .elm",
                path.display()
            ));
        }
        let directory = path.parent().unwrap_or(&path);
        let programs = work.service.programs_of(directory);
        let before = fs::read_to_string(&path);
        let before = before.map_err(|error| format!("Cannot read {}: {error}", path.display()))?;
        let formatted = elm_format(&programs, &before).map_err(|error| {
            let name = path.to_string_lossy();
            Failure::from(error.to_string().replace("<STDIN>", &name))
        })?;
        let said = format!("Successfully formatted {}", path.display());
        let held = hold([directory], true);
        let file = NewText {
            path,
            before: Some(before.into()),
            text: formatted.into(),
        };
        match file.is_change() {
            true => work.put_on_disk(&[file], &held)?,
            // It has that layout, unless somebody else wrote it a moment ago
            false => check_current(&[file])?,
        }
        Ok(said)
    };
    let input = vec![elm_file("Path to the Elm file")];
    let about = "Format an Elm file using elm-format";
    Tool::new("elm_format", about, input, run)
}
