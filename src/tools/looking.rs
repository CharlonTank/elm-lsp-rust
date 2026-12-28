//! The tools that look at a project and change nothing in it

use lsp_types::{Location, Position, Url};
use serde::Deserialize;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use super::shape::{Field, Shape};
use super::work::Work;
use super::{column, count, elm_file, position, Tool};
use crate::builds::Asked;
use crate::diagnostics::NoVerdict;
use crate::failure::{refused, Outcome};
use crate::files;
use crate::parallel::locked;
use crate::project::uri_of;
use crate::telling::shown::{
    describe_lines, describe_outline, describe_shown, is_custom_type, is_short, lines_named,
    LinesNamed, Stretch,
};
use crate::telling::subject::{describe_companions, describe_type};
use crate::telling::uses::describe_around;
use crate::text::file::{FileText, FilesRead};
use crate::wording::name_from;
use crate::workspace::Workspace;

/// How many references an answer has, and how many errors of other files
const REFERENCES: usize = 50;
const ERRORS_ELSEWHERE: usize = 20;
/// How many symbols it has where the call does not say
const SYMBOLS: usize = 50;

/// How long a call waits for the compiler. That goes on without the call.
const PATIENCE_WITH_THE_COMPILER: Duration = Duration::from_secs(30);

/// Where a call points at
#[derive(Deserialize)]
pub(super) struct At {
    pub file_path: String,
    pub line: u32,
    pub character: u32,
}

impl At {
    pub(super) fn position(&self) -> Position {
        Position::new(self.line, self.character)
    }
}

/// The input of a tool that starts from a position in a file
fn file_and_position() -> Vec<Field> {
    [
        vec![elm_file("Path to the Elm file")],
        position(None).into(),
    ]
    .concat()
}

fn described(Location { uri, range }: &Location) -> String {
    let path = uri.to_file_path();
    let path = path.map_or(uri.to_string(), |path| path.display().to_string());
    format!("{path}:{}:{}", range.start.line + 1, range.start.character)
}

pub(super) fn definition() -> Tool {
    let run = |work: &Work, at: At| {
        let file = work.open(&at.file_path)?;
        let index = |index: &Workspace| index.definition_at(&file.uri, at.position());
        Ok(match file.project.index(index)? {
            Some(place) => format!("Definition at {}", described(&place)),
            None => "No definition found".to_string(),
        })
    };
    let about = "Go to the definition of a symbol";
    Tool::new("elm_definition", about, file_and_position(), run).that_reads()
}

pub(super) fn references() -> Tool {
    let run = |work: &Work, at: At| {
        let file = work.open(&at.file_path)?;
        let index = |index: &Workspace| index.references_at(&file.uri, at.position());
        let places = file.project.index(index)??;
        if places.is_empty() {
            return Ok("No references found".to_string());
        }
        let shown = places.iter().take(REFERENCES).map(described);
        let shown = shown.collect::<Vec<_>>().join("\n");
        let more = match places.len().saturating_sub(REFERENCES) {
            0 => String::new(),
            more => format!("\n... and {more} more"),
        };
        Ok(format!("Found {} references:\n{shown}{more}", places.len()))
    };
    Tool::new(
        "elm_references",
        "Find all references to a symbol across the project. For a record field, type inference tells which record each use belongs to, \
         and the uses are those that renaming the field would change. Refuses where it cannot type code that uses a field of that name. The refusal names the place",
        file_and_position(),
        run,
    )
    .that_reads()
}

#[derive(Deserialize)]
struct Symbols {
    file_path: String,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
}

