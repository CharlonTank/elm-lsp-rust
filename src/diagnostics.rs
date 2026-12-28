use lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range, Url};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::Duration;

use crate::programs::{ended_within, Programs};
use crate::workspace::{compilers_for, unreadable_elm_json, TEST_DIRECTORY};

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub enum ElmMakeOutput {
    #[serde(rename = "compile-errors")]
    CompileErrors { errors: Vec<ElmError> },
    #[serde(rename = "error")]
    GeneralError {
        /// The file it is about, where it is about one
        #[serde(default)]
        path: Option<String>,
        title: String,
        message: Vec<MessagePart>,
    },
}

#[derive(Debug, Deserialize)]
pub struct ElmError {
    pub path: String,
    pub problems: Vec<ElmProblem>,
}

#[derive(Debug, Deserialize)]
pub struct ElmProblem {
    pub title: String,
    pub region: ElmRegion,
    pub message: Vec<MessagePart>,
}

#[derive(Debug, Deserialize)]
pub struct ElmRegion {
    pub start: ElmPosition,
    pub end: ElmPosition,
}

#[derive(Debug, Deserialize)]
pub struct ElmPosition {
    pub line: u32,
    pub column: u32,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum MessagePart {
    Text(String),
    Styled { string: String },
}

impl ElmProblem {
    /// Where it is. The compiler counts from 1.
    pub(crate) fn range(&self) -> Range {
        let position = |at: &ElmPosition| {
            Position::new(at.line.saturating_sub(1), at.column.saturating_sub(1))
        };
        Range::new(position(&self.region.start), position(&self.region.end))
    }
}

/// The text of a message, without its colors and the blanks around it
pub(crate) fn in_words(message: &[MessagePart]) -> String {
    let text: String = message.iter().map(MessagePart::to_string).collect();
    text.trim().to_string()
}

impl std::fmt::Display for MessagePart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MessagePart::Text(string) | MessagePart::Styled { string } => f.write_str(string),
        }
    }
}

/// A problem the compiler reported in a file other than the one asked about.
#[derive(Debug, PartialEq)]
pub struct ProblemElsewhere {
    pub path: String,
    /// 1-indexed, as the compiler prints it
    pub line: u32,
    pub title: String,
}

/// What a build said about one file.
#[derive(Debug, Default)]
pub struct CompileReport {
    /// Problems in the file itself
    pub diagnostics: Vec<Diagnostic>,
    /// Problems in other files. They keep the project from compiling just the same.
    pub elsewhere: Vec<ProblemElsewhere>,
}

/// Why a build has no verdict.
#[derive(Debug, PartialEq)]
pub enum NoVerdict {
    /// Neither elm nor lamdera could be started
    NoCompiler,
    /// Anything else, in words for the caller
    Other(String),
}

impl std::fmt::Display for NoVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NoVerdict::NoCompiler => f.write_str(
                "Could not run the Elm compiler: neither elm nor lamdera could be started. Is one of them on PATH?",
            ),
            NoVerdict::Other(reason) => f.write_str(reason),
        }
    }
}

/// Whether two paths name the same file. The compiler reports resolved paths,
/// so a path that goes through a link, as everything under /tmp does on
/// macOS, has to be resolved as well before the two are compared.
fn same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// The elm.json of a project. A build starts with it, because the compiler
/// answers one that is no JSON with an internal error that names no file.
pub(crate) fn elm_json_of(workspace_root: &Path) -> Result<serde_json::Value, NoVerdict> {
    std::fs::read_to_string(workspace_root.join("elm.json"))
        .map_err(|e| e.to_string())
        .and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string()))
        .map_err(|reason| NoVerdict::Other(unreadable_elm_json(workspace_root, reason)))
}

/// What the compiler says when it stumbles over its own cache: it opens a file
/// that another of its own threads is still writing, which happens on a busy
/// machine, or a compiler that was stopped has left half of a file.
const CACHE_TROUBLE: [&str; 2] = [
    "resource busy (file is locked)",
    r#""title":"CORRUPT CACHE""#,
];

