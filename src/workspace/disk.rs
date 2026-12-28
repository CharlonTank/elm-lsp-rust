//! The files of a project as they are on disk: which there are, which of them
//! differ from what the index has read, and which cannot be read.

use lsp_types::Url;
use std::collections::{BTreeMap, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::{is_evergreen, Workspace};
use crate::files::below as files_below;
use crate::paths::says_nothing_is_there;

/// Why a file is not there for the index to read.
pub(super) enum Absent {
    /// Nothing is at the path, or a link that leads nowhere
    Gone,
    /// Something is, and it cannot be looked at. Carries the reason.
    Hidden(String),
}

/// Look at a path the way a read of it would, following links: `Ok` when a
/// file is there. A missing permission on a directory above it must not pass
/// for a missing file, or the index would drop a module that is still there.
pub(super) fn file_at(path: &Path) -> Result<(), Absent> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(Absent::Gone),
        Err(e) if says_nothing_is_there(&e) => Err(Absent::Gone),
        Err(e) => Err(Absent::Hidden(e.to_string())),
    }
}

/// How a source file looked when the index last read it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct FileStamp {
    modified: SystemTime,
    len: u64,
    /// Whether the next change is sure to give the file another stamp
    is_settled: bool,
}

/// File systems round modification times, some to two seconds. A file that
/// changed more recently than this can change again without a new stamp, so
/// it is read again at the next look.
const UNSETTLED: Duration = Duration::from_secs(2);

impl FileStamp {
    /// The stamp of a file, or `None` where it cannot be looked at
    pub(super) fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        let modified = metadata.modified().ok()?;
        // A date well ahead of the clock is as far from the next write as one well behind it
        let is_settled = match modified.elapsed() {
            Ok(age) => age > UNSETTLED,
            Err(ahead) => ahead.duration() > UNSETTLED,
        };
        Some(FileStamp {
            modified,
            len: metadata.len(),
            is_settled,
        })
    }

    /// Whether a file that had the stamp `before` and has the stamp `now` is
    /// known to be the same. A fresh one may have changed unnoticed.
    fn unchanged(before: &Option<Self>, now: &Option<Self>) -> bool {
        now.is_some_and(|now| now.is_settled) && before == now
    }
}

/// The source files that differ on disk from what the index last read.
#[derive(Debug, Default, PartialEq)]
pub struct DiskChanges {
    /// New or modified
    pub changed: Vec<PathBuf>,
    /// Gone
    pub deleted: Vec<PathBuf>,
}

impl Workspace {
    /// The .elm files in the source directories. A Lamdera project's
    /// Evergreen snapshots are left out. What cannot be looked at is noted,
    /// because the answer is short of it.
    pub(super) fn source_files(&mut self) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut hidden = Vec::new();

        for source_dir in &self.source_dirs {
            for entry in files_below(source_dir, |_| true) {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        // What is not there has nothing to read, such as a
                        // source directory that is still to be generated, and what
                        // a link to nothing leads to
                        let io = e.io_error();
                        let missing = io.is_some_and(says_nothing_is_there);
                        if let (false, Some(path)) = (missing, e.path()) {
                            let reason = io.map_or_else(|| e.to_string(), |io| io.to_string());
                            hidden.push((path.to_path_buf(), reason));
                        }
                        continue;
                    }
                };
                let path = entry.path();

                if self.is_lamdera_project && is_evergreen(path) {
                    continue;
                }
                let is_elm = path.extension().is_some_and(|ext| ext == "elm");
                if !is_elm {
                    continue;
                }

