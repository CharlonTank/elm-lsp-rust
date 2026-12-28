//! Checkouts of a codebase. Each plan and each session works in a clone of its own, which reads
//! the objects of the original and writes nothing to it.

use std::env;
use std::fs::{self, DirBuilder, File};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, DirBuilderExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::config::Codebase;
use crate::files::{at, digest};
use crate::processes::{run, Ended};

/// The place for the checkouts of one process, which has an output directory to itself
pub struct Workplace {
    pub directory: PathBuf,
    /// The system lets go of it when this process ends, however it ends
    _lock: File,
}

impl Workplace {
    pub fn take(out: &Path) -> Result<Self, String> {
        fs::create_dir_all(out.join("runs")).map_err(at(out))?;
        let _lock = File::create(out.join("lock")).map_err(at(out))?;
        let taken = _lock.try_lock();
        taken.map_err(|_| format!("Another benchmark works in {}", out.display()))?;
        // Among the temporary files no session comes upon the plan. An output always has the
        // same place there, so that this removes what a killed benchmark has left.
        let temporary = env::temp_dir().canonicalize();
        let name = format!("checkouts-{}", digest(out.as_os_str().as_bytes()));
        let directory = temporary.map_err(at(out))?.join(name);
        if directory.exists() {
            fs::remove_dir_all(&directory).map_err(at(&directory))?;
        }
        let made = DirBuilder::new().mode(0o700).create(&directory);
        made.map_err(at(&directory))?;
        Ok(Self { directory, _lock })
    }

    /// Does some work in a checkout of each codebase
    pub fn in_each<T>(
        &self,
        codebases: &[Codebase],
        work: impl Fn(&Checkout) -> Result<T, String>,
    ) -> Result<Vec<T>, String> {
        let done = codebases.iter().map(|codebase| {
            let checkout = Checkout::open(codebase, &self.directory.join("one"));
            let done = checkout.and_then(|checkout| work(&checkout));
            done.map_err(|problem| format!("{}: {problem}", codebase.label))
        });
        done.collect()
    }
}

impl Drop for Workplace {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.directory) {
            eprintln!("{} is left: {error}", self.directory.display());
        }
    }
}

pub struct Checkout<'c> {
    pub codebase: &'c Codebase,
    /// The id of its commit
    pub commit: String,
    /// The directory of the whole checkout. The index beside it is for this program alone, as a
    /// session can change the one that git uses there.
    pub top: PathBuf,
}

/// Git in a directory, with the words of a command and then with others that can have spaces
fn git(directory: &Path, words: &str, others: &[&str]) -> Command {
    let mut git = Command::new("git");
    // Large files stay pointers, and the hooks of whoever runs the benchmark do not run
    git.env("GIT_LFS_SKIP_SMUDGE", "1");
    git.args(["-c", "core.hooksPath=/dev/null", "-C"]);
    git.arg(directory).args(words.split(' ')).args(others);
    git
}

fn said(mut git: Command) -> Result<String, String> {
    let done = git.output().map_err(|error| format!("git: {error}"))?;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    match done.status.success() {
        true => Ok(text(&done.stdout)),
        false => Err(format!("git: {}", text(&done.stderr))),
    }
}

