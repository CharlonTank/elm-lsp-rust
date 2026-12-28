//! The programs that run on behalf of a project: the compiler and elm-format

use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};

use crate::failure::{refused, Outcome};
use crate::system::is_program;

/// Where the programs are found that run on behalf of a project
#[derive(Debug, Clone, Default)]
pub struct Programs {
    directory: PathBuf,
    /// Whether they may come from the project's node_modules. Off unless the
    /// person who starts the server or the command turns it on, because it lets a
    /// repository choose the program that a tool runs.
    from_the_project: bool,
}

impl Programs {
    pub fn of(directory: &Path, from_the_project: bool) -> Self {
        Self {
            directory: directory.to_path_buf(),
            from_the_project,
        }
    }

    /// Every node_modules/.bin from the project up to the root of the file
    /// system, the nearest first
    fn bins(&self) -> impl Iterator<Item = PathBuf> + '_ {
        let directories = self.directory.ancestors();
        directories.map(|directory| directory.join("node_modules").join(".bin"))
    }

    /// The PATH to look for programs in, or `None` for that of this process.
    /// npm scripts find a project's own tools the same way, so the versions that
    /// a project pins win over global ones.
    fn search_path(&self) -> Option<OsString> {
        if !self.from_the_project {
            return None;
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        let global: Vec<PathBuf> = std::env::split_paths(&path).collect();
        std::env::join_paths(self.bins().chain(global)).ok()
    }

    /// Where a program is, by the PATH of this process
    pub(crate) fn on_path(name: &str) -> Option<PathBuf> {
        let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        let path = std::env::var_os("PATH")?;
        let mut places = std::env::split_paths(&path).map(|directory| directory.join(&name));
        places.find(|place| is_program(place))
    }

    pub(crate) fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        if let Some(path) = self.search_path() {
            command.env("PATH", path);
        }
        command
    }

    /// What to add to the error where none of some programs was found on PATH:
    /// where the project keeps its own copy, and how to allow it. Empty where it
    /// has none, or where that is allowed already.
    pub(crate) fn hint(&self, programs: &[&str]) -> String {
        if self.from_the_project {
            return String::new();
        }
        let own = self.bins().find_map(|bin| {
            let program = programs.iter().find(|program| bin.join(program).exists())?;
            Some((*program, bin))
        });
        own.map_or(String::new(), |(program, bin)| {
            format!(
                " This project has {program} in {}. Pass --project-tools to use it.",
                bin.display()
            )
        })
    }
}

/// How long elm-format may take. It runs in its project's turn, and one that
/// hangs would hold every later call.
const PATIENCE_WITH_ELM_FORMAT: Duration = Duration::from_secs(30);

/// A module in the layout of elm-format. It gets the text and not the file, because one that
/// goes on after its call was given up would write over what the file has by then.
pub(crate) fn elm_format(programs: &Programs, module: &str) -> Outcome<String> {
    let mut command = programs.command("elm-format");
    // GHCRTS has options for the compiler, and elm-format does not start where it holds any
    command
        .arg("--stdin")
        .current_dir(&programs.directory)
        .env_remove("GHCRTS");
    match ended_within(PATIENCE_WITH_ELM_FORMAT, command, module) {
        Ok(Some((status, printed, _))) if status.success() => {
            match printed.trim().is_empty() && !module.trim().is_empty() {
                true => refused("Error formatting: elm-format printed nothing"),
                false => Ok(printed),
            }
        }
        Ok(Some((_, _, said))) => refused(format!("Error formatting: {}", said.trim_end())),
        Ok(None) => refused(format!(
            "Error formatting: elm-format did not finish within {} seconds",
            PATIENCE_WITH_ELM_FORMAT.as_secs()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => refused(format!(
            "elm-format is not on PATH.{}",
            programs.hint(&["elm-format"])
        )),
        Err(error) => refused(format!("Error formatting: {error}")),
    }
}

/// How a program ended, with all that it printed, or `None` where it did not
/// within some time and was stopped
pub(crate) fn ended_within(
    patience: Duration,
    mut command: Command,
    input: &str,
) -> std::io::Result<Option<(ExitStatus, String, String)>> {
    let until = Instant::now() + patience;
    let pipes = command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = pipes.stderr(Stdio::piped()).spawn()?;
    let (input, stdin) = (input.to_string(), child.stdin.take());
    // One that does not read its input to the end says so by how it ends
    thread::spawn(move || stdin.map(|mut stdin| stdin.write_all(input.as_bytes())));
    let printed = read_aside(child.stdout.take());
    let said = read_aside(child.stderr.take());
    let time_left = || until.saturating_duration_since(Instant::now());
    // Its output ends with it, unless a program that it has started goes on
    let texts = (
        printed.recv_timeout(time_left()),
        said.recv_timeout(time_left()),
    );
    loop {
        if let Some(status) = child.try_wait()? {
            let (Ok(printed), Ok(said)) = texts else {
                return Ok(None);
            };
            return Ok(Some((status, printed, said)));
        }
        if time_left().is_zero() {
            child.kill()?;
            child.wait()?;
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// All that comes out of a pipe, read on a thread of its own
fn read_aside(pipe: Option<impl Read + Send + 'static>) -> std::sync::mpsc::Receiver<String> {
    let (send, receive) = channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = pipe.map(|mut pipe| pipe.read_to_end(&mut bytes));
        drop(read);
        let _ = send.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    receive
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[cfg(unix)]
    #[test]
    fn a_program_gives_what_it_prints_and_is_stopped_where_it_hangs() {
        let long = "x".repeat(300_000);
        let (status, printed, said) = ended_within(
            Duration::from_secs(20),
            shell("cat; echo oh >&2; exit 3"),
            &long,
        )
        .unwrap()
        .unwrap();
        assert_eq!((status.code(), said.as_str()), (Some(3), "oh\n"));
        assert!(printed == long);
        // One that leaves its input alone
        let unread = ended_within(Duration::from_secs(20), shell("exit 0"), &long);
        assert!(unread.unwrap().unwrap().0.success());
        let start = Instant::now();
        let hung = ended_within(Duration::from_millis(100), shell("exec sleep 30"), "");
        assert!(hung.unwrap().is_none());
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(ended_within(Duration::from_secs(1), Command::new("no-such-program"), "").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_project_s_own_programs_are_found_where_that_is_allowed() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::TempDir::new().unwrap();
        let project = directory.path().join("apps").join("one");
        let bin = directory.path().join("node_modules").join(".bin");
        std::fs::create_dir_all(&bin).unwrap();
        let program = bin.join("elm-of-the-project");
        std::fs::write(&program, "#!/bin/sh\necho its own\n").unwrap();
        std::fs::set_permissions(&program, PermissionsExt::from_mode(0o755)).unwrap();
        let names = ["elm-of-nobody", "elm-of-the-project"];

        assert!(Programs::on_path("sh").is_some_and(|path| path.is_absolute()));
        assert_eq!(Programs::on_path(names[0]), None);
        let global = Programs::of(&project, false);
        assert!(global.command(names[1]).output().is_err());
        assert_eq!(
            global.hint(&names),
            format!(
                " This project has elm-of-the-project in {}. Pass --project-tools to use it.",
                bin.display()
            )
        );
        assert_eq!(global.hint(&names[..1]), "");

        let own = Programs::of(&project, true);
        let output = own.command(names[1]).output().unwrap();
        assert_eq!(output.stdout, b"its own\n");
        assert!(own
            .command("sh")
            .args(["-c", "exit 0"])
            .status()
            .unwrap()
            .success());
        assert_eq!(own.hint(&names), "");
    }
}
