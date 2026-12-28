//! The server that is measured

use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};
use walkdir::WalkDir;

use crate::files::{at, digest};

/// Which server a program is
pub fn version(program: &Path) -> Result<String, String> {
    let said = Command::new(program).arg("--version").output();
    let said = said.map_err(at(program))?.stdout;
    let bytes = fs::read(program).map_err(at(program))?;
    let said = String::from_utf8_lossy(&said);
    Ok(format!("{} ({})", said.trim(), digest(&bytes)))
}

/// Whether a program is there, and none of its sources is newer
fn is_current(program: &Path, sources: &Path) -> bool {
    let time = |path: &Path| path.metadata().and_then(|it| it.modified()).ok();
    let written = time(program);
    let mut sources = WalkDir::new(sources).into_iter().flatten();
    written.is_some() && sources.all(|source| time(source.path()) <= written)
}

/// The server that Cargo built beside this program
pub fn built() -> Result<PathBuf, String> {
    let own = env::current_exe().map_err(|error| error.to_string())?;
    let program = own.with_file_name("elm_lsp");
    let sources = Path::new(env!("CARGO_MANIFEST_DIR")).with_file_name("src");
    let is_current = is_current(&program, &sources);
    let shown = program.display();
    let problem = format!("{shown} is missing or older than its sources: cargo build --release");
    is_current.then_some(program).ok_or(problem)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};
    use tempfile::TempDir;

    #[test]
    fn a_program_is_current_until_one_of_its_sources_changes() {
        let directory = TempDir::new().unwrap();
        let [program, sources] = ["program", "src"].map(|name| directory.path().join(name));
        fs::create_dir(&sources).unwrap();
        // As if it were written so many hours from now
        let write = |path: &Path, hours: u64| {
            let time = SystemTime::now() + Duration::from_secs(3600 * hours);
            let file = fs::File::create(path).unwrap();
            file.set_modified(time).unwrap();
        };
        write(&sources.join("a.rs"), 0);
        assert!(!is_current(&program, &sources));
        write(&program, 1);
        assert!(is_current(&program, &sources));
        write(&sources.join("a.rs"), 2);
        assert!(!is_current(&program, &sources));
    }
}
