//! The codebases to run on, and how each of them is built

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use crate::files::{at, read};
use crate::project::source_directories;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Codebase {
    /// Its name in plans and records
    pub label: String,
    pub repo: PathBuf,
    /// The commit to work on
    #[serde(default = "head")]
    pub r#ref: String,
    /// The directory of elm.json in the repository
    #[serde(default)]
    pub elm_root: PathBuf,
    /// The command that succeeds in the Elm root where the project compiles
    pub check: Vec<String>,
    #[serde(default = "ten_minutes")]
    pub check_timeout_ms: u64,
    /// What every checkout needs from the Elm root that no commit holds, as node_modules
    #[serde(default)]
    pub link: Vec<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    codebases: Vec<Codebase>,
}

fn head() -> String {
    "HEAD".to_string()
}

fn ten_minutes() -> u64 {
    10 * 60 * 1000
}

/// A path without the "." in it, or None where it does not lead down
pub fn below(path: &Path) -> Option<PathBuf> {
    let parts = path.components().filter(|part| *part != Component::CurDir);
    let below: PathBuf = parts.collect();
    let mut parts = below.components();
    let leads_down = parts.all(|part| matches!(part, Component::Normal(_)));
    leads_down.then_some(below)
}

/// The codebases of a config file, whose relative paths start beside it
pub fn load(path: &Path) -> Result<Vec<Codebase>, String> {
    let mut codebases = read::<Config>(path)?.codebases;
    let mut names = HashSet::new();
    for codebase in &mut codebases {
        let beside = path.with_file_name(&codebase.repo);
        codebase.repo = beside.canonicalize().map_err(at(&beside))?;
        codebase.elm_root = below(&codebase.elm_root).ok_or("elmRoot is outside of the repo")?;
        let label = &codebase.label;
        // Records are files with the label in their names, whose case some systems ignore
        let is_new = names.insert(label.to_lowercase());
        let twice = "the label is there twice".to_string();
        let checked = if is_new { check(codebase) } else { Err(twice) };
        checked.map_err(|problem| format!("{}, {label}: {problem}", path.display()))?;
    }
    Ok(codebases)
}

/// Fails where sessions on a codebase would not be judged by what they do in their own checkouts
fn check(codebase: &Codebase) -> Result<(), String> {
    let is_plain = |letter: char| letter.is_alphanumeric() || " -_".contains(letter);
    let repo = codebase.repo.to_string_lossy();
    let sources = source_directories(&codebase.repo.join(&codebase.elm_root))?;
    let is_source = |link: &Path| {
        let mut sources = sources.iter();
        sources.any(|source| link.starts_with(source) || source.starts_with(link))
    };
    let is_shared = |link: &PathBuf| {
        below(link).is_none_or(|link| link.ends_with("elm-stuff") || is_source(&link))
    };
    let (label, check) = (&codebase.label, &codebase.check);
    let problem = if label.is_empty() || !label.chars().all(is_plain) {
        "a label has letters, digits, spaces, \"-\" and \"_\""
    } else if check.is_empty() || check.iter().any(|word| word == "--optimize") {
        "check is a command without --optimize, as two tasks ask for Debug.todo"
    } else if check.iter().any(|word| word.contains(&*repo)) {
        "check names a path in the repo. Name it from the Elm root."
    } else if codebase.link.iter().any(is_shared) {
        "a link leads out, to sources or to the compiler's cache, which sessions change"
    } else {
        return Ok(());
    };
    Err(problem.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// What loading a config gives with codebases of these parts, whose repository beside it has
    /// a project in app/
    fn loaded(codebases: &[&str]) -> Result<Vec<Codebase>, String> {
        let directory = TempDir::new().unwrap();
        let path = |name: &str| directory.path().join(name);
        fs::create_dir_all(path("repo/app/src")).unwrap();
        fs::write(path("repo/app/elm.json"), "{}").unwrap();
        let usual = r#""repo": "repo", "elmRoot": "./app""#;
        let codebases = codebases
            .iter()
            .map(|parts| format!("{{ {usual}, {parts} }}"));
        let config = codebases.collect::<Vec<_>>().join(", ");
        let config = config.replace(
            "REPO",
            &path("repo").canonicalize().unwrap().to_string_lossy(),
        );
        fs::write(
            path("config.json"),
            format!("{{ \"codebases\": [{config}] }}"),
        )
        .unwrap();
        load(&path("config.json"))
    }

    #[test]
    fn a_codebase_has_its_defaults() {
        let one = r#""label": "My app", "check": ["elm", "make"], "link": ["./node_modules"]"#;
        let codebase = loaded(&[one]).unwrap().remove(0);
        assert_eq!(
            (codebase.r#ref.as_str(), codebase.check_timeout_ms),
            ("HEAD", 600_000)
        );
        assert_eq!(codebase.elm_root, Path::new("app"));
        assert!(codebase.repo.is_absolute() && codebase.repo.ends_with("repo"));
    }

    #[test]
    fn what_a_run_could_not_be_honest_with_is_refused() {
        let cases = r#"
            "label": "a/b", "check": ["elm"] !! a/b: a label has letters
            "label": "a", "check": [] !! a: check is a command
            "label": "a", "check": ["elm", "--optimize"] !! a: check is a command
            "label": "a", "check": ["elm", "--output=REPO/out.js"] !! a: check names a path in the repo
            "label": "a", "check": ["elm"], "link": ["../other"] !! a: a link leads out
            "label": "a", "check": ["elm"], "link": ["src/gen"] !! a: a link leads out
            "label": "a", "check": ["elm"], "link": ["."] !! a: a link leads out
            "label": "a", "check": ["elm"], "link": ["elm-stuff"] !! a: a link leads out
            "label": "a", "chek": ["elm"] !! unknown field `chek`
            "label": "a", "check": ["elm"], "checkTimeoutMs": -1 !! invalid value
        "#;
        for case in cases.trim().lines() {
            let (codebase, expected) = case.trim().split_once(" !! ").unwrap();
            let error = loaded(&[codebase]).unwrap_err();
            assert!(error.contains(expected), "{case}: {error}");
        }
        let codebase = |label: &str| format!(r#""label": "{label}", "check": ["elm"]"#);
        assert_eq!(loaded(&[&codebase("a"), &codebase("b")]).unwrap().len(), 2);
        let twice = loaded(&[&codebase("App"), &codebase("app")]).unwrap_err();
        assert!(twice.contains("app: the label is there twice"), "{twice}");
    }

    #[test]
    fn a_path_below_has_no_way_up() {
        assert_eq!(
            below(Path::new("./src/./A.elm")),
            Some(PathBuf::from("src/A.elm"))
        );
        for path in ["../a", "a/../b", "/a"] {
            assert_eq!(below(Path::new(path)), None, "{path}");
        }
    }
}
