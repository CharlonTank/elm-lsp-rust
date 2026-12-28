//! Files and directories that cannot be read or written: a tool says which one it is and leaves
//! the whole project as it was, and does what it is asked for once it can

use serde_json::json;
use std::fs::{self, File, FileTimes, Permissions};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::support::{as_root, assert_holds, assert_lines, Answer, Client, Dir};

const MAIN: &str = "src/Main.elm";
const UTILS: &str = "src/Utils.elm";

/// Bytes that are no text
const NO_TEXT: [u8; 2] = [0xff, 0xfe];

/// Other permissions of a file or a directory, for as long as this is there. A test that fails
/// gives them back too, or its project could not be removed.
struct Allowed {
    path: PathBuf,
    before: Permissions,
}

impl Allowed {
    fn only(mode: u32, path: impl AsRef<Path>) -> Self {
        let path = path.as_ref().to_path_buf();
        let before = fs::metadata(&path).unwrap().permissions();
        fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
        Self { path, before }
    }
}

impl Drop for Allowed {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, self.before.clone());
    }
}

/// Check that a tool refuses to do something, and how its reason begins
#[track_caller]
fn assert_refused(answer: Answer, reason: &str) {
    let text = answer.refused();
    assert!(text.starts_with(reason), "{text}");
}

#[test]
fn a_file_outside_the_source_directories_stays_in_an_index_that_is_built_anew() {
    const CHECK: &str = "examples/UtilsTest.elm";
    let project = Dir::fixture();
    let client = Client::of(project.root());
    let text = "\
module UtilsTest exposing (loud)

import Utils exposing (formatName)


loud =
    formatName
";
    project.write(CHECK, text);
    let check = project.path(CHECK);
    let named = client.call("elm_symbols", json!({ "file_path": check }));
    named.done();

    // "elm install" writes elm.json again, and the server then builds its index anew. In
    // between the file is broken for a moment, and there is no index at all.
    let elm_json = project.read("elm.json");
    project.write("elm.json", "{");
    let utils = json!({ "file_path": project.path(UTILS) });
    let symbols_of_utils = || client.call("elm_symbols", utils.clone()).refused();
    symbols_of_utils();

    // The next two indexes find the file itself unreadable. Each says so, and neither forgets
    // the file.
    project.write(CHECK, NO_TEXT);
    for ending in ["\n", "\n\n"] {
        project.write("elm.json", format!("{elm_json}{ending}"));
        assert_holds(&symbols_of_utils(), &check);
    }
    project.write(CHECK, text);
    project.write("elm.json", elm_json);

    let renamed = client.rename_format_name(project.root(), "formatName", "shout");
    assert_holds(&renamed.done(), "Applied 8 edit(s) in 3 file(s)");
    assert_eq!(project.read(CHECK), text.replace("formatName", "shout"));
}

#[test]
fn while_elm_json_cannot_be_read_every_tool_says_so() {
    let project = Dir::fixture();
    let sound = project.read("elm.json");
    let (elm_json, utils) = (project.path("elm.json"), project.path(UTILS));
    let place = json!({ "file_path": utils, "line": 6, "character": 0 });
    let unread = format!("Cannot read {elm_json}: ");

    // Broken before the server starts, so it starts without an index
    let without_end = sound.trim_end().strip_suffix('}').unwrap();
    project.write("elm.json", format!("{without_end},}}"));
    let client = Client::of(project.root());
    let uses_of_format_name = || client.call("elm_references", place.clone());
    assert_refused(uses_of_format_name(), &unread);

    // The index is built once it can be
    project.write("elm.json", &sound);
    let found = uses_of_format_name().done();
    assert_holds(&found, "src/Main.elm");

    // Broken again while the server is running
    project.write("elm.json", "{");
    let refused = uses_of_format_name();
    // The compiler answers such an elm.json with an internal error
    let built = client.call("elm_diagnostics", json!({ "file_path": utils }));
    assert_eq!(built, refused);
    assert_refused(refused, &unread);
    // There and not readable as text is no missing elm.json, whose modules would be looked for
    // in src
    project.write("elm.json", NO_TEXT);
    assert_eq!(
        uses_of_format_name().refused(),
        format!("{unread}stream did not contain valid UTF-8.")
    );
    project.write("elm.json", &sound);
    assert_eq!(uses_of_format_name().done(), found);
}

#[test]
fn while_a_source_file_cannot_be_read_every_tool_that_goes_by_the_index_says_so() {
    let project = Dir::fixture();
    let main = project.root().join(MAIN);
    let text = fs::read(&main).unwrap();
    let before = fs::metadata(&main).unwrap();
    let times = FileTimes::new()
        .set_accessed(before.accessed().unwrap())
        .set_modified(before.modified().unwrap());
    // Nothing about the file tells that it changed: it has the length and the date that it had
    let write_unnoticed = |bytes: &[u8]| {
        assert_eq!(bytes.len(), text.len());
        fs::write(&main, bytes).unwrap();
        let file = File::options().write(true).open(&main).unwrap();
        file.set_times(times).unwrap();
    };
    let unread = format!(
        "Cannot read {}: stream did not contain valid UTF-8.",
        main.display()
    );

    // Not text when the server starts. A file without read permission fails the same way.
    write_unnoticed(&vec![0xff; text.len()]);
    let client = Client::of(project.root());
    let rename = |from: &str, to: &str| client.rename_format_name(project.root(), from, to);
    assert_eq!(rename("formatName", "shout").refused(), unread);
    assert_lines(&project.read(UTILS), "formatName name =");

    // The file is indexed once it can be read, for it never was
    write_unnoticed(&text);
    let renamed = rename("formatName", "shout").done();
    assert_holds(&renamed, "Applied 6 edit(s) in 2 file(s)");
    assert_holds(&project.read(MAIN), "shout model.user.name");

    // Unreadable later on
    fs::write(&main, [0xff]).unwrap();
    assert_eq!(rename("shout", "formatName").refused(), unread);
}