/// How often a build is run that ends in `CACHE_TROUBLE` or in a crash
const MAX_BUILDS: usize = 3;

/// The signal of a process that reads memory which is not its own
const SEGMENTATION_FAULT: i32 = 11;

/// Whether the compiler crashed. A script that starts it reports the signal
/// that it died of as 128 and its number.
fn crashed(status: ExitStatus) -> bool {
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal = None;
    signal == Some(SEGMENTATION_FAULT) || status.code() == Some(128 + SEGMENTATION_FAULT)
}

/// How long a compiler may go on. No call waits that long for one, and it is left to end by
/// itself before, because half of a cache is no use to the next build. This ends one that
/// hangs.
const LONGEST_BUILD: Duration = Duration::from_secs(30 * 60);

/// Build a file, and build it again while the compiler stumbles over its own
/// cache or crashes, which says nothing about the code. Gives what it says of
/// errors, which is nothing where the file compiles.
fn build(
    programs: &Programs,
    compiler: &str,
    root: &Path,
    file_path: &str,
) -> Result<Option<String>, NoVerdict> {
    let run = || {
        let mut command = programs.command(compiler);
        command.args(["make", file_path, "--report=json", "--output=/dev/null"]);
        command.current_dir(root);
        match ended_within(LONGEST_BUILD, command, "") {
            Ok(Some((status, _, said))) => Ok((status, said)),
            Ok(None) => Err(NoVerdict::Other(format!(
                "The Elm compiler was still at work after {} minutes and was ended. This says nothing about the code",
                LONGEST_BUILD.as_secs() / 60
            ))),
            Err(_) => Err(NoVerdict::NoCompiler),
        }
    };
    let (mut status, mut said) = run()?;
    for _ in 1..MAX_BUILDS {
        let stumbled = !status.success() && CACHE_TROUBLE.iter().any(|one| said.contains(one));
        if !stumbled && !crashed(status) {
            break;
        }
        forget_cache(root, &said);
        (status, said) = run()?;
    }
    Ok((!status.success()).then_some(said))
}

/// Build a file with the first compiler of the project that can be started
pub(crate) fn build_with(
    programs: &Programs,
    elm_json: &serde_json::Value,
    root: &Path,
    file_path: &str,
) -> Result<Option<String>, NoVerdict> {
    let [first, other] = compilers_for(elm_json);
    match build(programs, first, root, file_path) {
        Err(NoVerdict::NoCompiler) => build(programs, other, root, file_path),
        built => built,
    }
}

/// Have the next build in `root` start without the cache that a compiler names
/// in `stderr`. One that stops while it writes its cache leaves half of a file,
/// which every later build stumbles over. The compiler trusts the other files
/// where it finds `d.dat`, and writes all of them anew where it does not.
fn forget_cache(root: &Path, stderr: &str) {
    let stuff = Path::new("elm-stuff");
    // Each compiler has a directory of its own there, named for its version
    let caches = std::fs::read_dir(root.join(stuff)).into_iter().flatten();
    for cache in caches.flatten() {
        let named = stuff.join(cache.file_name());
        if stderr.contains(&*named.to_string_lossy()) {
            // Where it stays, the next build says what the last one said
            let _ = std::fs::remove_file(cache.path().join("d.dat"));
        }
    }
}

/// Run elm/lamdera make on a file and report what the compiler said.
///
/// An `Err` means there is no verdict: elm.json could not be read, no
/// compiler could be started, or its report could not be read. That must
/// never look like a clean build.
pub fn get_diagnostics(
    workspace_root: &Path,
    programs: &Programs,
    file_uri: &Url,
) -> Result<CompileReport, NoVerdict> {
    let file_path = file_uri
        .to_file_path()
        .map_err(|_| NoVerdict::Other(format!("{} is not a file", file_uri)))?
        .to_string_lossy()
        .to_string();

    let elm_json = elm_json_of(workspace_root)?;
    // A test module is built where its imports can be found
    let build_root = test_project_for(workspace_root, &elm_json, &file_path)?
        .unwrap_or_else(|| workspace_root.to_path_buf());

    match build_with(programs, &elm_json, &build_root, &file_path)? {
        None => Ok(CompileReport::default()),
        Some(said) => parse_elm_output(&said, &file_path, &build_root).map_err(NoVerdict::Other),
    }
}