pub(super) fn symbols() -> Tool {
    let run = |work: &Work,
               Symbols {
                   file_path,
                   offset,
                   limit,
               }: Symbols| {
        let file = work.open(&file_path)?;
        let symbols = file.project.index(|index| index.symbols_in(&file.uri))?;
        let total = symbols.len();
        if total == 0 {
            return Ok("No symbols found".to_string());
        }
        let behind = offset.saturating_add(limit.unwrap_or(SYMBOLS));
        let shown = symbols.iter().take(behind).skip(offset).map(|symbol| {
            let line = symbol.range.start.line + 1;
            format!("{} ({}) at line {line}", symbol.name, symbol.kind)
        });
        let shown = shown.collect::<Vec<_>>().join("\n");
        let which = match offset > 0 || total > behind {
            true => format!(" (showing {}-{})", offset + 1, behind.min(total)),
            false => String::new(),
        };
        let more = match behind < total {
            true => format!("\n... use offset={behind} to see more"),
            false => String::new(),
        };
        Ok(format!("Found {total} symbols{which}:\n{shown}{more}"))
    };
    let input = vec![
        elm_file("Path to the Elm file"),
        count("offset", "Number of symbols to skip (default: 0)").optional(),
        count("limit", "Maximum number of symbols to return (default: 50)").optional(),
    ];
    let about = "Get all symbols in an Elm file with optional pagination";
    Tool::new("elm_symbols", about, input, run).that_reads()
}

/// Names that a call gives as one or as a list
#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum Names {
    One(String),
    Several(Vec<String>),
}

impl Default for Names {
    fn default() -> Self {
        Names::Several(Vec::new())
    }
}

impl Names {
    fn all(self) -> Vec<String> {
        match self {
            Names::One(name) => vec![name],
            Names::Several(names) => names,
        }
    }
}

#[derive(Deserialize)]
struct Show {
    file_path: Option<String>,
    #[serde(default)]
    names: Names,
    #[serde(default)]
    uses: Names,
    find: Option<String>,
}

/// All that uses some names, with the types among them and the names that go with
/// the variants of those
fn describe_users(index: &Workspace, root: &Path, uri: &Url, names: &[String]) -> Vec<String> {
    let found = index.show(uri, names, &Default::default());
    let missing = found.missing.into_iter();
    if found.shown.is_empty() {
        return missing.collect();
    }
    let files = FilesRead::default();
    let read = |uri: &Url| Some(files.of(&index.source_arc(uri.as_str())?));
    let around = describe_around(root, &found.shown, &read);
    let (mut types, mut parts) = (Vec::new(), vec![around.text.clone()]);
    let whole = found.shown.iter().filter(|one| one.part.is_none());
    for one in whole.map(|one| &one.declaration) {
        if !is_custom_type(&one.text) {
            continue;
        }
        let file = read(&one.uri);
        types.extend(file.and_then(|file| describe_type(root, &one.uri, &one.name, &file)));
        let companions = index.companions(&one.uri, &one.name).unwrap_or_default();
        let is_shown = |uri: &Url, name: &str| around.has(uri, name);
        let companions = describe_companions(root, &companions, is_shown);
        if !companions.is_empty() {
            parts.push(format!(
                "Names that go with the variants of {}, though nothing links them to it:\n{companions}",
                one.name
            ));
        }
    }
    types.reverse();
    types.into_iter().chain(parts).chain(missing).collect()
}

/// Lines of the file at a place, which is a path or a module, or why there are none
fn stretch_of(place: &str, first: usize, last: usize, root: &Path) -> Result<Stretch, String> {
    let path = files::source_file_of(place, root).map_err(|failure| failure.to_string())?;
    let text = std::fs::read_to_string(&path);
    let text = text.map_err(|error| format!("Cannot read {}: {error}", path.display()))?;
    Ok(Stretch {
        file: name_from(root, &path),
        text: Arc::from(text),
        first,
        last,
    })
}