                match file_at(path) {
                    Ok(()) => {
                        let path_buf = path.to_path_buf();
                        if seen.insert(path_buf.clone()) {
                            files.push(path_buf);
                        }
                    }
                    Err(Absent::Gone) => {}
                    Err(Absent::Hidden(reason)) => hidden.push((path.to_path_buf(), reason)),
                }
            }
        }

        self.hidden = hidden;
        files
    }

    /// Note that a source file could not be read. It gets no stamp, so the
    /// next comparison reports it again.
    pub fn mark_unreadable(&mut self, path: &Path, reason: String) {
        self.file_stamps.insert(path.to_path_buf(), None);
        self.unreadable.insert(path.to_path_buf(), reason);
    }

    /// Note that the index has a text of a file that the disk does not have.
    /// The next comparison goes back to the disk's.
    pub fn mark_unwritten(&mut self, path: &Path) {
        let stamp = self.file_stamps.entry(path.to_path_buf()).or_default();
        if let Some(stamp) = stamp {
            stamp.is_settled = false;
        }
    }

    /// Note that a source file was read after all.
    pub fn mark_read(&mut self, path: &Path) {
        self.unreadable.remove(path);
    }

    /// What is missing from the index, in one sentence, or `None` when every
    /// source file was read.
    pub fn unreadable_files(&self) -> Option<String> {
        // A file can be on both lists: hidden from the walk, and then not read
        let mut all: BTreeMap<&PathBuf, &String> = self.unreadable.iter().collect();
        all.extend(self.hidden.iter().map(|(path, reason)| (path, reason)));
        // A directory that cannot be listed speaks for the files in it
        let unread: Vec<(&PathBuf, &String)> = all
            .iter()
            .filter(|(path, _)| {
                !path
                    .ancestors()
                    .skip(1)
                    .any(|above| all.contains_key(&above.to_path_buf()))
            })
            .map(|(path, reason)| (*path, *reason))
            .collect();
        let (path, reason) = unread.first()?;
        let more = match unread.len() - 1 {
            0 => String::new(),
            1 => " One more file or directory cannot be read either.".to_string(),
            n => format!(" {} more files or directories cannot be read either.", n),
        };
        Some(format!(
            "Cannot read {}: {}.{}",
            path.display(),
            reason,
            more
        ))
    }

    /// How the files look now that the index answers for, and those that are gone
    fn look_at_files(&mut self) -> (HashMap<PathBuf, Option<FileStamp>>, Vec<PathBuf>) {
        let mut current: HashMap<PathBuf, Option<FileStamp>> = self
            .source_files()
            .into_iter()
            .map(|path| {
                let stamp = FileStamp::of(&path);
                (path, stamp)
            })
            .collect();

        // A file that the walk does not return is in the index once a document
        // was opened for it: a test or an Evergreen snapshot. It has no stamp
        // until the first comparison, which reads it for that reason. One that
        // could not be read is looked for again in the same way.
        let beyond: Vec<PathBuf> = self
            .modules
            .values()
            .map(|module| &module.path)
            .chain(self.unreadable.keys())
            .chain(self.displaced.keys())
            .filter(|path| !current.contains_key(*path))
            .cloned()
            .collect();
        let mut gone: Vec<PathBuf> = Vec::new();
        for path in beyond {
            match file_at(&path) {
                Ok(()) => {
                    let stamp = FileStamp::of(&path);
                    current.insert(path, stamp);
                }
                Err(Absent::Gone) => gone.push(path),
                // Still there, as far as anyone can tell. Without a stamp it
                // is read at this and every later comparison, and the failed
                // read is what the caller reports.
                Err(Absent::Hidden(_)) => {
                    current.insert(path, None);
                }
            }
        }
        (current, gone)
    }

    /// Compare the source files on disk with what the index last read, and
    /// remember how they look now. The caller brings the index up to date.
    pub fn take_disk_changes(&mut self) -> DiskChanges {
        self.spell_source_directories();
        let (current, gone) = self.look_at_files();
        let mut changes = DiskChanges::default();
        for (path, stamp) in &current {
            let known = self.file_stamps.get(path);
            if !known.is_some_and(|before| FileStamp::unchanged(before, stamp)) {
                changes.changed.push(path.clone());
            }
        }
        changes.deleted = self
            .file_stamps
            .keys()
            .filter(|path| !current.contains_key(*path))
            .cloned()
            .chain(gone)
            .collect();
        changes.changed.sort();
        changes.deleted.sort();
        changes.deleted.dedup();
        for path in &changes.deleted {
            self.unreadable.remove(path);
        }

        self.file_stamps = current;
        changes
    }

    /// What stands for the files and the elm.json as they are on disk. It is another one
    /// once one of them has changed, come or gone.
    pub fn disk_state(&mut self) -> String {
        let (now, _) = self.look_at_files();
        self.state_of(&now)
    }

    /// The same for the files as they were at the last comparison, which are those that the
    /// index knows. What came to the disk since is in no build that is made from it.
    pub fn known_state(&self) -> String {
        self.state_of(&self.file_stamps)
    }

    fn state_of(&self, stamps: &HashMap<PathBuf, Option<FileStamp>>) -> String {
        let elm_json = self.root_path.join("elm.json");
        let elm_json = (&elm_json, &FileStamp::of(&elm_json));
        // A file of a draft that the disk does not have is without a stamp
        let files = stamps.iter().chain([elm_json]);
        let files = files.filter_map(|(path, stamp)| {
            let stamp = stamp.as_ref()?;
            Some((path, stamp.modified, stamp.len))
        });
        let mut files: Vec<_> = files.collect();
        files.sort();
        let mut hasher = DefaultHasher::new();
        files.hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    }

    /// The indexed files that a walk of the source directories does not
    /// return, such as a test a document was opened for. One of them that
    /// could not be read is in no module, and neither is one whose module
    /// name another file took. Both are files of the index all the same: the
    /// index that is built after this one has to ask for them again.
    pub fn files_beyond_the_walk(&mut self) -> Vec<PathBuf> {
        let walked: std::collections::HashSet<PathBuf> = self.source_files().into_iter().collect();
        let mut beyond: Vec<PathBuf> = self
            .modules
            .values()
            .map(|module| &module.path)
            .chain(self.unreadable.keys())
            .chain(self.displaced.keys())
            .filter(|path| !walked.contains(*path))
            .cloned()
            .collect();
        beyond.sort();
        beyond.dedup();
        beyond
    }

    /// Index files that an earlier index held beyond its walk, so that
    /// building the index anew does not drop them. One that this index has
    /// from its own walk, or that is gone, is passed over.
    pub fn adopt(&mut self, paths: &[PathBuf]) {
        for path in paths {
            if self.module_at.contains_key(path) {
                continue;
            }
            match std::fs::read_to_string(path) {
                Ok(text) => {
                    if let Ok(uri) = Url::from_file_path(path) {
                        self.update_file(&uri, &text);
                    }
                }
                Err(e) if says_nothing_is_there(&e) => {}
                Err(e) => self.mark_unreadable(path, e.to_string()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{project, write_settled};
    use super::super::ExposingInfo;
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_disk_changes_are_new_modified_and_deleted_files() {
        let (temp_dir, mut workspace) = project(&[]);
        let a = temp_dir.path().join("src").join("A.elm");
        let b = temp_dir.path().join("src").join("B.elm");

        write_settled(&a, "module A exposing (..)\n");
        write_settled(&b, "module B exposing (..)\n");
        assert_eq!(
            workspace.take_disk_changes(),
            DiskChanges {
                changed: vec![a.clone(), b.clone()],
                deleted: vec![]
            }
        );
        assert_eq!(workspace.take_disk_changes(), DiskChanges::default());

        // Same length, later modification time
        write_settled(&a, "module A exposing (a)\n\n");
        write_settled(&a, "module A exposing (..)\n");
        fs::remove_file(&b).unwrap();
        assert_eq!(
            workspace.take_disk_changes(),
            DiskChanges {
                changed: vec![a],
                deleted: vec![b]
            }
        );
        assert_eq!(workspace.take_disk_changes(), DiskChanges::default());
    }

    #[test]
    fn a_text_that_is_not_written_goes_with_the_next_comparison() {
        let (temp_dir, mut workspace) = project(&[]);
        let [old, fresh] = ["Old", "Fresh"].map(|name| {
            let path = temp_dir.path().join("src").join(format!("{name}.elm"));
            write_settled(&path, &format!("module {name} exposing (..)\n"));
            path
        });
        workspace.take_disk_changes();
        assert_eq!(workspace.take_disk_changes(), DiskChanges::default());
        workspace.mark_unwritten(&old);
        assert_eq!(workspace.take_disk_changes().changed, [old]);
        // One that was written a moment ago can change again without another date
        fs::write(&fresh, "module Fresh exposing (a)\n").unwrap();
        for _ in 0..2 {
            assert_eq!(workspace.take_disk_changes().changed, [fresh.as_path()]);
        }
    }

    #[test]
    fn the_state_of_the_disk_is_another_one_after_each_change() {
        let (temp_dir, mut workspace) = project(&[]);
        let path = |name: &str| temp_dir.path().join("src").join(name);
        fs::write(path("A.elm"), "module A exposing (..)\n").unwrap();
        let mut states = vec![workspace.disk_state()];
        let mut look = |workspace: &mut Workspace| {
            let state = workspace.disk_state();
            assert_eq!(state, workspace.disk_state());
            assert!(!states.contains(&state));
            states.push(state);
        };
        fs::write(path("B.elm"), "module B exposing (..)\n").unwrap();
        look(&mut workspace);
        write_settled(&path("A.elm"), "module A exposing (..)\n");
        look(&mut workspace);
        fs::rename(path("B.elm"), path("C.elm")).unwrap();
        look(&mut workspace);
        fs::write(temp_dir.path().join("elm.json"), "{}").unwrap();
        look(&mut workspace);
        // The index knows of none of it before it is compared
        let known = workspace.known_state();
        assert_ne!(known, workspace.disk_state());
        workspace.take_disk_changes();
        assert_eq!(workspace.known_state(), workspace.disk_state());
        assert_ne!(workspace.known_state(), known);
        // A draft can have a file that the disk does not
        workspace.mark_unwritten(&path("New.elm"));
        assert_eq!(workspace.known_state(), workspace.disk_state());
    }

    #[test]
    fn test_an_indexed_file_outside_the_source_directories_is_compared_too() {
        let (temp_dir, mut workspace) = project(&[]);
        let a_test = temp_dir.path().join("examples").join("ATest.elm");
        let uri = Url::from_file_path(&a_test).unwrap();
        fs::create_dir(a_test.parent().unwrap()).unwrap();
        write_settled(&a_test, "module ATest exposing (..)\n");
        // The walk does not reach it
        assert_eq!(workspace.take_disk_changes(), DiskChanges::default());

        // A document was opened for it, with a text that the file may not hold any more
        workspace.update_file(&uri, "module ATest exposing (..)\n");
        let only_the_test = || DiskChanges {
            changed: vec![a_test.clone()],
            deleted: vec![],
        };
        assert_eq!(workspace.take_disk_changes(), only_the_test());
        assert_eq!(workspace.take_disk_changes(), DiskChanges::default());

        write_settled(&a_test, "module ATest exposing (a)\n");
        assert_eq!(workspace.take_disk_changes(), only_the_test());

        fs::remove_file(&a_test).unwrap();
        assert_eq!(
            workspace.take_disk_changes(),
            DiskChanges {
                changed: vec![],
                deleted: vec![a_test.clone()]
            }
        );
        workspace.remove_file(&uri);
        assert_eq!(workspace.take_disk_changes(), DiskChanges::default());
    }

    /// Take every permission from a directory, or return false where that
    /// holds nobody back, as for root. The caller gives them back with `open`.
    #[cfg(unix)]
    fn close(dir: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(dir).is_ok() {
            open(dir);
            return false;
        }
        true
    }

    #[cfg(unix)]
    fn open(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_an_indexed_file_that_cannot_be_looked_at_is_not_taken_for_deleted() {
        let (temp_dir, mut workspace) = project(&[]);
        let tests_dir = temp_dir.path().join("tests");
        let a_test = tests_dir.join("ATest.elm");
        fs::create_dir(&tests_dir).unwrap();
        write_settled(&a_test, "module ATest exposing (..)\n");
        workspace.update_file(
            &Url::from_file_path(&a_test).unwrap(),
            "module ATest exposing (..)\n",
        );
        assert_eq!(workspace.take_disk_changes().changed, vec![a_test.clone()]);
        assert_eq!(workspace.take_disk_changes(), DiskChanges::default());

        if !close(&tests_dir) {
            return;
        }
        let hidden = workspace.take_disk_changes();
        let again = workspace.take_disk_changes();
        open(&tests_dir);
        // Reported for reading, which fails and tells the caller why. Never as deleted.
        let to_read = DiskChanges {
            changed: vec![a_test.clone()],
            deleted: vec![],
        };
        assert_eq!(hidden, to_read);
        assert_eq!(again, to_read);
        assert!(workspace.modules.contains_key("ATest"));

        // Within reach again, it is read once more
        assert_eq!(workspace.take_disk_changes(), to_read);
        assert_eq!(workspace.take_disk_changes(), DiskChanges::default());
    }

    #[cfg(unix)]
    #[test]
    fn test_a_link_whose_file_cannot_be_looked_at_is_missing_from_the_index() {
        let (temp_dir, mut workspace) = project(&[]);
        let vault = temp_dir.path().join("vault");
        let link = temp_dir.path().join("src").join("Linked.elm");
        fs::create_dir(&vault).unwrap();
        write_settled(&vault.join("Linked.elm"), "module Linked exposing (..)\n");
        std::os::unix::fs::symlink(vault.join("Linked.elm"), &link).unwrap();
        // A link to nothing, by contrast, is no file at all
        std::os::unix::fs::symlink(
            "../generated/Later.elm",
            temp_dir.path().join("src").join("Later.elm"),
        )
        .unwrap();

        if !close(&vault) {
            return;
        }
        workspace.initialize().unwrap();
        let problem = workspace.unreadable_files();
        let changes = workspace.take_disk_changes();
        let still = workspace.unreadable_files();
        open(&vault);
        let told = Some(format!(
            "Cannot read {}: Permission denied (os error 13).",
            link.display()
        ));
        assert_eq!(problem, told);
        assert_eq!(changes, DiskChanges::default());
        assert_eq!(still, told);

        assert_eq!(workspace.take_disk_changes().changed, vec![link]);
        assert_eq!(workspace.unreadable_files(), None);
    }

    #[cfg(unix)]
    #[test]
    fn test_a_linked_directory_is_read_like_one_that_is_there() {
        let (temp_dir, mut workspace) = project(&[]);
        let at = |path: &str| temp_dir.path().join(path);
        let link = |to: &str, path: &str| std::os::unix::fs::symlink(to, at(path)).unwrap();
        fs::create_dir_all(at("elsewhere/Shared")).unwrap();
        let deep = "module Shared.Deep exposing (..)\n";
        fs::write(at("elsewhere/Shared/Deep.elm"), deep).unwrap();
        link("../elsewhere/Shared", "src/Shared");
        // Two that lead back, and two that no name of a module leads through
        link(".", "elsewhere/Shared/Round");
        link("..", "elsewhere/Shared/Above");
        link("../elsewhere", "src/assets");
        link("itself", "src/itself");

        workspace.initialize().unwrap();
        assert_eq!(workspace.source_files(), vec![at("src/Shared/Deep.elm")]);
        assert_eq!(workspace.unreadable_files(), None);
    }

    /// The compiler reads a module where its name says, so that is the file that a change
    /// has to be made in
    #[cfg(unix)]
    #[test]
    fn test_a_module_with_two_paths_is_at_the_one_that_its_name_says() {
        for name in ["Before", "Then"] {
            let (temp_dir, mut workspace) = project(&[]);
            let at = |path: &str| temp_dir.path().join(path);
            fs::create_dir_all(at("elsewhere")).unwrap();
            let deep = "module Shared.Deep exposing (..)\n";
            fs::write(at("elsewhere/Deep.elm"), deep).unwrap();
            for link in ["Shared", name] {
                std::os::unix::fs::symlink("../elsewhere", at("src").join(link)).unwrap();
            }
            workspace.initialize().unwrap();
            let module = &workspace.modules["Shared.Deep"];
            assert_eq!(module.path, at("src/Shared/Deep.elm"), "beside {name}");
        }
    }

    #[test]
    fn test_a_file_beyond_the_source_directories_survives_a_new_index() {
        let (temp_dir, mut workspace) = project(&[]);
        let a_test = temp_dir.path().join("examples").join("ATest.elm");
        let gone = temp_dir.path().join("examples").join("Gone.elm");
        fs::create_dir(a_test.parent().unwrap()).unwrap();
        write_settled(
            &temp_dir.path().join("src").join("A.elm"),
            "module A exposing (..)\n",
        );
        for path in [&a_test, &gone] {
            write_settled(path, "module X exposing (..)\n");
        }
        workspace.initialize().unwrap();
        workspace.update_file(
            &Url::from_file_path(&a_test).unwrap(),
            "module ATest exposing (..)\n",
        );
        workspace.update_file(
            &Url::from_file_path(&gone).unwrap(),
            "module Gone exposing (..)\n",
        );
        let beyond = workspace.files_beyond_the_walk();
        assert_eq!(beyond, vec![a_test.clone(), gone.clone()]);

        // elm.json reads differently, so the index is built anew
        fs::remove_file(&gone).unwrap();
        write_settled(&a_test, "module ATest exposing (a)\n");
        let mut fresh = Workspace::new(temp_dir.path().to_path_buf());
        fresh.initialize().unwrap();
        assert!(!fresh.modules.contains_key("ATest"));
        fresh.adopt(&beyond);
        // Read from the file as it is now, not taken over from the old index
        let exposing = fresh
            .modules
            .get("ATest")
            .map(|module| module.exposing.clone());
        assert!(matches!(exposing, Some(ExposingInfo::Explicit(names)) if names == ["a"]));
        assert!(!fresh.modules.contains_key("Gone"));
        assert_eq!(fresh.files_beyond_the_walk(), vec![a_test.clone()]);

        // No text while the next index is built. The one after that still has to ask for it.
        fs::write(&a_test, [0xff, 0xfe]).unwrap();
        let mut unread = Workspace::new(temp_dir.path().to_path_buf());
        unread.initialize().unwrap();
        unread.adopt(&fresh.files_beyond_the_walk());
        assert!(!unread.modules.contains_key("ATest"));
        assert!(unread.unreadable_files().is_some());
        assert_eq!(unread.files_beyond_the_walk(), vec![a_test]);
    }

    #[test]
    fn test_a_file_indexed_at_startup_is_not_a_disk_change() {
        let (temp_dir, mut workspace) = project(&[]);
        write_settled(
            &temp_dir.path().join("src").join("A.elm"),
            "module A exposing (..)\n",
        );

        workspace.initialize().unwrap();
        assert_eq!(workspace.take_disk_changes(), DiskChanges::default());
    }

    #[test]
    fn test_a_file_written_moments_ago_is_read_again_until_it_settles() {
        let (temp_dir, mut workspace) = project(&[]);
        let a = temp_dir.path().join("src").join("A.elm");
        let only_a = || DiskChanges {
            changed: vec![a.clone()],
            deleted: vec![],
        };

        // Its modification time may be rounded, so a second write could look the same
        fs::write(&a, "module A exposing (..)\n").unwrap();
        assert_eq!(workspace.take_disk_changes(), only_a());
        assert_eq!(workspace.take_disk_changes(), only_a());

        write_settled(&a, "module A exposing (..)\n");
        assert_eq!(workspace.take_disk_changes(), only_a());
        assert_eq!(workspace.take_disk_changes(), DiskChanges::default());
    }

    #[test]
    fn test_a_file_dated_ahead_of_the_clock_settles_too() {
        let (temp_dir, mut workspace) = project(&[]);
        let a = temp_dir.path().join("src").join("A.elm");
        fs::write(&a, "module A exposing (..)\n").unwrap();
        let in_an_hour = SystemTime::now() + Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(&a)
            .unwrap()
            .set_modified(in_an_hour)
            .unwrap();

        assert_eq!(workspace.take_disk_changes().changed, vec![a]);
        // Read once. A later write would date it back to now, which shows.
        assert_eq!(workspace.take_disk_changes(), DiskChanges::default());
    }

    #[test]
    fn test_a_file_below_what_is_no_directory_any_more_is_gone() {
        let (temp_dir, mut workspace) = project(&[]);
        let sub = temp_dir.path().join("src").join("Sub");
        let x = sub.join("X.elm");
        let beyond = temp_dir.path().join("tests").join("Sub").join("XTest.elm");
        for path in [&x, &beyond] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            write_settled(path, "module X exposing (..)\n");
        }
        workspace.initialize().unwrap();
        workspace.update_file(
            &Url::from_file_path(&beyond).unwrap(),
            "module XTest exposing (..)\n",
        );
        workspace.take_disk_changes();

        // A plain file takes the place of each directory. Nothing can be below it.
        for directory in [&sub, &beyond.parent().unwrap().to_path_buf()] {
            fs::remove_dir_all(directory).unwrap();
            fs::write(directory, "no directory").unwrap();
        }
        assert_eq!(
            workspace.take_disk_changes(),
            DiskChanges {
                changed: vec![],
                deleted: vec![x, beyond]
            }
        );
        assert_eq!(workspace.unreadable_files(), None);
    }

    #[test]
    fn test_a_file_that_could_not_be_read_at_startup_is_looked_at_again() {
        let (temp_dir, mut workspace) = project(&[]);
        let a = temp_dir.path().join("src").join("A.elm");
        let b = temp_dir.path().join("src").join("B.elm");
        write_settled(&a, "module A exposing (..)\n");
        // No text at all. A file without read permission fails the same way.
        fs::write(&b, [0xff, 0xfe, 0xfd]).unwrap();
        let long_ago = SystemTime::now() - Duration::from_secs(60);
        let dated = |path: &Path| {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(long_ago)
                .unwrap()
        };
        dated(&b);

        workspace.initialize().unwrap();
        assert!(!workspace.modules.contains_key("B"));
        assert_eq!(
            workspace.unreadable_files(),
            Some(format!(
                "Cannot read {}: stream did not contain valid UTF-8.",
                b.display()
            ))
        );

        // Readable now, with the length and the date it had: only a forgotten stamp gives it away
        fs::write(&b, "--\n").unwrap();
        dated(&b);
        assert_eq!(workspace.take_disk_changes().changed, vec![b.clone()]);
        workspace.mark_read(&b);
        assert_eq!(workspace.unreadable_files(), None);
        assert_eq!(workspace.take_disk_changes(), DiskChanges::default());

        // Unreadable again, and gone before anyone repaired it
        workspace.mark_unreadable(&b, "no".to_string());
        workspace.mark_unreadable(&a, "no".to_string());
        assert_eq!(
            workspace.unreadable_files(),
            Some(format!(
                "Cannot read {}: no. One more file or directory cannot be read either.",
                a.display()
            ))
        );
        fs::remove_file(&b).unwrap();
        fs::remove_file(&a).unwrap();
        workspace.take_disk_changes();
        assert_eq!(workspace.unreadable_files(), None);
    }

    #[cfg(unix)]
    #[test]
    fn test_a_directory_that_cannot_be_listed_is_missing_from_the_index() {
        use std::os::unix::fs::PermissionsExt;

        let (temp_dir, mut workspace) = project(&[]);
        let hidden = temp_dir.path().join("src").join("Hidden");
        let a = hidden.join("A.elm");
        fs::create_dir(&hidden).unwrap();
        write_settled(&a, "module Hidden.A exposing (..)\n");
        let allow =
            |mode: u32| fs::set_permissions(&hidden, fs::Permissions::from_mode(mode)).unwrap();

        allow(0o000);
        if fs::read_dir(&hidden).is_ok() {
            // Root lists every directory, whatever its permissions say
            allow(0o755);
            return;
        }
        workspace.initialize().unwrap();
        let problem = workspace.unreadable_files();
        allow(0o755);
        assert_eq!(
            problem,
            Some(format!(
                "Cannot read {}: Permission denied (os error 13).",
                hidden.display()
            ))
        );

        assert_eq!(workspace.take_disk_changes().changed, vec![a]);
        assert_eq!(workspace.unreadable_files(), None);
    }

    #[test]
    fn test_a_source_directory_made_after_startup_is_walked() {
        let temp_dir = TempDir::new().unwrap();
        fs::write(
            temp_dir.path().join("elm.json"),
            r#"{ "source-directories": ["src", "generated"] }"#,
        )
        .unwrap();
        fs::create_dir(temp_dir.path().join("src")).unwrap();
        let mut workspace = Workspace::new(temp_dir.path().to_path_buf());
        workspace.initialize().unwrap();
        assert_eq!(workspace.take_disk_changes(), DiskChanges::default());

        // A code generator writes its directory later, and elm.json stays as it is
        let generated = temp_dir.path().join("generated").join("Api.elm");
        fs::create_dir(generated.parent().unwrap()).unwrap();
        write_settled(&generated, "module Api exposing (..)\n");
        assert_eq!(
            workspace.take_disk_changes(),
            DiskChanges {
                changed: vec![generated],
                deleted: vec![]
            }
        );
    }

    #[test]
    fn test_the_test_modules_are_indexed_as_elm_test_reads_them() {
        let temp_dir = TempDir::new().unwrap();
        fs::write(
            temp_dir.path().join("elm.json"),
            r#"{ "source-directories": ["src"] }"#,
        )
        .unwrap();
        fs::create_dir(temp_dir.path().join("src")).unwrap();
        write_settled(
            &temp_dir.path().join("src/Price.elm"),
            "module Price exposing (..)\n",
        );
        let mut workspace = Workspace::new(temp_dir.path().to_path_buf());
        workspace.initialize().unwrap();
        assert_eq!(workspace.source_dirs.len(), 1);

        // tests appears later, and its modules are named by their path below it
        let check = temp_dir
            .path()
            .join("tests")
            .join("Price")
            .join("Check.elm");
        fs::create_dir_all(check.parent().unwrap()).unwrap();
        write_settled(&check, "module Price.Check exposing (..)\n");
        assert_eq!(
            workspace.take_disk_changes(),
            DiskChanges {
                changed: vec![check.clone()],
                deleted: vec![]
            }
        );
        workspace.index_all_files().unwrap();
        assert_eq!(
            workspace.modules.get("Price.Check").map(|m| &m.path),
            Some(&check)
        );
        assert_eq!(workspace.module_name_at(&check).unwrap(), "Price.Check");
        assert!(workspace.modules.contains_key("Price"));
    }

    #[test]
    #[cfg(unix)]
    fn test_source_files_leave_out_dead_links_and_evergreen_snapshots() {
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        fs::create_dir_all(src.join("Evergreen").join("V1")).unwrap();
        fs::write(
            temp_dir.path().join("elm.json"),
            r#"{ "source-directories": ["src"], "dependencies": { "direct": { "lamdera/core": "1.0.0" } } }"#,
        )
        .unwrap();
        fs::write(src.join("Main.elm"), "module Main exposing (..)\n").unwrap();
        fs::write(
            src.join("Evergreen").join("V1").join("Types.elm"),
            "module Evergreen.V1.Types exposing (..)\n",
        )
        .unwrap();
        // The lock file Emacs keeps beside a buffer with unsaved changes
        std::os::unix::fs::symlink("someone@host.1234", src.join(".#Main.elm")).unwrap();
        // What macOS keeps beside Main.elm on a volume without extended attributes. It is no text.
        fs::write(src.join("._Main.elm"), [0x00, 0x05, 0x16, 0x07, 0xff, 0xfe]).unwrap();
        // And a directory that no module's name can lead through
        fs::create_dir(src.join(".cache")).unwrap();
        fs::write(
            src.join(".cache").join("Old.elm"),
            "module Old exposing (..)\n",
        )
        .unwrap();
        let mut workspace = Workspace::new(temp_dir.path().to_path_buf());
        workspace.initialize().unwrap();

        assert_eq!(workspace.source_files(), vec![src.join("Main.elm")]);
    }
}
