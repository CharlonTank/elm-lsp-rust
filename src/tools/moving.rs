//! The tool that moves top-level functions and types between two modules, by their
//! lines: it cuts them out of the source file with what only they use there, puts them
//! at the end of the target file, sets both exposing lists right, and rewrites the
//! imports of every other file that names them. The index plans the move.

use lsp_types::TextEdit;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use walkdir::DirEntry;

use super::kept_types::warning_about;
use super::names::check_found;
use super::placed::Declared;
use super::shape::{Field, Shape};
use super::work::{Opened, Work};
use super::{count, elm_file, Tool};
use crate::failure::{refused, Outcome};
use crate::files;
use crate::parallel::in_parallel;
use crate::paths::says_nothing_is_there;
use crate::system::{self, FileId};
use crate::text::changes::with_edits;
use crate::text::code::{is_upper_name, without_lines};
use crate::text::head::{
    bare_name, listed_as, with_exposed, with_import, with_listed, without_exposed, without_listed,
    Head, Places,
};
use crate::text::head_form::head_in_order;
use crate::wording::{listed, name_from, NAMES};
use crate::workspace::{MovePlan, NewCalls, Workspace, TEST_DIRECTORY};
use crate::writing::NewText;

/// What moves, and where to
#[derive(Deserialize)]
struct Moved {
    function_name: String,
    #[serde(default)]
    also: Vec<String>,
    target_module: String,
}

#[derive(Deserialize)]
struct Move {
    file_path: String,
    line: u32,
    #[serde(flatten)]
    moved: Moved,
}

impl Moved {
    fn names(&self) -> impl Iterator<Item = &str> {
        let others = self.also.iter().filter(|name| **name != self.function_name);
        std::iter::once(&self.function_name)
            .chain(others)
            .map(String::as_str)
    }
}

/// How an answer names some declarations
fn quoted<S: AsRef<str>>(names: impl IntoIterator<Item = S>) -> String {
    let names = names.into_iter();
    let names = names.map(|name| format!("\"{}\"", name.as_ref()));
    names.collect::<Vec<_>>().join(", ")
}

/// The module that the text of a file declares
fn module_of(text: &str, file: &Path) -> Outcome<String> {
    match Head::of(text).name() {
        Some(name) => Ok(name.to_string()),
        None => refused(format!(
            "{} declares no module. No file was changed",
            file.display()
        )),
    }
}

/// The file that is at a path, whatever name leads to it, and nothing for what is no file
fn file_at(path: &Path) -> Outcome<Option<FileId>> {
    match system::file_at(path) {
        Ok(found) => Ok(found),
        Err(error) if says_nothing_is_there(&error) => Ok(None),
        // Anything else can be a module that is there and out of reach, which the move
        // must not pass over
        Err(error) => refused(format!(
            "Cannot read {}, so no file was changed. {error}",
            path.display()
        )),
    }
}

/// What a plan says of a file, by the paths that it has the files by. A file can have
/// other names, and one that is not there yet has only its path.
struct ByFile<'p, T> {
    files: HashMap<FileId, &'p T>,
    paths: HashMap<&'p Path, &'p T>,
}

impl<'p, T> ByFile<'p, T> {
    fn of(plan: impl IntoIterator<Item = (&'p String, &'p T)>) -> Outcome<Self> {
        let (mut files, mut paths) = (HashMap::new(), HashMap::new());
        for (path, it) in plan {
            let path = Path::new(path);
            match file_at(path)? {
                Some(file) => files.insert(file, it),
                None => paths.insert(path, it),
            };
        }
        Ok(Self { files, paths })
    }

    fn at(&self, path: &Path) -> Outcome<Option<&'p T>> {
        Ok(match file_at(path)? {
            Some(file) => self.files.get(&file).copied(),
            None => self.paths.get(path).copied(),
        })
    }
}

/// Which files of the project the move has to look at beside its two modules
struct Others<'p> {
    /// Those that are listed, by whatever name they were found first
    seen: HashSet<FileId>,
    /// The paths of those that the move is nothing to
    unrelated: HashSet<&'p Path>,
    source: &'p Path,
    /// The directories of the project's modules
    sources: &'p [PathBuf],
    found: Vec<PathBuf>,
}