fn run_show(work: &Work, asked: Show) -> Outcome<String> {
    let Some(file_path) = asked.file_path else {
        return refused("Give the absolute path of any file of the project, so that it is known");
    };
    let (names, uses) = (asked.names.all(), asked.uses.all());
    // The elm.json stands for the project as a whole
    let is_file = !Path::new(&file_path).ends_with("elm.json");
    if !is_file && asked.find.is_none() && names.is_empty() && uses.is_empty() {
        return refused("Say what to show: file, names, uses or find");
    }
    let (project, uri, text) = if is_file {
        let file = work.open(&file_path)?;
        (file.project, file.uri, Some(file.text))
    } else {
        let (path, root) = files::located(&file_path)?;
        (work.project(&root)?, uri_of(&path)?, None)
    };
    let root = project.root.as_path();
    let file = || {
        uri.to_file_path()
            .map_or(String::new(), |path| name_from(root, &path))
    };

    let mut stretches = Vec::new();
    let mut declared = Vec::new();
    for name in names {
        let Some(LinesNamed { of, first, last }) = lines_named(&name) else {
            declared.push(name);
            continue;
        };
        stretches.push(match (of, &text) {
            (Some(place), _) => stretch_of(&place, first, last, root),
            (None, Some(text)) => Ok(Stretch {
                file: file(),
                text: Arc::clone(text),
                first,
                last,
            }),
            (None, None) => {
                Err("Lines need their module in front, as in Page.Home:120-300".to_string())
            }
        });
    }
    let mut parts = describe_lines(&stretches);
    if let Some(pattern) = &asked.find {
        parts.push(project.index(|index| index.find_text(&uri, pattern))??);
    }
    if !uses.is_empty() {
        locked(&work.call.told).works_on(&uri, &uses);
        parts.extend(project.index(|index| describe_users(index, root, &uri, &uses))?);
    }
    if declared.is_empty() && !parts.is_empty() {
        return Ok(parts.join("\n\n"));
    }
    if let (true, Some(text)) = (declared.is_empty(), &text) {
        return Ok(match is_short(text) {
            true => format!("{}\n{text}", file()),
            false => describe_outline(&file(), &FileText::read(Arc::clone(text))),
        });
    }
    let reader = locked(&work.call.told).reader();
    let found = project.index(|index| index.show(&uri, &declared, &reader))?;
    if found.shown.is_empty() && parts.is_empty() {
        return refused(found.missing.join("\n"));
    }
    let mut told = locked(&work.call.told);
    let described = describe_shown(root, &found.shown, &parts, &mut told);
    for one in found.shown.iter().map(|one| &one.declaration) {
        if one.is_folded {
            told.fold(one.full_name());
        }
    }
    let all = parts.into_iter().chain([described]).chain(found.missing);
    let all: Vec<String> = all.filter(|part| !part.is_empty()).collect();
    Ok(all.join("\n\n"))
}

pub(super) fn show() -> Tool {
    let names = || Shape::OneOf(vec![Shape::Text, Shape::list(Shape::Text)]).or_its_json();
    let input = vec![
        elm_file("Path to the Elm file to show, or to the one that has the lines, or that is meant by a name which several modules have. Not needed for other names").optional(),
        Field::new("names", names(), "The name, or several (e.g., 'view' or '[\"Page.Home.view\", \"Model\"]'), or lines of the file (e.g., '120-300') and of others (e.g., 'Page.Home:120-300')").optional(),
        Field::new("uses", names(), "Types, variants, functions or fields whose every use to show with the code around it (e.g., 'TicketStatus' or '[\"Page.Home.view\", \"Ticket.status\"]')").optional(),
        Field::new("find", Shape::Text, "A regular expression to look for in code, strings and comments (e.g., 'in_progress|En cours')").optional(),
    ];
    Tool::new(
        "elm_show",
        "Show top-level declarations whole, each with the types of the project that its own type names, and a line for every place that uses it. \
         It takes the place of grep, sed and cat. A name can have its module in front, as in Page.Home.view, a field its type, as in Ticket.status, and a variant or a field shows its type. \
         With uses it shows every declaration that uses something, each with the code around that. \
         Without any of these it shows the whole file, or what a long one declares. With find it lists the lines of the whole project that have some text.",
        input,
        run_show,
    )
    .that_reads()
}

#[derive(Deserialize)]
struct OfFile {
    file_path: String,
}

/// What a call says whose time runs out before the compiler has answered. The next
/// one waits for the compiler that goes on, whose work it then finds done. A
/// program that ends with its call leaves the compiler running without it.
fn compiler_timed_out(work: &Work) -> String {
    let next = match work.service.options.ends_with_the_call {
        true => "It goes on in the background after this command ends. \
                 Wait for it to end before you ask for diagnostics again, because each call starts a compiler of its own",
        false => "It goes on, and the other calls for this project are answered meanwhile. \
                  Make the same call again now or later: it waits for that compiler and then builds what is left",
    };
    format!(
        "The Elm compiler did not finish within {} seconds, so nothing is known about the code yet. {next}",
        PATIENCE_WITH_THE_COMPILER.as_secs()
    )
}