#[test]
fn while_a_directory_of_sources_cannot_be_listed_every_tool_that_goes_by_the_index_says_so() {
    if as_root() {
        return;
    }
    let project = Dir::fixture();
    project.write(
        "src/Hidden/Deep.elm",
        "\
module Hidden.Deep exposing (loud)

import Utils exposing (formatName)


loud =
    formatName
",
    );
    let hidden = project.path("src/Hidden");
    let unread = format!("Cannot read {hidden}: Permission denied (os error 13).");

    // Closed when the server starts
    let closed = Allowed::only(0o000, &hidden);
    let client = Client::of(project.root());
    let rename = |from: &str, to: &str| client.rename_format_name(project.root(), from, to);
    assert_eq!(rename("formatName", "shout").refused(), unread);
    assert_lines(&project.read(UTILS), "formatName name =");

    drop(closed);
    rename("formatName", "shout").done();
    assert_lines(&project.read("src/Hidden/Deep.elm"), "    shout");

    // Closed later on. A rename that left the module in it as it was would break the build.
    let _closed = Allowed::only(0o000, &hidden);
    assert_eq!(rename("shout", "formatName").refused(), unread);
}

#[test]
fn a_function_is_moved_to_all_of_its_files_or_to_none() {
    if as_root() {
        return;
    }
    let project = Dir::fixture();
    // Outside the source directories, where the index does not look and the move does
    project.write("examples/Locked.elm", "module Locked exposing (..)\n");
    let client = Client::of(project.root());
    let before = project.sources();
    let move_to = |target: &str| client.move_format_name(project.root(), target);

    let locked = project.path("examples/Locked.elm");
    let closed = Allowed::only(0o000, &locked);
    let reason = format!("Cannot read {locked}, so no file was changed. ");
    assert_refused(move_to("Types.elm"), &reason);
    assert_eq!(project.sources(), before);
    drop(closed);

    // Main.elm imports the function, so the move has to write it
    let main = project.path(MAIN);
    let closed = Allowed::only(0o444, &main);
    let reason = format!("Cannot write {main}, so no file was changed. ");
    assert_refused(move_to("Types.elm"), &reason);
    assert_eq!(project.sources(), before);
    drop(closed);

    // The new module would go into a directory that takes no file, or into a new one in it
    let full = project.root().join("src/Full");
    fs::create_dir(&full).unwrap();
    let _closed = Allowed::only(0o555, &full);
    for target in ["Full/Text.elm", "Full/Deep/Text.elm"] {
        let path = project.path(&format!("src/{target}"));
        let reason = format!("Cannot write {path}, so no file was changed. ");
        assert_refused(move_to(target), &reason);
        assert_eq!(project.sources(), before);
    }

    move_to("Types.elm").done();
    assert_lines(
        &project.read(MAIN),
        "import Types exposing (User, defaultUser, formatName)",
    );
}

#[test]
fn a_rename_changes_no_file_while_one_of_them_cannot_be_written() {
    if as_root() {
        return;
    }
    for read_only in [MAIN, UTILS] {
        let project = Dir::fixture();
        let client = Client::of(project.root());
        let before = project.sources();
        let rename = || client.rename_format_name(project.root(), "formatName", "shout");

        // The rename edits both files. Whichever it would write first, the other must not be
        // left changed.
        let path = project.path(read_only);
        let closed = Allowed::only(0o444, &path);
        let reason = format!("Cannot write {path}, so no file was changed. ");
        assert_refused(rename(), &reason);
        assert_eq!(project.sources(), before);

        drop(closed);
        assert_holds(&rename().done(), "Applied 6 edit(s) in 2 file(s)");
    }
}

#[test]
fn a_function_is_not_moved_while_a_file_that_may_import_it_is_out_of_reach() {
    if as_root() {
        return;
    }
    let (project, elsewhere) = (Dir::fixture(), Dir::new());
    // The move looks at every Elm file below the project's root, also outside the source
    // directories. This one is a link to a file in a directory that cannot be entered.
    elsewhere.write(
        "vault/Linked.elm",
        "module Linked exposing (..)\n\nimport Utils exposing (formatName)\n",
    );
    let linked = project.path("examples/Linked.elm");
    fs::create_dir(project.root().join("examples")).unwrap();
    symlink(elsewhere.path("vault/Linked.elm"), &linked).unwrap();
    let client = Client::of(project.root());
    let before = project.sources();

    let _closed = Allowed::only(0o000, elsewhere.path("vault"));
    let moved = client.move_format_name(project.root(), "Types.elm");
    let reason = format!("Cannot read {linked}, so no file was changed. ");
    assert_refused(moved, &reason);
    assert_eq!(project.sources(), before);
}

#[test]
fn a_file_is_moved_together_with_its_edits_or_not_at_all() {
    if as_root() {
        return;
    }
    let project = Dir::fixture();
    let client = Client::of(project.root());
    let before = project.sources();

    // The Elm files can be written. The directory takes no new entry and gives none up.
    let (src, utils) = (project.path("src"), project.path(UTILS));
    let _closed = Allowed::only(0o555, &src);
    let because = format!("nothing can be changed in {src}, so no file was changed. ");
    let renamed = client.rename_file(&utils, "Helpers.elm");
    assert_refused(renamed, &format!("Cannot rename file: {because}"));
    let moved = client.move_file(&utils, "src/Deep/Down/Utils.elm");
    assert_refused(moved, &format!("Cannot move file: {because}"));
    assert_eq!(project.sources(), before);
}