impl Others<'_> {
    /// Whether another project lies in a directory, one that does not have the source
    /// among its modules: what it calls by that name is not
    fn is_of_another_project(&self, directory: &Path) -> bool {
        directory.join("elm.json").exists() && {
            let sources = files::directories_of(directory);
            !sources[1..].iter().any(|one| self.source.starts_with(one))
        }
    }

    fn is_entered(&self, entry: &DirEntry) -> bool {
        let is_built = ["elm-stuff", "node_modules"].map(OsStr::new);
        let is_source = || self.sources.iter().any(|it| entry.path().starts_with(it));
        // Beside the sources, a link can lead to anything
        let is_foreign = entry.path_is_symlink() && !is_source();
        !entry.file_type().is_dir()
            || !is_built.contains(&entry.file_name())
                && !is_foreign
                && !self.is_of_another_project(entry.path())
    }

    /// Add the Elm files below a directory. One with several names is listed once.
    fn add_below(&mut self, directory: &Path) -> Outcome<()> {
        let mut files = Vec::new();
        for entry in files::below(directory, |entry| self.is_entered(entry)) {
            match entry {
                Ok(entry) if entry.path().extension().is_some_and(|it| it == "elm") => {
                    files.push(entry.into_path());
                }
                Ok(_) => {}
                Err(error) => {
                    let path = error.path().unwrap_or(directory).to_path_buf();
                    let reason = error.into_io_error();
                    // A link to nothing is no module
                    if !reason.as_ref().is_some_and(says_nothing_is_there) {
                        let reason = reason.map_or(String::new(), |reason| reason.to_string());
                        return refused(format!(
                            "Cannot read {}, so no file was changed. {reason}",
                            path.display()
                        ));
                    }
                }
            }
        }
        for path in files {
            if self.unrelated.contains(path.as_path()) {
                continue;
            }
            if file_at(&path)?.is_some_and(|file| self.seen.insert(file)) {
                self.found.push(path);
            }
        }
        Ok(())
    }
}

/// The text with an import of the module that has the declarations now: the one that the
/// file lacks for what it names with a qualifier, and by name for what it names bare
fn with_calls<'n>(
    text: String,
    module: &str,
    lacking: Option<&str>,
    bare: impl IntoIterator<Item = &'n String>,
    places: Option<&Places>,
) -> String {
    let text = match lacking {
        Some(lacking) => with_import(&text, &format!("import {lacking}"), places),
        None => text,
    };
    let bare = bare.into_iter();
    bare.fold(text, |text, name| with_listed(&text, module, name, places))
}

/// The two modules of a move, and what was asked to go from one to the other
struct Between<'m> {
    names: Vec<&'m str>,
    source: String,
    target: String,
}

impl Between<'_> {
    /// Point a file that names the declarations at their new module. A name with a qualifier
    /// takes that of the new module, which a file without an import of it gets. A file that
    /// names one bare or lists it in an import of the source takes it by name from the new
    /// module instead.
    fn retargeted(&self, text: &str, edits: &[TextEdit], calls: &NewCalls) -> String {
        let mut moved = with_edits(text, edits);
        let mut by_name = Vec::new();
        for name in &self.names {
            if let Some(listed) = listed_as(&moved, name, &self.source) {
                moved = without_listed(&moved, name, &self.source);
                by_name.push(listed);
            }
            let bare = calls.bare.iter().filter(|entry| bare_name(entry) == *name);
            by_name.extend(bare.cloned());
        }
        let lacking = calls.import.as_deref();
        with_calls(moved, &self.target, lacking, &by_name, None)
    }

    /// The target file with the declarations two blank lines below the last line that holds
    /// something. Its own code names them bare, and no import of the source lists them. It
    /// imports what they take names from.
    fn with_moved(&self, text: String, declarations: Vec<String>, plan: &MovePlan) -> String {
        let names = self.names.iter();
        let head = names.fold(text, |text, name| without_listed(&text, name, &self.source));
        // Each import goes in front of the first one, so the last comes first, and they
        // stand in their order
        let imports = plan.target_imports.iter().rev();
        let text = imports.fold(head, |text, module| {
            with_import(&text, &format!("import {module}"), None)
        });
        let items = plan.target_listed.iter();
        let text = items.fold(text, |text, listed| {
            with_listed(&text, &listed.module, &listed.item, None)
        });
        // Blanks behind the last code of a line stay
        let last = text.trim_end().len();
        let end = text[last..].find('\n').map_or(text.len(), |at| last + at);
        let parts = std::iter::once(text[..end].to_string()).chain(declarations);
        parts.collect::<Vec<_>>().join("\n\n\n") + "\n"
    }
}