fn run_diagnostics(work: &Work, OfFile { file_path }: OfFile) -> Outcome<String> {
    // The compiler reads the project itself
    let (path, root) = files::located(&file_path)?;
    let (project, uri) = (work.service.project(&root), uri_of(&path)?);
    let programs = project.programs.clone();
    let asked = Asked {
        call: work.call,
        project: &root,
        is_ahead: false,
        patience: PATIENCE_WITH_THE_COMPILER,
    };
    let build = move |()| project.diagnostics(&uri);
    let Some(report) = work.service.builds.run(&asked, || Ok(()), build)? else {
        return refused(compiler_timed_out(work));
    };
    // Without a verdict of the compiler the answer must not read like a clean build
    let report = report.map_err(|no_verdict| {
        let hint = match no_verdict {
            NoVerdict::NoCompiler => programs.hint(&["elm", "lamdera"]),
            NoVerdict::Other(_) => String::new(),
        };
        format!("{no_verdict}{hint}")
    })?;
    let own = report.diagnostics.iter().map(|problem| {
        let start = problem.range.start;
        format!(
            "Line {}:{} - {}",
            start.line + 1,
            start.character + 1,
            problem.message
        )
    });
    let mut parts: Vec<String> = own.collect();
    // The compiler stops at the first modules that fail, which need not include this file
    let elsewhere = report.elsewhere.iter();
    let elsewhere = elsewhere.map(|one| format!("\n  {}:{} - {}", one.path, one.line, one.title));
    let named: String = elsewhere.take(ERRORS_ELSEWHERE).collect();
    let more = match report.elsewhere.len().saturating_sub(ERRORS_ELSEWHERE) {
        0 => String::new(),
        more => format!("\n  ... and {more} more"),
    };
    if named.is_empty() && parts.is_empty() {
        return Ok("No errors or warnings".to_string());
    }
    if !named.is_empty() {
        let heading = match parts.is_empty() {
            true => {
                "No errors in this file, but the project does not compile. Errors in other files:"
            }
            false => "Errors in other files:",
        };
        parts.push(format!("{heading}{named}{more}"));
    }
    Ok(parts.join("\n\n"))
}

pub(super) fn diagnostics() -> Tool {
    Tool::new(
        "elm_diagnostics",
        "Compile an Elm file and the modules it imports, and get the file's errors. Errors in other files that stop the build are listed by file, line and title. \
         Modules that import the file are not compiled, so ask for the project's entry module to check the whole project. \
         A test module under tests/ is built as elm-test builds it, with the modules in tests/ and the test-dependencies of elm.json.",
        vec![elm_file("Path to the Elm file")],
        run_diagnostics,
    )
    .that_reads()
}

/// A range of a file that a call names
#[derive(Deserialize)]
struct InRange {
    file_path: String,
    start_line: u32,
    start_char: u32,
}

/// The fields that select a range
fn range() -> [Field; 4] {
    [
        count("start_line", "Start line (0-indexed)"),
        column("start_char", "Start character"),
        count("end_line", "End line (0-indexed)"),
        column("end_char", "End character"),
    ]
}

pub(super) fn code_actions() -> Tool {
    let run = |work: &Work, at: InRange| {
        let file = work.open(&at.file_path)?;
        let start = Position::new(at.start_line, at.start_char);
        let fixes = file
            .project
            .index(|index| index.fixes_at(&file.uri, start))?;
        let titles = fixes.iter().map(|fix| format!("\n- {}", fix.title));
        Ok(match titles.collect::<String>() {
            titles if titles.is_empty() => "No code actions available".to_string(),
            titles => format!("Available code actions:{titles}"),
        })
    };
    let input = [vec![elm_file("Path to the Elm file")], range().into()].concat();
    let about = "Get available code actions for a range in an Elm file";
    Tool::new("elm_code_actions", about, input, run).that_reads()
}