/// The directory to build a test module in, or `None` for a file that is
/// no test module. elm-test compiles the modules in tests with the source
/// directories of elm.json and its test-dependencies, and elm make knows
/// neither, so it cannot find what a test module imports. The build of a
/// test module runs in a project of its own under elm-stuff, where elm-test
/// has its own too, whose elm.json adds those two the way elm-test does. Its
/// paths are relative, so every copy of a repository has the same elm.json.
fn test_project_for(
    root: &Path,
    elm_json: &serde_json::Value,
    file_path: &str,
) -> Result<Option<PathBuf>, NoVerdict> {
    let tests = root.join(TEST_DIRECTORY);
    let file = Path::new(file_path);
    let under = |dir: &Path| {
        file.starts_with(dir)
            || matches!((file.canonicalize(), dir.canonicalize()), (Ok(f), Ok(d)) if f.starts_with(&d))
    };
    if !under(&tests) {
        return Ok(None);
    }
    let listed: Vec<String> = elm_json
        .get("source-directories")
        .and_then(|dirs| dirs.as_array())
        .map(|dirs| {
            dirs.iter()
                .filter_map(|dir| dir.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    // A file that a source directory holds is the project's own and builds with it
    if listed.iter().any(|dir| under(&root.join(dir))) {
        return Ok(None);
    }
    if elm_json.get("type").and_then(|t| t.as_str()) != Some("application") {
        return Err(NoVerdict::Other(format!(
            "{} is a test module of a package. elm make cannot build it, because elm-test picks the versions of a package's test-dependencies. Run the project's tests to check it",
            file_path
        )));
    }

    let mut elm_json = with_test_dependencies(elm_json);
    // An absolute path stays what it is when it is joined
    let directories: Vec<String> = listed
        .iter()
        .map(String::as_str)
        .chain([TEST_DIRECTORY])
        .map(|dir| Path::new("../..").join(dir).to_string_lossy().to_string())
        .collect();
    elm_json["source-directories"] = directories.into();

    // The compiler keeps its cache here between builds
    let directory = root.join("elm-stuff").join("elm-lsp-tests");
    let generated = format!("{elm_json:#}");
    let cannot_write = |e: std::io::Error| {
        NoVerdict::Other(format!(
            "{} is a test module, and the project to build it in could not be written at {}: {}",
            file_path,
            directory.display(),
            e
        ))
    };
    std::fs::create_dir_all(&directory).map_err(cannot_write)?;
    let target = directory.join("elm.json");
    if std::fs::read_to_string(&target).ok().as_deref() != Some(generated.as_str()) {
        std::fs::write(&target, generated).map_err(cannot_write)?;
    }
    Ok(Some(directory))
}

/// The elm.json of an application whose modules can use its test-dependencies,
/// the way elm-test makes it
pub(crate) fn with_test_dependencies(elm_json: &serde_json::Value) -> serde_json::Value {
    let mut elm_json = elm_json.clone();
    let test_dependencies = elm_json
        .get("test-dependencies")
        .cloned()
        .unwrap_or_default();
    for group in ["direct", "indirect"] {
        let Some(extra) = test_dependencies.get(group).and_then(|g| g.as_object()) else {
            continue;
        };
        let Some(dependencies) = elm_json
            .get_mut("dependencies")
            .and_then(|deps| deps.get_mut(group))
            .and_then(|g| g.as_object_mut())
        else {
            continue;
        };
        for (name, version) in extra {
            dependencies
                .entry(name.clone())
                .or_insert_with(|| version.clone());
        }
    }
    // A package that the tests use directly and the application indirectly is direct now
    let direct: Vec<String> = elm_json["dependencies"]["direct"]
        .as_object()
        .map(|direct| direct.keys().cloned().collect())
        .unwrap_or_default();
    if let Some(indirect) = elm_json["dependencies"]["indirect"].as_object_mut() {
        indirect.retain(|name, _| !direct.contains(name));
    }
    elm_json["test-dependencies"] = serde_json::json!({ "direct": {}, "indirect": {} });
    elm_json
}

/// `root` is the directory the compiler ran in. Its relative paths start there.
fn parse_elm_output(output: &str, file_path: &str, root: &Path) -> Result<CompileReport, String> {
    match read_report(output)? {
        ElmMakeOutput::CompileErrors { errors } => {
            let mut report = CompileReport::default();

            for error in errors {
                let in_this_file = same_file(&root.join(&error.path), Path::new(file_path));
                for problem in &error.problems {
                    if in_this_file {
                        report.diagnostics.push(problem_to_diagnostic(problem));
                    } else {
                        report.elsewhere.push(ProblemElsewhere {
                            path: error.path.clone(),
                            line: problem.region.start.line,
                            title: problem.title.clone(),
                        });
                    }
                }
            }

            Ok(report)
        }
        ElmMakeOutput::GeneralError { title, message, .. } => {
            // General error (e.g., elm.json issues)
            let msg: String = message.iter().map(|p| p.to_string()).collect();
            Ok(CompileReport {
                diagnostics: vec![error_at(Range::default(), format!("{}: {}", title, msg))],
                elsewhere: vec![],
            })
        }
    }
}

/// The report that the compiler printed
pub(crate) fn read_report(output: &str) -> Result<ElmMakeOutput, String> {
    // What the compiler has to say about its cache comes before the report
    let report = match output.find("\n{") {
        Some(end_of_line) if !output.starts_with('{') => &output[end_of_line + 1..],
        _ => output,
    };
    // It leaves a tab of the code that it shows as it is, which JSON does not know in a string
    let is_loose = |letter: char| letter.is_ascii_control() && !matches!(letter, '\n' | '\r');
    let mut escaped = String::with_capacity(report.len());
    for letter in report.chars() {
        match is_loose(letter) {
            true => escaped.push_str(&format!("\\u{:04x}", u32::from(letter))),
            false => escaped.push(letter),
        }
    }
    serde_json::from_str(&escaped).map_err(|_| {
        let first_line = output
            .lines()
            .find(|line| line.contains(char::is_alphanumeric))
            .unwrap_or("it printed nothing");
        format!(
            "The compiler failed, and its report could not be read: {}",
            first_line.chars().take(200).collect::<String>()
        )
    })
}

fn problem_to_diagnostic(problem: &ElmProblem) -> Diagnostic {
    let message = in_words(&problem.message);
    error_at(problem.range(), format!("{}\n\n{message}", problem.title))
}

fn error_at(range: Range, message: String) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::ERROR),
        source: Some("elm".to_string()),
        message,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_compile_error() {
        let json = r#"{"type":"compile-errors","errors":[{"path":"/test/Bad.elm","name":"Bad","problems":[{"title":"NAMING ERROR","region":{"start":{"line":3,"column":7},"end":{"line":3,"column":10}},"message":["I cannot find a `bar` variable"]}]}]}"#;

        let report = parse_elm_output(json, "/test/Bad.elm", Path::new("/test")).unwrap();
        let diagnostics = report.diagnostics;

        assert!(report.elsewhere.is_empty());
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("NAMING ERROR"));
        assert_eq!(diagnostics[0].range.start.line, 2); // 0-indexed
        assert_eq!(diagnostics[0].range.start.character, 6); // 0-indexed
    }

    #[test]
    fn test_errors_in_other_files_are_reported_apart() {
        let json = r#"{"type":"compile-errors","errors":[{"path":"src/Other.elm","name":"Other","problems":[{"title":"TYPE MISMATCH","region":{"start":{"line":12,"column":5},"end":{"line":12,"column":9}},"message":["no"]}]}]}"#;

        let report = parse_elm_output(json, "/test/Main.elm", Path::new("/test")).unwrap();

        assert!(report.diagnostics.is_empty());
        assert_eq!(
            report.elsewhere,
            vec![ProblemElsewhere {
                path: "src/Other.elm".to_string(),
                line: 12,
                title: "TYPE MISMATCH".to_string()
            }]
        );
    }

    #[test]
    fn test_unreadable_compiler_output_is_an_error() {
        let error = parse_elm_output(
            "\nelm: internal error\nmore",
            "/test/Main.elm",
            Path::new("/test"),
        )
        .unwrap_err();
        assert_eq!(
            error,
            "The compiler failed, and its report could not be read: elm: internal error"
        );

        let silent = parse_elm_output("", "/test/Main.elm", Path::new("/test")).unwrap_err();
        assert_eq!(
            silent,
            "The compiler failed, and its report could not be read: it printed nothing"
        );
    }

    #[test]
    fn test_a_report_with_a_tab_in_the_code_that_it_shows_is_read() {
        let json = "{\"type\":\"compile-errors\",\"errors\":[{\"path\":\"src/A.elm\",\"name\":\"A\",\"problems\":[{\"title\":\"TYPE MISMATCH\",\"region\":{\"start\":{\"line\":6,\"column\":5},\"end\":{\"line\":6,\"column\":8}},\"message\":[\"6|     1 -- a\tb\u{1}\"]}]}]}\n";
        let report = parse_elm_output(json, "/test/src/A.elm", Path::new("/test")).unwrap();
        assert_eq!(
            report.diagnostics[0].message,
            "TYPE MISMATCH\n\n6|     1 -- a\tb\u{1}"
        );
    }

    #[test]
    fn test_a_report_is_read_after_a_word_about_the_cache() {
        let word = "+----------\n|  Corrupt File: /test/elm-stuff/0.19.1/i.dat\n|   Byte Offset: 9\n+----------\n\n";
        let general =
            r#"{"type":"error","path":null,"title":"CORRUPT CACHE","message":["Try {\n{ this"]}"#;

        for output in [format!("{word}{general}\n"), general.to_string()] {
            let report = parse_elm_output(&output, "/test/Main.elm", Path::new("/test")).unwrap();
            assert_eq!(
                report.diagnostics[0].message,
                "CORRUPT CACHE: Try {\n{ this"
            );
        }

        let stopped = parse_elm_output(word, "/test/Main.elm", Path::new("/test")).unwrap_err();
        assert!(
            stopped.ends_with("|  Corrupt File: /test/elm-stuff/0.19.1/i.dat"),
            "{}",
            stopped
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_an_error_under_the_resolved_path_belongs_to_the_file_asked_about() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("Main.elm"), "module Main exposing (..)\n").unwrap();
        // The project is reached through a link, and the compiler reports where the link leads
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let reported = real.join("Main.elm").canonicalize().unwrap();
        let asked = link.join("Main.elm");
        let problem = r#"[{"title":"NAMING ERROR","region":{"start":{"line":3,"column":7},"end":{"line":3,"column":10}},"message":["no"]}]"#;

        for path in [reported.to_str().unwrap(), "Main.elm"] {
            let json = format!(
                r#"{{"type":"compile-errors","errors":[{{"path":{:?},"name":"Main","problems":{}}}]}}"#,
                path, problem
            );
            let report = parse_elm_output(&json, asked.to_str().unwrap(), &link).unwrap();
            assert_eq!(report.diagnostics.len(), 1, "path {}", path);
            assert!(report.elsewhere.is_empty());
        }
    }

    #[test]
    fn test_a_build_names_an_elm_json_that_cannot_be_read() {
        let missing = tempfile::tempdir().unwrap();
        let broken = tempfile::tempdir().unwrap();
        std::fs::write(broken.path().join("elm.json"), "not json").unwrap();

        for dir in [&missing, &broken] {
            let main = Url::from_file_path(dir.path().join("src/Main.elm")).unwrap();
            let problem = get_diagnostics(dir.path(), &Programs::default(), &main)
                .unwrap_err()
                .to_string();
            let named = format!("Cannot read {}: ", dir.path().join("elm.json").display());
            assert!(problem.starts_with(&named), "{}", problem);
        }
    }
}