fn run(work: &Work, asked: Move) -> Outcome<String> {
    let moved = &asked.moved;
    if !moved.target_module.ends_with(".elm") {
        return refused("Target must be the path of an .elm file");
    }
    let file = work.open(&asked.file_path)?;
    // Spelled as the disk spells it before anything is asked of it, as file_path is
    let target = files::as_spelled(&files::absolute(&moved.target_module));
    let target = file.project.place_of(target)?;
    let (symbols, unread) = file.project.index(|index| {
        let parsed = index.parse_uri(file.uri.as_str());
        let unread = parsed.map(|(tree, _)| index.parser.unread_ranges(&tree));
        (index.symbols_in(&file.uri), unread.unwrap_or_default())
    })?;
    let declared = Declared::of(&file.path, &file.text, symbols, unread);
    let found = declared.at(asked.line, &moved.function_name)?;
    let kind = match is_upper_name(&moved.function_name) {
        true => "type",
        false => "function",
    };
    check_found(kind, &moved.function_name, &found.name, asked.line)?;
    // What cannot be placed is told before anything else is asked
    let mut placed = vec![(moved.function_name.as_str(), declared.lines_of(found)?)];
    for name in moved.names().skip(1) {
        placed.push((name, declared.lines_of(declared.named(name)?)?));
    }
    move_declarations(work, &file, &target, &declared, placed)
}