#[derive(Deserialize)]
struct Action {
    #[serde(flatten)]
    at: InRange,
    action_title: String,
}

pub(super) fn apply_code_action() -> Tool {
    let run = |work: &Work, Action { at, action_title }: Action| {
        let file = work.open(&at.file_path)?;
        let start = Position::new(at.start_line, at.start_char);
        let fixes = file
            .project
            .index(|index| index.fixes_at(&file.uri, start))?;
        if fixes.is_empty() {
            return refused("No code actions available");
        }
        let Some(fix) = fixes.iter().find(|fix| fix.title == action_title) else {
            let titles: Vec<&str> = fixes.iter().map(|fix| fix.title.as_str()).collect();
            return refused(format!(
                "Action \"{action_title}\" not found. Available: {}",
                titles.join(", ")
            ));
        };
        let changes = [(file.uri.clone(), fix.edits.clone())].into();
        let applied = work.apply(&file.project, &changes)?;
        let files = applied.paths();
        let files = files.map(|(path, edits)| format!("\n{}: {edits} edits", path.display()));
        Ok(format!(
            "Applied \"{action_title}\":{}",
            files.collect::<String>()
        ))
    };
    let title = "Title of the code action to apply";
    let title = Field::new("action_title", Shape::Text, title);
    let file = vec![elm_file("Path to the Elm file")];
    let input = [file, range().into(), vec![title]].concat();
    let about = "Apply a code action to an Elm file";
    Tool::new("elm_apply_code_action", about, input, run)
}

#[derive(Deserialize)]
struct OfType {
    file_path: String,
    type_name: String,
}

pub(super) fn generate_erd() -> Tool {
    let run = |work: &Work,
               OfType {
                   file_path,
                   type_name,
               }: OfType| {
        let file = work.open(&file_path)?;
        let index = |index: &Workspace| index.generate_erd(&type_name, &file.uri);
        let erd = file.project.index(index)?;
        let erd = erd.map_err(|error| format!("Failed to generate ERD: {error}"))?;
        let path = file.project.root.join("erd.mmd");
        let _change = work.service.changes.begin();
        work.call.check()?;
        let written = std::fs::write(&path, erd.to_mermaid());
        written.map_err(|error| format!("Cannot write {}: {error}", path.display()))?;
        Ok(format!(
            "ERD saved to: {}\n\n**Entities:** {} | **Relationships:** {}",
            path.display(),
            erd.entities.len(),
            erd.relationships.len()
        ))
    };
    let input = vec![
        elm_file("Path to the Elm file containing the type definition"),
        Field::new(
            "type_name",
            Shape::Text,
            "Name of the type to generate ERD for (e.g., 'BackendModel')",
        ),
    ];
    Tool::new(
        "elm_generate_erd",
        "Generate a Mermaid ERD (Entity-Relationship Diagram) from an Elm type alias. \
         Recursively includes all referenced types with inferred cardinality relationships. \
         List/Dict/Set → one-to-many, Maybe → optional, direct reference → one-to-one.",
        input,
        run,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{Call, Options, Service};

    #[test]
    fn who_waits_too_long_for_the_compiler_is_told_when_to_ask_again() {
        let told = |ends_with_the_call: bool| {
            let service = Service::new(Options {
                ends_with_the_call,
                ..Options::default()
            });
            compiler_timed_out(&Work::new(&service, &Call::default()))
        };
        let late = "did not finish within 30 seconds, so nothing is known about the code yet.";
        // The next call to a server finds the work of this compiler done
        let to_a_client = told(false);
        assert!(to_a_client.contains(late), "{to_a_client}");
        assert!(to_a_client.ends_with("Make the same call again now or later: it waits for that compiler and then builds what is left"));
        // Two commands would run two compilers
        let to_a_shell = told(true);
        assert!(to_a_shell.contains(late), "{to_a_shell}");
        assert!(to_a_shell.contains(" Wait for it to end before you ask for diagnostics again"));
    }
}