impl<'c> Checkout<'c> {
    /// Checks the commit of a codebase out in a new directory, with the links that the config
    /// asks for
    pub fn open(codebase: &'c Codebase, directory: &Path) -> Result<Self, String> {
        let (repo, top) = (&codebase.repo, directory.join("project"));
        let asked = format!("{}^{{commit}}", codebase.r#ref);
        let commit = said(git(repo, "rev-parse --verify", &[&asked]))?;
        let commit = commit.trim().to_string();
        let checkout = Self {
            codebase,
            commit,
            top,
        };
        let top = &checkout.top;
        let clone = "clone --quiet --shared --no-checkout --origin origin .";
        said(git(repo, clone, &[&top.to_string_lossy()]))?;
        // Without a way back
        said(git(top, "remote remove origin", &[]))?;
        said(git(top, "checkout --quiet --detach", &[&checkout.commit]))?;
        let index = top.join(".git/index");
        fs::copy(&index, directory.join("index")).map_err(at(&index))?;
        for link in &codebase.link {
            let original = repo.join(&codebase.elm_root).join(link);
            original.metadata().map_err(at(&original))?;
            symlink(&original, checkout.root().join(link)).map_err(at(link))?;
        }
        Ok(checkout)
    }

    /// The directory of elm.json
    pub fn root(&self) -> PathBuf {
        self.top.join(&self.codebase.elm_root)
    }

    fn git(&self, words: &str, others: &[&str]) -> Result<String, String> {
        let mut git = git(&self.top, words, others);
        git.env("GIT_INDEX_FILE", self.top.with_file_name("index"));
        said(git)
    }

    /// Runs the check command, or another one in its place
    pub fn build(&self, check: &[String]) -> Result<Ended, String> {
        // A path starts at the Elm root, and a bare name is looked for on PATH
        let program = match check[0].contains('/') {
            true => self.root().join(&check[0]),
            false => PathBuf::from(&check[0]),
        };
        let mut command = Command::new(program);
        command.args(&check[1..]).current_dir(self.root());
        let limit = Duration::from_millis(self.codebase.check_timeout_ms);
        let mut ended = run(&mut command, limit, |_| true)?;
        for _ in 0..2 {
            // On a busy machine, a thread of elm can find its cache locked by another one. That
            // says nothing of the code.
            if ended.said.iter().any(|it| it.contains("(file is locked)")) {
                ended = run(&mut command, limit, |_| true)?;
            }
        }
        Ok(ended)
    }

    /// The files that are otherwise than in the commit, and the Elm files that it lacks, by
    /// their paths from the top. Other new files are what builds leave.
    pub fn changes(&self) -> Result<Vec<PathBuf>, String> {
        let changed = "diff -z --name-only --no-renames";
        let new =
            "ls-files -z --others --exclude-standard -- *.elm :!*elm-stuff/* :!*node_modules/*";
        let files = self.git(changed, &[&self.commit])? + &self.git(new, &[])?;
        Ok(files.split_terminator('\0').map(PathBuf::from).collect())
    }

    /// The changes in full, for whoever wants to look at them once the checkout is gone
    pub fn patch(&self) -> Result<String, String> {
        let patch = "diff --no-color --no-ext-diff --no-renames";
        self.git(patch, &[&self.commit])
    }

    /// The text of a file in the commit, by its path from the top
    pub fn text_before(&self, file: &Path) -> Option<String> {
        let blob = format!("{}:{}", self.commit, file.display());
        self.git("cat-file blob", &[&blob]).ok()
    }

    /// Puts the files of the commit back
    pub fn restore(&self) -> Result<(), String> {
        let restored = self.git("checkout --force", &[&self.commit, "--", "."]);
        restored.map(drop)
    }
}

impl Drop for Checkout<'_> {
    fn drop(&mut self) {
        // What is left goes with the workplace
        self.top.parent().map(fs::remove_dir_all);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn one_benchmark_at_a_time_works_for_an_output() {
        let directory = TempDir::new().unwrap();
        let out = directory.path().join("out");
        let first = Workplace::take(&out).unwrap();
        let second = Workplace::take(&out).err().unwrap();
        assert!(second.starts_with("Another benchmark works in"), "{second}");
        // One that is killed leaves its files behind, and the system takes the lock from it
        let place = first.directory.clone();
        fs::write(place.join("left"), "").unwrap();
        first._lock.unlock().unwrap();
        let next = Workplace::take(&out).unwrap();
        assert_eq!(next.directory, place);
        assert_eq!(fs::read_dir(&place).unwrap().count(), 0);
        drop(next);
        assert!(!place.exists());
    }
}