/// Move some of the top-level functions and types of a file, each with its lines, to the
/// module of `target`, with what only they use of all that their module keeps to itself
fn move_declarations(
    work: &Work,
    file: &Opened,
    target: &Path,
    declared: &Declared,
    placed: Vec<(&str, RangeInclusive<usize>)>,
) -> Outcome<String> {
    let names: Vec<&str> = placed.iter().map(|(name, _)| *name).collect();
    let project = &file.project;
    let root = &project.root;
    // A target that is not there yet is made for what moves
    let is_drafted = work
        .draft()
        .is_some_and(|draft| draft.text_of(target).is_some());
    let is_new = !is_drafted && !target.exists();
    let source_module = module_of(&file.text, &file.path)?;
    let present = match is_new {
        true => None,
        false => {
            // Refused where it declares no module, as is a copy that still declares the
            // module it was made from
            let text = work.read(project, target)?;
            module_of(&text, target)?;
            if !is_drafted {
                project.check_known(&project.open(target)?.uri)?;
            }
            Some(text)
        }
    };

    let asked: Vec<String> = names.iter().map(|name| name.to_string()).collect();
    let plan = |index: &Workspace| index.plan_move(&file.path, &asked, target);
    let plan = project.index(plan)?;
    let plan = plan.map_err(|error| format!("Cannot move {}: {error}", quoted(&names)))?;
    let plan = plan.map_err(|reason| {
        format!(
            "Cannot move {}: {reason}. No file was changed",
            quoted(&names)
        )
    })?;
    let edits = ByFile::of(&plan.edits)?;
    let edits_at = |path: &Path| -> Outcome<&[TextEdit]> {
        Ok(edits.at(path)?.map_or(&[], |edits| edits.as_slice()))
    };
    // A move changes no order of names, so that it is refused here or needs no warning
    warning_about(&plan.kept, work.service, root)?;
    // The compiler takes no file without a declaration for a module
    let is_spent = declared.has_only(&plan.moved);
    let target_text = match (&present, &plan.new_target) {
        (Some(text), _) => text.as_ref(),
        (None, Some(text)) => text.as_str(),
        (None, None) => "",
    };
    let between = Between {
        names,
        source: source_module,
        target: module_of(target_text, target)?,
    };
    let (names, source_module) = (&between.names, &between.source);
    let mut places = Vec::new();
    for name in &plan.moved {
        let known = placed.iter().find(|(asked, _)| asked == name);
        places.push(match known {
            Some((_, lines)) => lines.clone(),
            None => declared.lines_of(declared.named(name)?)?,
        });
    }

    // Each declaration as the target writes its names. Every edit stays on its line.
    let as_moved = with_edits(&file.text, edits_at(&file.path)?);
    let as_moved: Vec<&str> = as_moved.split('\n').collect();
    let taken = places
        .iter()
        .map(|lines| as_moved[lines.clone()].join("\n"));
    let appended = with_edits(target_text, edits_at(target)?);
    let appended = between.with_moved(appended, taken.collect(), &plan);
    let exposing = plan.exposed.iter().fold(appended.clone(), |text, item| {
        with_exposed(&text, item).unwrap_or(text)
    });
    let is_exposing = exposing != appended;

    // Source: drop what only the declarations needed of other modules, which all stands
    // above them, and write its uses of them anew. Then cut them, import those that it still
    // uses from the target, and stop exposing them.
    let home_edits = [edits_at(&file.path)?, plan.home_edits.as_slice()].concat();
    let lighter = with_edits(&file.text, &home_edits);
    let lighter = plan.home_unlisted.iter().fold(lighter, |text, listed| {
        without_listed(&text, &listed.item, &listed.module)
    });
    // The head is read from the file as it was. With its first declaration gone, the doc
    // comment of the next one could pass for the module's, and the import would part the two.
    let head = Places::of(&lighter);
    let lines: Vec<&str> = lighter.split('\n').collect();
    let up = declared.length() - lines.len();
    let left = places.iter().rev().fold(lines, |lines, gone| {
        without_lines(&lines, gone.start() - up..=gone.end() - up)
    });
    let NewCalls { bare, import } = &plan.home;
    let (left, lacking) = (left.join("\n"), import.as_deref());
    let calling = with_calls(left, &between.target, lacking, bare, Some(&head));
    // The plan has seen to it that the list keeps a name
    let hiding = names
        .iter()
        .fold(calling.clone(), |text, name| without_exposed(&text, name));

    // Every other file that names one of them or lists it in an import of the source module.
    // All of them are read before the first file is written, so that a file that cannot be
    // read stops the move while nothing has changed yet. The index knows most of them, and
    // those that do not import the source module need no look.
    // A source directory can lie outside the project root, and one inside it is walked with the
    // root. The two modules of the move are no other files, under any of their names: what is
    // written for a link to the target would put the target back as it was, and they would be
    // in no file.
    let directories = files::directories_of(root);
    let sources = [&directories[1..], &[root.join(TEST_DIRECTORY)]].concat();
    let both = [file_at(&file.path)?, file_at(target)?];
    let mut others = Others {
        seen: both.into_iter().flatten().collect(),
        unrelated: plan.unrelated.iter().map(Path::new).collect(),
        source: &file.path,
        sources: &sources,
        found: Vec::new(),
    };
    for directory in &directories {
        others.add_below(directory)?;
    }
    let calls = ByFile::of(&plan.users)?;
    let mut texts = Vec::new();
    for path in others.found {
        let text = work.read(project, &path)?;
        let user = match calls.at(&path)? {
            Some(calls) => Some((calls, edits_at(&path)?)),
            None => None,
        };
        texts.push((path, text, user));
    }
    // Whether a file imports a module of which nothing is left
    let imports_spent = |text: &str| {
        is_spent && text.contains(source_module) && Head::of(text).imports_from(source_module)
    };
    let nothing = NewCalls::default();
    let looked_at = in_parallel(&texts, |(path, text, user)| {
        // A file that the plan does not name, such as one beyond the source directories, can
        // still list one of them in an import. That takes its name and that of its module, and
        // to see that a file lacks one of them takes far less time than to read its imports.
        let names_one = user.is_some()
            || text.contains(source_module) && names.iter().any(|name| text.contains(name));
        let (calls, edits) = user.unwrap_or((&nothing, &[]));
        let changed = names_one.then(|| between.retargeted(text, edits, calls));
        let changed = changed.filter(|changed| **changed != **text);
        let is_importer = imports_spent(changed.as_deref().unwrap_or(text));
        let changed = changed.map(|changed| Arc::from(head_in_order(Some(text), &changed)));
        let changed = changed.map(|changed| NewText {
            path: path.clone(),
            before: Some(Arc::clone(text)),
            text: changed,
        });
        (changed, is_importer)
    });
    let importers = texts.iter().zip(&looked_at);
    let importers = importers.filter(|(_, (_, is_importer))| *is_importer);
    let importers = importers.map(|((path, ..), _)| path.as_path());
    let target_imports = imports_spent(&exposing).then_some(target);
    let importers = importers.chain(target_imports);
    let mut importers: Vec<String> = importers.map(|path| name_from(root, path)).collect();
    importers.sort();

    let users: Vec<NewText> = looked_at
        .into_iter()
        .filter_map(|(changed, _)| changed)
        .collect();
    let others = users.len();
    let target_text = head_in_order(present.as_deref(), &exposing);
    let mut written = vec![NewText {
        path: target.to_path_buf(),
        before: present,
        text: target_text.into(),
    }];
    if !is_spent {
        let source = NewText {
            path: file.path.clone(),
            before: Some(Arc::clone(&file.text)),
            text: head_in_order(Some(&file.text), &hiding).into(),
        };
        written.insert(0, source);
    }
    written.extend(users);
    work.write(project, written, false)?;

    let kind = match names.iter().filter(|name| is_upper_name(name)).count() {
        0 => "function",
        types if types == names.len() => "type",
        _ => "declaration",
    };
    let what = if names.len() > 1 {
        format!("{kind}s")
    } else {
        kind.to_string()
    };
    let is_asked = |name: &&String| names.contains(&name.as_str());
    let along: Vec<&String> = plan.moved.iter().filter(|name| !is_asked(name)).collect();
    let mut notes = Vec::new();
    if !along.is_empty() {
        let along = quoted(along);
        notes.push(format!("Moved along what only the {what} used: {along}"));
    }
    if is_spent {
        let importers = match importers.is_empty() {
            true => String::new(),
            false => format!(
                ", with the import of it that is left in {}",
                listed(&importers, NAMES, "more")
            ),
        };
        notes.push(format!(
            "Left {} as it was, since a module cannot be empty. Nothing of it is used any more, so delete it{importers}",
            file.path.display()
        ));
    }
    for note in &notes {
        work.note(note);
    }
    let did = |is_done: bool, what: String| is_done.then_some(what);
    let is_lighter = !plan.home_edits.is_empty() || !plan.home_unlisted.is_empty();
    let target_path = target.display();
    let steps = [
        did(!is_spent, format!("Removed {what} from source file")),
        Some(match is_new {
            true => format!("Made {target_path} for the {what}"),
            false => format!("Added {what} to target file"),
        }),
        // A list that needed no change gets no line, such as one that exposes everything or
        // one that never held them
        did(
            !is_spent && hiding != calling,
            "Updated source module's exposing list".to_string(),
        ),
        did(
            is_exposing,
            "Updated target module's exposing list".to_string(),
        ),
        did(
            !plan.target_imports.is_empty(),
            format!(
                "Imported in target module: {}",
                plan.target_imports.join("; ")
            ),
        ),
        did(
            !is_spent && is_lighter,
            format!("Removed the imports of source module that only the {what} needed"),
        ),
        Some(format!("Updated imports in {others} other file(s).")),
    ];
    let steps = notes.into_iter().chain(steps.into_iter().flatten());
    let steps: String = steps.map(|step| format!("- {step}\n")).collect();
    Ok(format!(
        "Successfully moved {} from {source_module} to {}.\n{steps}\
         All bare/qualified calls, exposing lists, and imports updated across the project. Skip git diff/grep; run the compiler once and stop if it passes.",
        quoted(names),
        between.target
    ))
}

pub(super) fn move_function() -> Tool {
    let input = vec![
        elm_file("Path to the source file containing the function or type"),
        count(
            "line",
            "A line of it, from the type signature of a function to the end of its body (0-indexed)",
        ),
        count(
            "character",
            "Character position on that line (0-indexed). Not needed: it is found by its line",
        )
        .optional(),
        Field::new(
            "function_name",
            Shape::Text,
            "Expected name (must match the function or type on that line)",
        ),
        Field::new(
            "also",
            Shape::list(Shape::Text).or_its_json(),
            "The names of other top-level functions and types of the file that move along (e.g., '[\"greet\", \"Person\"]')",
        )
        .optional(),
        Field::new(
            "target_module",
            Shape::Text,
            "Path to the target module file (e.g., \"src/Utils/Helpers.elm\")",
        ),
    ];
    Tool::new(
        "elm_move_function",
        "Move a top-level function or type from one module to another, or several at once with `also`. What only they use of all that the old module \
         keeps to itself, functions and types, goes along. Everything names the new module afterwards. A name with a qualifier, \
         as in `Utils.greet`, takes the qualifier of that module's import of the new module, and a module without such an import gets \
         one, under the alias that the project has for the new module. A module that names it bare or lists it in an import, as in `import Utils exposing (greet)`, takes it by name \
         from the new module instead. The old module imports it only where it still uses it. In the new module it names what \
         it uses through that module's imports. What those do not give comes along as the old module imports it, under the same alias and by \
         the same names, unless these mean something else there. An import that only it used goes, in the old module and in those \
         that used it. The move is refused, and no file changes, where it would \
         close an import cycle, where the new module cannot reach a name that it uses, such as one that its old module does not \
         expose and uses elsewhere as well, where one of its names and one of the new module would \
         clash, and where it updates a record that the new module can name only with a qualifier. A target file that is not there yet is made. \
         Run diagnostics on the project's entry module afterwards",
        input,
        run,
    )
    .doing(|moved: Moved| {
        let target = Path::new(&moved.target_module).file_name();
        let target = target.map_or(moved.target_module.clone(), |name| {
            name.to_string_lossy().into_owned()
        });
        let names: Vec<&str> = moved.names().collect();
        format!("move {} to {target}", names.join(", "))
    })
}
