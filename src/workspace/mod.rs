use icu_normalizer::ComposingNormalizerBorrowed;
use icu_properties::{props::GeneralCategory, CodePointMapData};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};
use tower_lsp::lsp_types::*;
use walkdir::WalkDir;

use crate::document::ElmSymbol;
use crate::elm_scan::{scan_elm_file, ScannedFile};
use crate::field_inference::PackageCache;
use crate::parallel::in_parallel;
use crate::parser::{child_of_kind, range_of, ElmParser, TreeCache};
use symbol_table::SymbolTable;

mod bindings;
mod code_actions;
mod erd;
mod field_operations;
mod file_operations;
mod kept_types;
mod move_function;
mod resolve;
mod symbol_table;
#[cfg(test)]
pub(crate) mod test_support;
mod types;
mod variant_operations;

pub use bindings::LocalRename;
pub use code_actions::CodeFix;
pub use resolve::{Namespace, Target};
pub use types::*;

/// True when an elm.json lists a lamdera/* package, directly or indirectly.
/// That makes the project a Lamdera project.
pub fn depends_on_lamdera(elm_json: &serde_json::Value) -> bool {
    ["direct", "indirect"].iter().any(|kind| {
        elm_json["dependencies"][kind]
            .as_object()
            .is_some_and(|packages| packages.keys().any(|name| name.starts_with("lamdera/")))
    })
}

/// The compilers to build a project with, in the order to try them. A
/// Lamdera project needs `lamdera`, every other one `elm`. The other one
/// stands in on a machine that has only one of them.
pub fn compilers_for(elm_json: &serde_json::Value) -> [&'static str; 2] {
    if depends_on_lamdera(elm_json) {
        ["lamdera", "elm"]
    } else {
        ["elm", "lamdera"]
    }
}

/// What a call says when the elm.json of its project cannot be read
pub fn unreadable_elm_json(root: &Path, reason: impl std::fmt::Display) -> String {
    format!(
        "Cannot read {}: {}.",
        root.join("elm.json").display(),
        reason
    )
}

/// The version that a compiler on PATH reports, `None` where it cannot be
/// started. It is asked once, as the answer stays the same while the server runs.
fn compiler_version(compiler: &str) -> Option<String> {
    static VERSIONS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Option<String>>>> =
        std::sync::OnceLock::new();
    let versions = VERSIONS.get_or_init(Default::default);
    if let Some(version) = versions.lock().ok()?.get(compiler) {
        return version.clone();
    }
    let version = std::process::Command::new(compiler)
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|version| {
            !version.is_empty() && version.chars().all(|c| c.is_ascii_digit() || c == '.')
        });
    versions
        .lock()
        .ok()?
        .insert(compiler.to_string(), version.clone());
    version
}

/// Indexed metadata of a source file (obtained by fast scanning or tree-sitter fallback).
pub struct Parsed {
    pub module_name: Option<String>,
    pub imports: Vec<ImportInfo>,
    pub exposing: ExposingInfo,
    pub symbols: Vec<ElmSymbol>,
    /// Optional syntax tree when a tree-sitter fallback ran (never retained across the whole index).
    pub tree: Option<Arc<tree_sitter::Tree>>,
}

/// A source file as the index takes it in, scanned where it can be
struct ReadFile {
    uri: Url,
    content: Arc<str>,
    parsed: Option<Parsed>,
}

/// Read and scan one source file without retaining a syntax tree
fn read_file(parser: &ElmParser, path: &Path) -> anyhow::Result<ReadFile> {
    let content: Arc<str> = Arc::from(std::fs::read_to_string(path)?);
    let uri = Url::from_file_path(path).map_err(|_| anyhow::anyhow!("Invalid path"))?;
    let parsed = Workspace::scan_or_parse_file(parser, &content);
    Ok(ReadFile {
        uri,
        content,
        parsed,
    })
}

/// How many files are read and scanned at once before they enter the index,
/// at startup and after changes.
pub const FILES_PER_GROUP: usize = 64;

/// The directories of ELM_HOME where the compiler that builds the project
/// keeps the packages it downloads, then the one of elm 0.19.1. Each compiler
/// keeps them under the version it reports, elm 0.19.1 under 0.19.1 and a
/// recent lamdera under 0.19.3, so the two do not share them. The first of
/// `compilers` that can be started builds the project, as for diagnostics.
fn package_caches_of(elm_home: &Path, compilers: &[&str]) -> Vec<PathBuf> {
    let mut caches: Vec<PathBuf> = Vec::new();
    let versions = compilers
        .iter()
        .find_map(|compiler| compiler_version(compiler))
        .into_iter()
        // Where neither compiler can be started, the place of elm 0.19.1
        .chain(std::iter::once("0.19.1".to_string()));
    for version in versions {
        let cache = elm_home.join(version).join("packages");
        if !caches.contains(&cache) {
            caches.push(cache);
        }
    }
    caches
}

/// The directory of a package in the first of `caches` that holds it: the
/// version that elm.json names, or for a range the newest version there is.
fn package_in(caches: &[PathBuf], name: &str, version: &str) -> Option<PathBuf> {
    caches.iter().find_map(|cache| {
        let package = name
            .split('/')
            .fold(cache.clone(), |dir, part| dir.join(part));
        let exact = package.join(version);
        if exact.join("src").is_dir() {
            return Some(exact);
        }
        let mut versions: Vec<PathBuf> = std::fs::read_dir(&package)
            .ok()?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.join("src").is_dir())
            .collect();
        versions.sort_by_key(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| {
                    n.split('.')
                        .map(|part| part.parse::<u32>().unwrap_or(0))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        });
        versions.pop()
    })
}

/// The path without its "." and ".." parts, worked out from the text alone.
pub(crate) fn normalized(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                plain.pop();
            }
            other => plain.push(other.as_os_str()),
        }
    }
    plain
}

/// The place that `listed` names when it is read from the directory `from`,
/// without "." and ".." in it, so a file there has one name in the index.
/// ".." is read as the file system reads it, and as the compiler therefore
/// does: behind a link it is the directory above the one the link leads to,
/// where the text alone says it is the one the link lies in. With
/// home/app a link to data/app, "../shared" is data/shared.
pub(crate) fn resolved_from(from: &Path, listed: &Path) -> PathBuf {
    use std::path::Component;
    let mut place = from.to_path_buf();
    for component in listed.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if place.is_symlink() {
                    if let Ok(real) = place.canonicalize() {
                        place = real;
                    }
                }
                place.pop();
            }
            Component::Normal(part) => place.push(part),
            // A path that starts at the root of the file system leaves `from` behind
            start => place = PathBuf::from(start.as_os_str()),
        }
    }
    place
}

/// What tells a file from every other on this machine, however its path is
/// spelled. A link has one of its own, apart from the file it leads to.
/// `None` where nothing is at the path, and on a system that has no such
/// thing to tell.
#[cfg(unix)]
fn identity_of(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let entry = path.symlink_metadata().ok()?;
    Some((entry.dev(), entry.ino()))
}

#[cfg(not(unix))]
fn identity_of(_path: &Path) -> Option<(u64, u64)> {
    None
}

/// True when two paths name one file: they are one path, or two spellings of
/// it on a file system that ignores letter case, or the form an accent is
/// written in. A file is no copy of itself, whatever a client calls it.
pub(crate) fn is_same_file(one: &Path, other: &Path) -> bool {
    one == other || identity_of(one).is_some_and(|identity| identity_of(other) == Some(identity))
}

/// `path` with its parts as the disk spells them, from where it leaves
/// `known`, a path that is spelled as its files are. A file system that
/// ignores case reads "SRC" in elm.json as the directory src, and the index
/// knows a file by one spelling, the one a client names it by.
pub(crate) fn as_spelled_on_disk(path: &Path, known: &Path) -> PathBuf {
    let shared = path
        .components()
        .zip(known.components())
        .take_while(|(ours, theirs)| ours == theirs)
        .count();
    let mut spelled: PathBuf = path.components().take(shared).collect();
    for component in path.components().skip(shared) {
        let part = component.as_os_str();
        let listed = name_listed_in(&spelled, part);
        spelled.push(listed.as_deref().unwrap_or(part));
    }
    spelled
}

/// The name that a directory lists for the entry it also finds under `name`,
/// another spelling of it. `None` where the directory lists `name` itself,
/// and where nothing is found under it: a file system that tells "SRC" from
/// "src" has no SRC to offer when it holds a src.
fn name_listed_in(directory: &Path, name: &OsStr) -> Option<OsString> {
    let wanted = identity_of(&directory.join(name))?;
    let mut listed = Vec::new();
    for entry in std::fs::read_dir(directory).ok()?.flatten() {
        if entry.file_name() == name {
            return None;
        }
        listed.push(entry.file_name());
    }
    listed
        .into_iter()
        .find(|other| identity_of(&directory.join(other)) == Some(wanted))
}

/// Whether a directory or a file, without its extension, can be one part of
/// a module name: an upper-case letter, then letters, the digits 0 to 9 and
/// underscores. A letter is one of any script, as it is for the compiler,
/// which builds a module Été. What only looks like a letter is none for
/// either: a numeral such as Ⅷ, a mark that joins the letter in front of
/// it, a letter in a square. The compiler also takes a name that starts with
/// one of the few letters that are two capitals in one, ǅ. The grammar that
/// the index reads a file with does not, so no tool gives a module such a
/// name.
pub(crate) fn is_module_segment(name: &str) -> bool {
    use GeneralCategory::*;
    let category_of = CodePointMapData::<GeneralCategory>::new();
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| category_of.get(first) == UppercaseLetter)
        && chars.all(|c| {
            c.is_ascii_digit()
                || c == '_'
                || matches!(
                    category_of.get(c),
                    UppercaseLetter
                        | LowercaseLetter
                        | TitlecaseLetter
                        | ModifierLetter
                        | OtherLetter
                )
        })
}

/// The module name that a path below a source directory spells, with dots
/// for the separators and every accent as one letter. The error is the part
/// that can be no part of a name, or nothing where the path names no file.
fn module_name_below(below: &Path) -> Result<String, Option<String>> {
    let segments: Vec<String> = below
        .with_extension("")
        .components()
        .map(|component| composed(&component.as_os_str().to_string_lossy()))
        .collect();
    if let Some(odd) = segments.iter().find(|segment| !is_module_segment(segment)) {
        return Err(Some(odd.clone()));
    }
    if segments.is_empty() {
        return Err(None);
    }
    Ok(segments.join("."))
}

/// A name with every accent written as one letter, the form a module's name
/// has for the compiler. A disk can keep the same name as a letter with a
/// mark behind it, and finds it under either form.
pub(crate) fn composed(name: &str) -> String {
    ComposingNormalizerBorrowed::new_nfc()
        .normalize(name)
        .into_owned()
}

/// Why a file is not there for the index to read.
enum Absent {
    /// Nothing is at the path, or a link that leads nowhere
    Gone,
    /// Something is, and it cannot be looked at. Carries the reason.
    Hidden(String),
}

/// Whether an error says that nothing is at a path: no entry of that name,
/// or a plain file where one of the directories on the way would have to be.
fn says_nothing_is_there(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// Look at a path the way a read of it would, following links: `Ok` when a
/// file is there. A missing permission on a directory above it must not pass
/// for a missing file, or the index would drop a module that is still there.
fn file_at(path: &Path) -> Result<(), Absent> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(Absent::Gone),
        Err(e) if says_nothing_is_there(&e) => Err(Absent::Gone),
        Err(e) => Err(Absent::Hidden(e.to_string())),
    }
}

/// How a source file looked when the index last read it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FileStamp {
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
    fn of(path: &Path) -> Option<Self> {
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

    /// Whether a file with this stamp is known to have changed since
    fn is_outdated(&self, path: &Path) -> bool {
        !Self::of(path).is_some_and(|now| (now.modified, now.len) == (self.modified, self.len))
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

/// Represents an Elm module with its symbols and metadata
#[derive(Debug, Clone)]
pub struct ElmModule {
    pub path: PathBuf,
    pub module_name: String,
    pub symbols: Vec<ElmSymbol>,
    pub imports: Vec<ImportInfo>,
    pub exposing: ExposingInfo,
    /// The numbers of the symbols in `Workspace::symbols`
    symbol_numbers: std::ops::Range<u64>,
}

#[derive(Debug, Clone)]
pub struct ImportInfo {
    pub module_name: String,
    pub alias: Option<String>,
    pub exposing: ExposingInfo,
}

#[derive(Debug, Clone)]
pub enum ExposingInfo {
    All,
    Explicit(Vec<String>),
}

/// The 11 implicit imports every Elm module receives by default.
pub(super) fn default_import_infos() -> Vec<ImportInfo> {
    let explicit = |items: &[&str]| {
        ExposingInfo::Explicit(items.iter().map(|item| (*item).to_string()).collect())
    };
    let import = |module: &str, alias: Option<&str>, exposing| ImportInfo {
        module_name: module.to_string(),
        alias: alias.map(str::to_string),
        exposing,
    };
    vec![
        import("Basics", None, ExposingInfo::All),
        import("List", None, explicit(&["List", "(::)"])),
        import("Maybe", None, explicit(&["Maybe(..)"])),
        import("Result", None, explicit(&["Result(..)"])),
        import("String", None, explicit(&["String"])),
        import("Char", None, explicit(&["Char"])),
        import("Tuple", None, explicit(&[])),
        import("Debug", None, explicit(&[])),
        import("Platform", None, explicit(&["Program"])),
        import("Platform.Cmd", Some("Cmd"), explicit(&["Cmd"])),
        import("Platform.Sub", Some("Sub"), explicit(&["Sub"])),
    ]
}

/// Names exposed unqualified by Elm's implicit default imports (`elm/core`),
/// used as a fallback when `elm/core` is absent from the local package cache.
pub(super) fn is_core_default_name(name: &str, namespace: Namespace) -> bool {
    match namespace {
        Namespace::Type => matches!(
            name,
            "Int"
                | "Float"
                | "Bool"
                | "Order"
                | "Never"
                | "List"
                | "Maybe"
                | "Result"
                | "String"
                | "Char"
                | "Program"
                | "Cmd"
                | "Sub"
        ),
        Namespace::Constructor => matches!(
            name,
            "True" | "False" | "LT" | "EQ" | "GT" | "Just" | "Nothing" | "Ok" | "Err"
        ),
        Namespace::Value => matches!(
            name,
            "toFloat"
                | "round"
                | "floor"
                | "ceiling"
                | "truncate"
                | "max"
                | "min"
                | "compare"
                | "not"
                | "xor"
                | "modBy"
                | "remainderBy"
                | "negate"
                | "abs"
                | "clamp"
                | "sqrt"
                | "logBase"
                | "e"
                | "pi"
                | "cos"
                | "sin"
                | "tan"
                | "acos"
                | "asin"
                | "atan"
                | "atan2"
                | "degrees"
                | "radians"
                | "turns"
                | "toPolar"
                | "fromPolar"
                | "isNaN"
                | "isInfinite"
                | "identity"
                | "always"
                | "never"
        ),
    }
}

/// Global symbol entry in the index
#[derive(Debug, Clone)]
pub struct GlobalSymbol {
    pub name: String,
    pub module_name: String,
    pub kind: SymbolKind,
    pub definition_uri: Url,
    pub definition_range: Range,
}

impl GlobalSymbol {
    fn new(symbol: &ElmSymbol, module_name: &str, uri: &Url) -> Self {
        GlobalSymbol {
            name: symbol.name.clone(),
            module_name: module_name.to_string(),
            kind: symbol.kind,
            definition_uri: uri.clone(),
            definition_range: symbol.definition_range,
        }
    }
}

/// The directory of the test modules, beside elm.json, where elm-test looks
/// for them.
pub const TEST_DIRECTORY: &str = "tests";

/// Protected files in Lamdera projects that should not be renamed/moved
const LAMDERA_PROTECTED_FILES: &[&str] = &["Env.elm", "Types.elm", "Frontend.elm", "Backend.elm"];

/// Protected type names in Lamdera projects that should not be renamed
const LAMDERA_PROTECTED_TYPES: &[&str] = &[
    "FrontendMsg",
    "BackendMsg",
    "ToBackend",
    "ToFrontend",
    "FrontendModel",
    "BackendModel",
];

/// A file's text with edits made in it, which do not overlap. They are made as
/// the MCP server makes them: from the last position to the first, and of two at
/// one position the later one in the list first. Columns count bytes.
fn text_with_edits(source: &str, edits: &[TextEdit]) -> String {
    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(source.match_indices('\n').map(|(at, _)| at + 1))
        .collect();
    let offset =
        |position: Position| line_starts[position.line as usize] + position.character as usize;
    let mut sorted: Vec<&TextEdit> = edits.iter().collect();
    sorted.sort_by_key(|edit| std::cmp::Reverse(edit.range.start));
    let mut text = source.to_string();
    for edit in sorted {
        text.replace_range(
            offset(edit.range.start)..offset(edit.range.end),
            &edit.new_text,
        );
    }
    text
}

/// Whether a file lies under Evergreen, where Lamdera keeps the types of the
/// versions that are deployed. No refactoring changes one.
fn is_evergreen(path: &Path) -> bool {
    path.to_string_lossy().contains("/Evergreen/")
}

/// The workspace index - tracks all symbols across all files
pub struct Workspace {
    pub root_path: PathBuf,
    pub source_dirs: Vec<PathBuf>,
    pub modules: HashMap<String, ElmModule>,
    pub symbols: SymbolTable,
    /// The name of the module that each file in `modules` holds, by its path
    module_at: HashMap<PathBuf, String>,
    pub parser: ElmParser,
    /// The text of each file of the index, by its URI (no persistent syntax trees).
    sources: HashMap<String, Arc<str>>,
    /// Bounded LRU cache of syntax trees parsed on demand.
    tree_cache: Mutex<TreeCache>,
    pub is_lamdera_project: bool,
    /// Symbols from external packages (indexed lazily on first lookup)
    external_symbols: OnceLock<HashMap<String, Vec<GlobalSymbol>>>,
    /// Cached parsed Elm package modules shared across field inference calls
    pub(crate) package_cache: PackageCache,
    /// The source files as the index last read them
    file_stamps: HashMap<PathBuf, Option<FileStamp>>,
    /// elm.json as it was read, or `None` when there was none
    elm_json_text: Option<String>,
    /// The source directories as elm.json lists them, to be spelled again
    /// when the disk may have changed
    listed_source_dirs: Vec<String>,
    /// Source files that could not be read, each with the reason. The index
    /// knows nothing of them, so a refactoring would pass them over.
    unreadable: BTreeMap<PathBuf, String>,
    /// What the last walk of the source directories could not look at, each
    /// with the reason: a directory it could not list, or a file it could not
    /// tell from a missing one. What lies there is unknown to the index.
    hidden: Vec<(PathBuf, String)>,
    /// Files that wait for a module name which another file holds, each with
    /// that name. Two files can declare one module for a while, a copy that
    /// is not yet renamed for one, and `modules` has room for one of them.
    /// A waiting file is known to the index and not read into it.
    displaced: BTreeMap<PathBuf, String>,
}

impl Workspace {
    pub fn new(root_path: PathBuf) -> Self {
        Self {
            root_path,
            source_dirs: Vec::new(),
            modules: HashMap::new(),
            symbols: SymbolTable::default(),
            module_at: HashMap::new(),
            parser: ElmParser::new(),
            sources: HashMap::new(),
            tree_cache: Mutex::new(TreeCache::default()),
            is_lamdera_project: false,
            external_symbols: OnceLock::new(),
            package_cache: PackageCache::default(),
            file_stamps: HashMap::new(),
            elm_json_text: None,
            listed_source_dirs: Vec::new(),
            unreadable: BTreeMap::new(),
            hidden: Vec::new(),
            displaced: BTreeMap::new(),
        }
    }

    /// Check if a symbol name is a protected Lamdera type that cannot be renamed
    pub fn is_protected_lamdera_type(&self, name: &str) -> bool {
        self.is_lamdera_project && LAMDERA_PROTECTED_TYPES.contains(&name)
    }

    /// Iterate over non-Evergreen modules with their URIs
    fn iter_non_evergreen_modules(&self) -> impl Iterator<Item = (&ElmModule, Url)> {
        self.modules.values().filter_map(|module| {
            if is_evergreen(&module.path) {
                return None;
            }
            Url::from_file_path(&module.path)
                .ok()
                .map(|uri| (module, uri))
        })
    }

    /// Sort text edits in reverse order (bottom to top) within each file
    /// to avoid offset issues when applying edits sequentially
    pub(super) fn sort_edits_reverse(changes: &mut HashMap<Url, Vec<TextEdit>>) {
        for edits in changes.values_mut() {
            edits.sort_by(|a, b| {
                b.range
                    .start
                    .line
                    .cmp(&a.range.start.line)
                    .then_with(|| b.range.start.character.cmp(&a.range.start.character))
            });
        }
    }

    /// Initialize workspace by reading elm.json and indexing all files
    pub fn initialize(&mut self) -> anyhow::Result<()> {
        // Read elm.json to find source directories
        self.elm_json_text = self.read_elm_json()?;
        if let Some(content) = self.elm_json_text.clone() {
            self.parse_elm_json(&content)?;
        } else {
            // Default to src/ if no elm.json
            self.listed_source_dirs = vec!["src".to_string()];
            self.spell_source_directories();
        }

        // Index all .elm files (external packages are indexed lazily on demand)
        self.index_all_files()?;

        Ok(())
    }

    /// A source directory as the index names it: the place the file system
    /// finds for what elm.json lists, spelled as the disk spells it from
    /// where it leaves the project root.
    fn source_directory(&self, dir: &str) -> PathBuf {
        as_spelled_on_disk(
            &resolved_from(&self.root_path, Path::new(dir)),
            &self.root_path,
        )
    }

    /// Work out the source directories from what elm.json lists. That is
    /// done again at each comparison with the disk: a directory for generated
    /// code can come into being later, in another letter case than elm.json
    /// has for it.
    fn spell_source_directories(&mut self) {
        self.source_dirs = self
            .listed_source_dirs
            .iter()
            .map(|dir| self.source_directory(dir))
            .collect();
        // elm-test compiles the modules in tests beside the source directories,
        // and they import the project's modules, so a rename has to reach them.
        // A test module is named by its path below tests, as elm-test names it.
        let tests = self.source_directory(TEST_DIRECTORY);
        if tests.is_dir() && !self.source_dirs.iter().any(|dir| is_same_file(dir, &tests)) {
            self.source_dirs.push(tests);
        }
    }

    fn parse_elm_json(&mut self, content: &str) -> anyhow::Result<()> {
        let json: serde_json::Value = serde_json::from_str(content)?;

        // Detect Lamdera project by checking for lamdera/* dependencies
        self.is_lamdera_project = depends_on_lamdera(&json);
        if self.is_lamdera_project {
            tracing::info!("Detected Lamdera project");
        }

        // An application lists its source directories. A package has none to
        // list and keeps its modules in src. A directory that is not there yet
        // is kept as well: generated sources appear after the server started,
        // and the walk passes over what does not exist.
        self.listed_source_dirs = match json
            .get("source-directories")
            .and_then(|dirs| dirs.as_array())
        {
            Some(dirs) => dirs
                .iter()
                .filter_map(|dir| dir.as_str())
                .map(str::to_string)
                .collect(),
            None => vec!["src".to_string()],
        };
        self.spell_source_directories();

        Ok(())
    }

    /// The package caches to read the packages of the project from, see `package_caches_of`
    fn package_caches(elm_json: &serde_json::Value) -> Vec<PathBuf> {
        package_caches_of(&Self::get_elm_home(), &compilers_for(elm_json))
    }

    /// Get the Elm home directory (~/.elm or ELM_HOME)
    fn get_elm_home() -> PathBuf {
        if let Ok(elm_home) = std::env::var("ELM_HOME") {
            PathBuf::from(elm_home)
        } else if let Some(home) = dirs::home_dir() {
            home.join(".elm")
        } else {
            PathBuf::from(".elm")
        }
    }

    /// Symbols of the packages in the versions that elm.json names, indexed lazily
    /// on first lookup (for go-to-definition and external import resolution).
    pub fn external_symbols(&self) -> &HashMap<String, Vec<GlobalSymbol>> {
        self.external_symbols
            .get_or_init(|| self.load_external_packages())
    }

    /// Index the symbols of the packages in the versions that elm.json names.
    fn load_external_packages(&self) -> HashMap<String, Vec<GlobalSymbol>> {
        let mut symbols: HashMap<String, Vec<GlobalSymbol>> = HashMap::new();
        let json = self.elm_json();
        let caches = Self::package_caches(&json);
        let mut packages: Vec<PathBuf> = Vec::new();
        for section in ["dependencies", "test-dependencies"] {
            for group in ["direct", "indirect"] {
                let listed = json[section][group].as_object();
                for (name, version) in listed.into_iter().flatten() {
                    let Some(version) = version.as_str() else {
                        continue;
                    };
                    let sources = caches
                        .iter()
                        .map(|cache| cache.join(name).join(version).join("src"))
                        .find(|path| path.exists());
                    // A test-dependency can be a dependency as well
                    packages.extend(sources.filter(|path| !packages.contains(path)));
                }
            }
        }
        let files: Vec<PathBuf> = packages
            .iter()
            .flat_map(|package| WalkDir::new(package).into_iter().flatten())
            .map(|entry| entry.into_path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "elm"))
            .collect();
        // Read on several threads, and entered in the order of the files
        let read = in_parallel(&files, |path| self.read_external_file(path));
        for (module_name, uri, file_symbols) in read.into_iter().flatten() {
            for symbol in file_symbols {
                let global = GlobalSymbol::new(&symbol, &module_name, &uri);
                for name in [format!("{}.{}", module_name, symbol.name), symbol.name] {
                    symbols.entry(name).or_default().push(global.clone());
                }
            }
        }
        symbols
    }

    /// The module name, the URI and the symbols of a package's file, which
    /// enter the index under their names alone and with the module in front
    fn read_external_file(&self, path: &Path) -> Option<(String, Url, Vec<ElmSymbol>)> {
        let content = std::fs::read_to_string(path).ok()?;
        let uri = Url::from_file_path(path).ok()?;
        if let Some(scanned) = scan_elm_file(&content) {
            return Some((scanned.module_name?, uri, scanned.symbols));
        }
        let tree = self.parser.parse(&content)?;
        let module_name = Self::extract_module_name_from(&tree, &content)?;
        let mut symbols = self.parser.extract_symbols(&tree, &content);
        symbols.retain(|s| s.is_top_level);
        Some((module_name, uri, symbols))
    }

    /// What elm.json holds, nothing where there is none
    fn elm_json(&self) -> serde_json::Value {
        self.elm_json_text
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or_default()
    }

    /// The .elm files in the source directories. A Lamdera project's
    /// Evergreen snapshots are left out. What cannot be looked at is noted,
    /// because the answer is short of it.
    fn source_files(&mut self) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut hidden = Vec::new();

        for source_dir in &self.source_dirs {
            // No part of a module's name starts with a dot, so below a source directory
            // nothing that does is a module or leads to one. macOS keeps ._Main.elm beside
            // Main.elm on a volume without extended attributes, and it is no text.
            let walk = WalkDir::new(source_dir).into_iter().filter_entry(|entry| {
                entry.depth() == 0 || !entry.file_name().to_string_lossy().starts_with('.')
            });
            for entry in walk {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        // What is not there has nothing to read, such as a
                        // source directory that is still to be generated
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

                if self.is_lamdera_project && path.iter().any(|part| part == "Evergreen") {
                    continue;
                }
                let is_elm = path.extension().is_some_and(|ext| ext == "elm");
                if !is_elm {
                    continue;
                }

                // Links are followed, so a link to nothing is left out, such as one
                // to a module that is still to be generated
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

    /// The text of elm.json, or `None` when the project has none. A file
    /// that is there and cannot be read is an error: taking it for a missing
    /// one would index another project than the one on disk.
    fn read_elm_json(&self) -> std::io::Result<Option<String>> {
        match std::fs::read_to_string(self.root_path.join("elm.json")) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Whether elm.json reads differently now than when the index was built.
    /// The source directories and the dependencies come from it, so the index
    /// has to be built anew. The file is small, and its text tells more
    /// reliably than its modification time.
    pub fn elm_json_changed(&self) -> bool {
        !self
            .read_elm_json()
            .is_ok_and(|text| text == self.elm_json_text)
    }

    /// Note that a source file could not be read. It gets no stamp, so the
    /// next comparison reports it again.
    pub fn mark_unreadable(&mut self, path: &Path, reason: String) {
        self.file_stamps.insert(path.to_path_buf(), None);
        self.unreadable.insert(path.to_path_buf(), reason);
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

    /// Compare the source files on disk with what the index last read, and
    /// remember how they look now. The caller brings the index up to date.
    pub fn take_disk_changes(&mut self) -> DiskChanges {
        self.spell_source_directories();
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

    /// Those of some files that were written, or deleted, since the last
    /// comparison. What is computed from the index is for the texts from before.
    pub fn changed_on_disk<'p>(&self, paths: &'p [PathBuf]) -> Vec<&'p PathBuf> {
        let stamp = |path: &PathBuf| self.file_stamps.get(path).copied().flatten();
        let is_changed = |path: &&PathBuf| stamp(path).is_some_and(|it| it.is_outdated(path));
        paths.iter().filter(is_changed).collect()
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

    /// The name a module must have to live at `path`: the path below its
    /// source directory, with dots for the separators and every accent as
    /// one letter, whichever form the disk keeps it in. An error when the path
    /// is in no source directory, or a part of it can be no part of a name.
    pub(crate) fn module_name_at(&self, path: &Path) -> anyhow::Result<String> {
        // Of nested source directories, the innermost holds the file
        let below = self
            .source_dirs
            .iter()
            .filter_map(|dir| path.strip_prefix(dir).ok())
            .min_by_key(|below| below.components().count());
        let Some(below) = below else {
            let listed: Vec<String> = self
                .source_dirs
                .iter()
                .map(|dir| {
                    dir.strip_prefix(&self.root_path)
                        .unwrap_or(dir)
                        .display()
                        .to_string()
                })
                .collect();
            anyhow::bail!(
                "{} is in no source directory of elm.json ({})",
                path.display(),
                listed.join(", ")
            );
        };

        match module_name_below(below) {
            Ok(name) => Ok(name),
            Err(Some(odd)) => anyhow::bail!(
                "\"{}\" cannot be part of a module name. Below the source directory, every directory and the file need a name that starts with an upper-case letter and holds only letters, digits and underscores",
                odd
            ),
            Err(None) => anyhow::bail!("{} names no file", path.display()),
        }
    }

    /// Index all .elm files in the workspace
    pub fn index_all_files(&mut self) -> anyhow::Result<()> {
        let files_to_index = self.source_files();
        // Stamped before the files are read, so a change in between shows up as one later
        self.file_stamps = files_to_index
            .iter()
            .map(|path| (path.clone(), FileStamp::of(path)))
            .collect();

        tracing::info!("Indexing {} Elm files", files_to_index.len());

        self.unreadable.clear();
        self.displaced.clear();
        // The files are read and parsed on several threads, a group at a time,
        // and entered into the index one by one in their order, as a single
        // thread would
        for group in files_to_index.chunks(FILES_PER_GROUP) {
            let read = in_parallel(group, |path| read_file(&self.parser, path));
            for (path, file) in group.iter().zip(read) {
                match file {
                    Ok(file) => self.enter_parsed_file(&file.uri, path, file.content, file.parsed),
                    Err(e) => {
                        tracing::warn!("Failed to index {:?}: {}", path, e);
                        self.mark_unreadable(path, e.to_string());
                    }
                }
            }
        }

        Ok(())
    }

    /// Index a single file
    #[cfg(test)]
    pub fn index_file(&mut self, path: &Path) -> anyhow::Result<()> {
        let file = read_file(&self.parser, path)?;
        self.enter_parsed_file(&file.uri, path, file.content, file.parsed);
        Ok(())
    }

    /// Fast-scan a file's module header, imports, exposing list, and top-level
    /// symbols without building a tree-sitter AST, falling back to tree-sitter
    /// when syntax looks malformed.
    pub fn scan_or_parse_file(parser: &ElmParser, content: &str) -> Option<Parsed> {
        if let Some(ScannedFile {
            module_name,
            imports,
            exposing,
            symbols,
        }) = scan_elm_file(content)
        {
            return Some(Parsed {
                module_name,
                imports,
                exposing,
                symbols,
                tree: None,
            });
        }
        Self::parse_file(parser, content)
    }

    /// Parse a file with tree-sitter and extract its header and symbols.
    pub fn parse_file(parser: &ElmParser, content: &str) -> Option<Parsed> {
        let tree = parser.parse(content)?;
        let symbols = parser.extract_symbols(&tree, content);
        let module_name = Self::extract_module_name_from(&tree, content);
        let imports = Self::extract_imports_from(&tree, content);
        let exposing = Self::extract_exposing_from(&tree, content);
        Some(Parsed {
            module_name,
            imports,
            exposing,
            symbols,
            tree: Some(Arc::new(tree)),
        })
    }

    /// Source text of an indexed file by URI.
    pub fn source_of(&self, uri: &str) -> Option<&str> {
        self.sources.get(uri).map(Arc::as_ref)
    }

    /// Shared source text handle of an indexed file by URI.
    pub fn source_arc(&self, uri: &str) -> Option<Arc<str>> {
        self.sources.get(uri).cloned()
    }

    /// Parse (or retrieve from the byte-budgeted LRU cache) the syntax tree and
    /// source text of an indexed file.
    pub fn parse_uri(&self, uri: &str) -> Option<(Arc<tree_sitter::Tree>, Arc<str>)> {
        let source = self.sources.get(uri)?.clone();
        if let Ok(mut cache) = self.tree_cache.lock() {
            if let Some(tree) = cache.get(uri, &source) {
                return Some((tree, source));
            }
        }
        let tree = Arc::new(self.parser.parse(&source)?);
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.insert(uri.to_string(), Arc::clone(&source), Arc::clone(&tree));
        }
        Some((tree, source))
    }

    /// Read a file that the index holds nothing of into it, scanned/parsed already.
    fn enter_parsed_file(
        &mut self,
        uri: &Url,
        path: &Path,
        content: Arc<str>,
        parsed: Option<Parsed>,
    ) {
        let Some(Parsed {
            module_name,
            imports,
            exposing,
            symbols,
            tree,
        }) = parsed
        else {
            return;
        };
        let module_name = module_name
            .or_else(|| self.module_name_at(path).ok())
            .unwrap_or_else(|| {
                path.file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string()
            });
        if self.has_to_wait(path, &module_name) {
            self.displaced.insert(path.to_path_buf(), module_name);
            return;
        }
        let uri_str = uri.to_string();
        self.sources.insert(uri_str.clone(), Arc::clone(&content));
        if let Ok(mut cache) = self.tree_cache.lock() {
            if let Some(tree) = tree {
                cache.insert(uri_str, content, tree);
            } else {
                cache.remove(&uri_str);
            }
        }
        // Only top-level declarations belong in the module/global symbol tables;
        // local `let` bindings stay on `Document.symbols` for documentSymbol queries.
        let top_level_symbols: Vec<ElmSymbol> =
            symbols.into_iter().filter(|s| s.is_top_level).collect();
        let first = self.symbols.next_number();
        for symbol in &top_level_symbols {
            self.symbols
                .insert(GlobalSymbol::new(symbol, &module_name, uri));
        }
        let symbol_numbers = first..self.symbols.next_number();
        self.enter_module(ElmModule {
            path: path.to_path_buf(),
            module_name,
            symbols: top_level_symbols,
            imports,
            exposing,
            symbol_numbers,
        });
    }

    /// True when the file at `path` lies where a module of this name belongs:
    /// below a source directory, at the path that spells the name. That is
    /// where the compiler looks for the module. Source directories can lie
    /// inside one another, and any of them will do: with "src" and "src/Sub"
    /// in elm.json, src/Sub/Utils.elm is the home of Utils and of Sub.Utils.
    fn is_at_home(&self, path: &Path, module_name: &str) -> bool {
        self.source_dirs
            .iter()
            .filter_map(|dir| path.strip_prefix(dir).ok())
            .any(|below| module_name_below(below).is_ok_and(|spelled| spelled == module_name))
    }

    /// True when another file holds this module name with the better claim to
    /// it: that file lies where the name says, and the one at `path` does
    /// not. A copy that still declares the module it was made from is such a
    /// file. The compiler reads the other one and never this.
    fn has_to_wait(&self, path: &Path, module_name: &str) -> bool {
        self.modules.get(module_name).is_some_and(|holder| {
            !is_same_file(&holder.path, path)
                && self.is_at_home(&holder.path, module_name)
                && !self.is_at_home(path, module_name)
        })
    }

    /// True when `path` lies below a source directory of elm.json, where the
    /// compiler finds a file by the module name its path spells.
    pub fn is_in_source_directory(&self, path: &Path) -> bool {
        self.source_dirs.iter().any(|dir| path.starts_with(dir))
    }

    /// The module that the file at `path` declares and waits for, with the
    /// file that holds it. `None` for a file that is in the index, and for one
    /// the index does not know.
    pub fn waits_behind(&self, path: &Path) -> Option<(&str, &Path)> {
        let module_name = self.displaced.get(path)?;
        let holder = self.modules.get(module_name)?;
        Some((module_name.as_str(), holder.path.as_path()))
    }

    /// Take the symbols and the text of one file out of the index. They are told by the file they come from, not by the name of
    /// their module, which another file can declare as well.
    /// `module` is the module of the file, whose symbols are the ones the
    /// index holds for it.
    fn drop_contents(&mut self, uri: &Url, module: &ElmModule) {
        for symbol in &module.symbols {
            self.symbols
                .remove(&symbol.name, &module.symbol_numbers, uri);
        }
        self.sources.remove(uri.as_str());
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.remove(uri.as_str());
        }
    }

    /// Take a file out of the index, with the module name if it holds one,
    /// which is returned.
    fn drop_file(&mut self, uri: &Url, path: &Path) -> Option<String> {
        let module_name = self.module_at.remove(path);
        if let Some(module) = module_name
            .as_ref()
            .and_then(|name| self.modules.remove(name))
        {
            self.drop_contents(uri, &module);
        } else {
            // A file that holds no module, as one that waits for a name, has no
            // symbols in the index, unless it was entered under another spelling
            if self.sources.remove(uri.as_str()).is_some() {
                self.symbols.remove_everywhere(uri);
            }
            if let Ok(mut cache) = self.tree_cache.lock() {
                cache.remove(uri.as_str());
            }
        }
        self.displaced.remove(path);
        module_name
    }

    /// Enter a module under its name. A file that held the name until now
    /// leaves the index and is remembered, so that it is read again when
    /// this one lets go of the name. The index holds the symbols of the files
    /// in `modules` and of no other. The same file under another spelling
    /// leaves nothing to remember: it is this one.
    fn enter_module(&mut self, module: ElmModule) {
        let path = module.path.clone();
        self.module_at
            .insert(path.clone(), module.module_name.clone());
        if let Some(before) = self.modules.insert(module.module_name.clone(), module) {
            if before.path != path {
                self.module_at.remove(&before.path);
                if let Ok(uri) = Url::from_file_path(&before.path) {
                    self.drop_contents(&uri, &before);
                }
                if !is_same_file(&before.path, &path) {
                    self.displaced.insert(before.path, before.module_name);
                }
            } else if let Ok(uri) = Url::from_file_path(&before.path) {
                for symbol in &before.symbols {
                    self.symbols
                        .remove(&symbol.name, &before.symbol_numbers, &uri);
                }
            }
        }
    }

    /// Give a module name that no file holds any more to a file that waits
    /// for it, one that lies where the name says before any other. A waiting
    /// file did not change on disk, so nothing else would read it, and its
    /// module would be missing from every answer.
    fn restore_displaced(&mut self, module_name: &str) {
        while !self.modules.contains_key(module_name) {
            let waiting = self
                .displaced
                .iter()
                .filter(|(_, name)| name.as_str() == module_name)
                .map(|(path, _)| path.clone())
                .max_by_key(|path| self.is_at_home(path, module_name));
            let Some(path) = waiting else {
                return;
            };
            self.displaced.remove(&path);
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    if let Ok(uri) = Url::from_file_path(&path) {
                        self.update_file(&uri, &text);
                    }
                }
                Err(e) if says_nothing_is_there(&e) => {}
                Err(e) => self.mark_unreadable(&path, e.to_string()),
            }
        }
    }

    /// Update a file in the index (called on didChange)
    pub fn update_file(&mut self, uri: &Url, content: &str) {
        let parsed = Self::scan_or_parse_file(&self.parser, content);
        self.update_parsed_file(uri, Arc::from(content), parsed);
    }

    /// `update_file` with the file scanned/parsed already
    pub fn update_parsed_file(&mut self, uri: &Url, content: Arc<str>, parsed: Option<Parsed>) {
        let path = match uri.to_file_path() {
            Ok(p) => p,
            Err(_) => return,
        };

        let old_module_name = self.drop_file(uri, &path);

        self.enter_parsed_file(uri, &path, content, parsed);

        // Under another name now, waiting for one, or no module at all
        if let Some(module_name) = old_module_name {
            self.restore_displaced(&module_name);
        }
    }

    /// Remove a file from the index
    pub fn remove_file(&mut self, uri: &Url) {
        let path = match uri.to_file_path() {
            Ok(p) => p,
            Err(_) => return,
        };

        if let Some(module_name) = self.drop_file(uri, &path) {
            self.restore_displaced(&module_name);
        }
    }

    /// Take in that a file was renamed or moved by somebody else: index the
    /// file at its new place, and drop the module of the old place once no
    /// file is there. Told of a move that did not happen, or of a copy, the
    /// index keeps the module whose file still exists.
    pub fn notify_file_renamed(&mut self, old_path: &Path, new_path: &Path) -> anyhow::Result<()> {
        let text = std::fs::read_to_string(new_path)?;
        let new_uri = Url::from_file_path(new_path).map_err(|_| anyhow::anyhow!("Invalid path"))?;

        if !matches!(file_at(old_path), Ok(()) | Err(Absent::Hidden(_))) {
            if let Ok(old_uri) = Url::from_file_path(old_path) {
                self.remove_file(&old_uri);
            }
        }
        self.update_file(&new_uri, &text);

        Ok(())
    }

    pub(crate) fn extract_module_name_from(
        tree: &tree_sitter::Tree,
        source: &str,
    ) -> Option<String> {
        let name = child_of_kind(tree.root_node(), "module_declaration")
            .and_then(|declaration| child_of_kind(declaration, "upper_case_qid"))?;
        Some(source[name.byte_range()].to_string())
    }

    pub(crate) fn extract_imports_from(tree: &tree_sitter::Tree, source: &str) -> Vec<ImportInfo> {
        let root = tree.root_node();
        let mut cursor = root.walk();
        let text = |node: tree_sitter::Node| source[node.byte_range()].to_string();
        root.children(&mut cursor)
            .filter(|child| child.kind() == "import_clause")
            .filter_map(|import| {
                Some(ImportInfo {
                    module_name: text(child_of_kind(import, "upper_case_qid")?),
                    alias: child_of_kind(import, "as_clause")
                        .and_then(|clause| child_of_kind(clause, "upper_case_identifier"))
                        .map(text),
                    exposing: Self::parse_exposing_list_from(import, source),
                })
            })
            .collect()
    }

    pub(crate) fn extract_exposing_from(tree: &tree_sitter::Tree, source: &str) -> ExposingInfo {
        match child_of_kind(tree.root_node(), "module_declaration") {
            Some(declaration) => Self::parse_exposing_list_from(declaration, source),
            None => ExposingInfo::Explicit(Vec::new()),
        }
    }

    /// What the header of a module or an import exposes. A type with its
    /// variants is listed as "EventType(..)".
    fn parse_exposing_list_from(header: tree_sitter::Node, source: &str) -> ExposingInfo {
        let mut exposed = Vec::new();
        if let Some(list) = child_of_kind(header, "exposing_list") {
            let mut cursor = list.walk();
            for entry in list.children(&mut cursor) {
                let name = match entry.kind() {
                    "double_dot" => return ExposingInfo::All,
                    "exposed_value" => child_of_kind(entry, "lower_case_identifier"),
                    "exposed_type" => child_of_kind(entry, "upper_case_identifier"),
                    _ => None,
                };
                if let Some(name) = name {
                    let variants = child_of_kind(entry, "exposed_union_constructors");
                    let variants = if variants.is_some() { "(..)" } else { "" };
                    exposed.push(format!("{}{}", &source[name.byte_range()], variants));
                }
            }
        }
        ExposingInfo::Explicit(exposed)
    }

    /// The places in the index that use a name of this spelling, whatever it
    /// names. For what `uses_of` and the field inference have no answer for,
    /// such as a name of a package.
    pub fn namesakes(&self, name: &str) -> Vec<Location> {
        let matching: Vec<(&String, &Arc<str>)> = self
            .sources
            .iter()
            .filter(|(_, source)| source.contains(name))
            .collect();
        let each = in_parallel(&matching, |(file, source)| {
            let Ok(uri) = Url::parse(file) else {
                return Vec::new();
            };
            let Some(tree) = self.parser.parse(source) else {
                return Vec::new();
            };
            let mut found = Vec::new();
            identifiers(tree.root_node(), source, name, &mut found);
            found
                .into_iter()
                .filter(|node| !is_declaration(*node))
                .map(|node| Location::new(uri.clone(), range_of(node)))
                .collect::<Vec<_>>()
        });
        let mut places: Vec<Location> = each.into_iter().flatten().collect();
        places.sort_by(|a, b| (&a.uri, a.range.start).cmp(&(&b.uri, b.range.start)));
        places
    }

    /// Count remaining mentions of `name` across all indexed Elm files,
    /// split into code identifiers (namesakes), comments, and string literals.
    pub fn leftovers(&self, name: &str) -> LeftoversReport {
        let mut files: Vec<_> = self
            .sources
            .iter()
            .filter(|(_, source)| source.contains(name))
            .collect();
        files.sort_by_key(|(uri, _)| *uri);

        // Each file on its own, on several threads, and then together in
        // their order. A file gives an example of its first use at most.
        let each = in_parallel(&files, |(uri_str, source)| {
            let rel = Url::parse(uri_str)
                .ok()
                .and_then(|u| u.to_file_path().ok())
                .map(|p| {
                    p.strip_prefix(&self.root_path)
                        .unwrap_or(&p)
                        .to_string_lossy()
                        .into_owned()
                })
                .unwrap_or_else(|| uri_str.to_string());
            let mut report = LeftoversReport::default();
            if let Some(scanned) = crate::elm_scan::scan_leftovers(source, name) {
                report.code_count = scanned.code_count;
                report.comment_count = scanned.comment_count;
                report.string_count = scanned.string_count;
                if let Some(line) = scanned.first_code_line {
                    report.code_examples.push(format!("{}:{}", rel, line));
                }
                return report;
            }
            let Some(tree) = self.parser.parse(source) else {
                return report;
            };
            let mut seen_code_file = false;
            collect_leftovers(
                tree.root_node(),
                source,
                name,
                &rel,
                &mut seen_code_file,
                &mut report,
            );
            report
        });
        let mut report = LeftoversReport::default();
        for file in each {
            report.code_count += file.code_count;
            report.comment_count += file.comment_count;
            report.string_count += file.string_count;
            if report.code_examples.len() < 5 {
                report.code_examples.extend(file.code_examples);
            }
        }
        report
    }

    /// The first symbol of this name, of the project before the packages
    pub fn find_definition(&self, name: &str) -> Option<&GlobalSymbol> {
        self.symbols
            .get(name)
            .next()
            .or_else(|| self.external_symbols().get(name)?.first())
    }

    /// The module or alias written before the name at `position` in the file
    /// at `uri`, such as `Other` in `Other.helper` or `Page.Home` in
    /// `Page.Home.Model`. `None` for a bare name or a position on the qualifier.
    pub fn qualifier_at(&self, uri: &Url, position: Position) -> Option<String> {
        let (tree, source) = self.parse_uri(uri.as_str())?;
        let point = tree_sitter::Point::new(position.line as usize, position.character as usize);
        let mut qid = tree.root_node().descendant_for_point_range(point, point)?;
        while !matches!(qid.kind(), "value_qid" | "upper_case_qid") {
            qid = qid.parent()?;
        }
        let name = qid.named_child(u32::try_from(qid.named_child_count().checked_sub(1)?).ok()?)?;
        if point < name.start_position() || point > name.end_position() {
            return None;
        }
        let written = source.get(qid.start_byte()..name.start_byte())?;
        let qualifier = written.trim_end_matches('.');
        (!qualifier.is_empty()).then(|| qualifier.to_string())
    }

    /// The symbol `name` declared by `module_name`, checking project symbols before packages.
    pub(crate) fn definition_in_module(
        &self,
        module_name: &str,
        name: &str,
    ) -> Option<&GlobalSymbol> {
        if let Some(sym) = self
            .symbols
            .get(name)
            .find(|s| s.module_name == module_name)
        {
            return Some(sym);
        }
        let qualified = format!("{}.{}", module_name, name);
        self.external_symbols().get(&qualified)?.first()
    }

    /// Whether `module_name` exposes `name` (used by `ExposingInfo::All` imports
    /// and scope-aware code actions).
    pub(crate) fn module_exposes_name(
        &self,
        module_name: &str,
        namespace: Namespace,
        name: &str,
    ) -> bool {
        if let Some(module) = self.modules.get(module_name) {
            let declared = resolve::Declared::from_module(module);
            if !declared.has(namespace, name) {
                return false;
            }
            return match &module.exposing {
                ExposingInfo::All => true,
                ExposingInfo::Explicit(items) => {
                    self.exposing_list_includes(items, module_name, namespace, name)
                }
            };
        }
        // Package module: check external symbols index
        let qualified = format!("{}.{}", module_name, name);
        self.external_symbols().contains_key(&qualified)
    }

    /// Whether an explicit `exposing (...)` item list exposes `name` of `module_name`.
    pub(crate) fn exposing_list_includes(
        &self,
        items: &[String],
        module_name: &str,
        namespace: Namespace,
        name: &str,
    ) -> bool {
        let direct = items.iter().any(|entry| {
            let entry = entry.trim();
            entry == name || entry.strip_suffix("(..)").map(str::trim) == Some(name)
        });
        if direct {
            return true;
        }
        if namespace == Namespace::Constructor {
            // Check if a parent custom type is exposed as `Type(..)`
            if let Some(module) = self.modules.get(module_name) {
                let declared = resolve::Declared::from_module(module);
                if let Some(parent_type) = declared.type_of_variant(name) {
                    return items.iter().any(|entry| {
                        entry.trim().strip_suffix("(..)").map(str::trim) == Some(parent_type)
                    });
                }
            }
            // Core variants exposed by default imports (`Maybe(..)`, `Result(..)`, `Bool(..)`, `Order(..)`)
            let core_parent = match (module_name, name) {
                ("Maybe", "Just" | "Nothing") => Some("Maybe"),
                ("Result", "Ok" | "Err") => Some("Result"),
                ("Basics", "True" | "False") => Some("Bool"),
                ("Basics", "LT" | "EQ" | "GT") => Some("Order"),
                _ => None,
            };
            if let Some(parent_type) = core_parent {
                return items.iter().any(|entry| {
                    entry.trim().strip_suffix("(..)").map(str::trim) == Some(parent_type)
                });
            }
        }
        false
    }

    /// The definition that `name` means in the file at `uri`, respecting `qualifier`
    /// (module name or import alias), the file's own declarations, explicit imports,
    /// and Elm's implicit default imports (`Basics`, `Maybe`, `Result`, `Cmd`, `Sub`, ...).
    pub fn find_definition_from(
        &self,
        uri: &Url,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<&GlobalSymbol> {
        let current = uri
            .to_file_path()
            .ok()
            .and_then(|path| self.find_module_by_path(&path));
        let defaults = default_import_infos();
        let imports: Vec<&ImportInfo> = current
            .map(|m| m.imports.as_slice())
            .unwrap_or(&[])
            .iter()
            .chain(&defaults)
            .collect();

        if let Some(qualifier) = qualifier {
            let matching: Vec<&str> = imports
                .iter()
                .filter(|imp| match &imp.alias {
                    Some(alias) => alias == qualifier,
                    None => imp.module_name == qualifier,
                })
                .map(|imp| imp.module_name.as_str())
                .collect();
            for module in &matching {
                if let Some(sym) = self.definition_in_module(module, name) {
                    return Some(sym);
                }
            }
            if matching.is_empty() {
                return self.definition_in_module(qualifier, name);
            }
            return None;
        }

        let namespaces: &[Namespace] = if name.starts_with(char::is_uppercase) {
            &[Namespace::Type, Namespace::Constructor]
        } else {
            &[Namespace::Value]
        };

        if let Some(module) = current {
            if let Some(sym) = self.definition_in_module(&module.module_name, name) {
                return Some(sym);
            }
            for import in &imports {
                if let ExposingInfo::Explicit(exposed) = &import.exposing {
                    if namespaces.iter().any(|&ns| {
                        self.exposing_list_includes(exposed, &import.module_name, ns, name)
                    }) {
                        if let Some(sym) = self.definition_in_module(&import.module_name, name) {
                            return Some(sym);
                        }
                    }
                }
            }
            for import in &imports {
                if matches!(import.exposing, ExposingInfo::All)
                    && namespaces
                        .iter()
                        .any(|&ns| self.module_exposes_name(&import.module_name, ns, name))
                {
                    if let Some(sym) = self.definition_in_module(&import.module_name, name) {
                        return Some(sym);
                    }
                }
            }
            return None;
        }

        if namespaces
            .iter()
            .any(|&ns| is_core_default_name(name, ns))
        {
            return None;
        }
        self.find_definition(name)
    }

    /// The project's symbols of this name, which can have its module in front
    pub fn get_symbols(&self, name: &str) -> Vec<GlobalSymbol> {
        let (module, name) = match name.rsplit_once('.') {
            Some((module, name)) => (Some(module), name),
            None => (None, name),
        };
        self.symbols
            .get(name)
            .filter(|symbol| module.is_none_or(|module| symbol.module_name == module))
            .cloned()
            .collect()
    }

    /// Find a module by its file path
    pub(crate) fn find_module_by_path(&self, path: &Path) -> Option<&ElmModule> {
        self.modules.get(self.module_at.get(path)?)
    }

    /// Get the module name from a URI
    pub fn get_module_name_from_uri(&self, uri: &Url) -> String {
        let path = match uri.to_file_path() {
            Ok(p) => p,
            Err(_) => return String::new(),
        };

        if let Some(module) = self.find_module_by_path(&path) {
            return module.module_name.clone();
        }

        // Fallback: extract from path
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    }

    /// Read file content from a URI
    fn read_file_content(&self, uri: &Url) -> Option<String> {
        let path = uri.to_file_path().ok()?;
        std::fs::read_to_string(&path).ok()
    }
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeftoversReport {
    pub code_count: usize,
    pub code_examples: Vec<String>,
    pub comment_count: usize,
    pub string_count: usize,
}

fn collect_leftovers(
    node: tree_sitter::Node,
    source: &str,
    name: &str,
    rel: &str,
    seen_code_file: &mut bool,
    report: &mut LeftoversReport,
) {
    match node.kind() {
        "line_comment" | "block_comment" => {
            if crate::elm_scan::contains_whole_word(&source[node.byte_range()], name) {
                report.comment_count += 1;
            }
            return;
        }
        "string_constant_expr" => {
            if crate::elm_scan::contains_whole_word(&source[node.byte_range()], name) {
                report.string_count += 1;
            }
            return;
        }
        "lower_case_identifier" | "upper_case_identifier" => {
            if &source[node.byte_range()] == name {
                report.code_count += 1;
                if !*seen_code_file && report.code_examples.len() < 5 {
                    *seen_code_file = true;
                    report
                        .code_examples
                        .push(format!("{}:{}", rel, node.start_position().row + 1));
                }
            }
            return;
        }
        _ => {}
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_leftovers(child, source, name, rel, seen_code_file, report);
    }
}

/// The identifiers of this name at and below `node`
fn identifiers<'t>(
    node: tree_sitter::Node<'t>,
    source: &str,
    name: &str,
    found: &mut Vec<tree_sitter::Node<'t>>,
) {
    if matches!(
        node.kind(),
        "lower_case_identifier" | "upper_case_identifier"
    ) && &source[node.byte_range()] == name
    {
        found.push(node);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        identifiers(child, source, name, found);
    }
}

/// Whether the identifier stands in the left side of a declaration, or is the
/// name of a module or a part of one, and no use of a name
fn is_declaration(identifier: tree_sitter::Node) -> bool {
    let mut node = identifier;
    while let Some(parent) = node.parent() {
        match parent.kind() {
            "value_qid" | "upper_case_qid" => {
                return node.next_sibling().is_some()
                    || parent.parent().is_some_and(|outer| {
                        matches!(outer.kind(), "import_clause" | "module_declaration")
                    })
            }
            "exposing_list" => return false,
            "function_declaration_left"
            | "type_declaration"
            | "type_alias_declaration"
            | "port_annotation"
            | "module_declaration"
            | "import_clause" => return true,
            _ => node = parent,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// A compiler that answers `--version` with `version`, at a path of its own
    fn fake_compiler(dir: &Path, name: &str, version: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\necho {version}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }

    fn put_package(cache: &Path, name: &str, version: &str) -> PathBuf {
        let dir = name
            .split('/')
            .fold(cache.to_path_buf(), |dir, part| dir.join(part))
            .join(version);
        fs::create_dir_all(dir.join("src")).unwrap();
        dir
    }

    #[test]
    fn packages_are_read_from_the_cache_of_the_compiler_that_builds_the_project() {
        let bin = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let lamdera = fake_compiler(bin.path(), "lamdera", "0.19.3");
        let elm = fake_compiler(bin.path(), "elm", "0.19.1");
        let caches = package_caches_of(home.path(), &[lamdera.as_str(), elm.as_str()]);
        assert_eq!(
            caches,
            vec![
                home.path().join("0.19.3").join("packages"),
                home.path().join("0.19.1").join("packages"),
            ]
        );

        // A package that only lamdera downloaded is found, and its copy wins over elm's
        let only_lamdera = put_package(&caches[0], "author/shelf", "1.0.0");
        let both = put_package(&caches[0], "author/pile", "2.0.0");
        put_package(&caches[1], "author/pile", "2.0.0");
        let only_elm = put_package(&caches[1], "author/heap", "1.1.0");
        assert_eq!(
            package_in(&caches, "author/shelf", "1.0.0"),
            Some(only_lamdera)
        );
        assert_eq!(package_in(&caches, "author/pile", "2.0.0"), Some(both));
        assert_eq!(package_in(&caches, "author/heap", "1.1.0"), Some(only_elm));
    }

    #[test]
    fn a_range_takes_the_newest_version_of_the_cache() {
        let home = TempDir::new().unwrap();
        let cache = home.path().join("0.19.1").join("packages");
        put_package(&cache, "author/shelf", "1.2.0");
        let newest = put_package(&cache, "author/shelf", "1.10.0");
        assert_eq!(
            package_in(&[cache], "author/shelf", "1.0.0 <= v < 2.0.0"),
            Some(newest)
        );
    }

    #[test]
    fn without_a_compiler_the_packages_of_elm_0_19_1_are_read() {
        let home = TempDir::new().unwrap();
        let bin = TempDir::new().unwrap();
        let missing = bin.path().join("no-such-compiler").display().to_string();
        let silent = fake_compiler(bin.path(), "silent", "");
        assert_eq!(
            package_caches_of(home.path(), &[missing.as_str(), silent.as_str()]),
            vec![home.path().join("0.19.1").join("packages")]
        );
    }

    #[test]
    fn a_lamdera_project_is_built_with_lamdera_first() {
        let lamdera: serde_json::Value = serde_json::from_str(
            r#"{"dependencies":{"direct":{"lamdera/core":"1.0.0"},"indirect":{}}}"#,
        )
        .unwrap();
        assert_eq!(compilers_for(&lamdera), ["lamdera", "elm"]);
        assert_eq!(compilers_for(&serde_json::Value::Null), ["elm", "lamdera"]);
    }

    pub(super) fn create_test_workspace() -> (TempDir, Workspace) {
        let temp_dir = TempDir::new().unwrap();
        let src_dir = temp_dir.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();

        // Create elm.json
        let elm_json = r#"{ "source-directories": ["src"] }"#;
        fs::write(temp_dir.path().join("elm.json"), elm_json).unwrap();

        let mut workspace = Workspace::new(temp_dir.path().to_path_buf());
        workspace.initialize().unwrap();

        (temp_dir, workspace)
    }

    /// Write a source file and date it far enough back for its stamp to count.
    fn write_settled(path: &Path, content: &str) {
        fs::write(path, content).unwrap();
        let a_minute_ago = SystemTime::now() - Duration::from_secs(60);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(a_minute_ago)
            .unwrap();
    }

    #[test]
    fn test_disk_changes_are_new_modified_and_deleted_files() {
        let (temp_dir, mut workspace) = create_test_workspace();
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
    fn a_file_that_was_written_since_the_index_read_it_is_told_apart() {
        let (temp_dir, mut workspace) = create_test_workspace();
        let all = ["Old", "Fresh", "Gone", "New"];
        let all = all.map(|name| temp_dir.path().join("src").join(format!("{name}.elm")));
        let [old, fresh, gone, new] = &all;
        write_settled(old, "module Old exposing (..)\n");
        fs::write(fresh, "module Fresh exposing (..)\n").unwrap();
        write_settled(gone, "module Gone exposing (..)\n");
        workspace.take_disk_changes();
        assert!(workspace.changed_on_disk(&all).is_empty());

        write_settled(old, "module Old exposing (a)\n");
        fs::remove_file(gone).unwrap();
        fs::write(new, "module New exposing (..)\n").unwrap();
        assert_eq!(workspace.changed_on_disk(&all), [old, gone]);
        workspace.take_disk_changes();
        assert!(workspace.changed_on_disk(&all).is_empty());
    }

    #[test]
    fn test_an_indexed_file_outside_the_source_directories_is_compared_too() {
        let (temp_dir, mut workspace) = create_test_workspace();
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
        let (temp_dir, mut workspace) = create_test_workspace();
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
        let (temp_dir, mut workspace) = create_test_workspace();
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

    const GREETING: &str = "module Greeting exposing (hello)\n\n\nhello =\n    1\n";

    // The files that define `hello`, as far as the index knows
    fn hello_is_defined_in(workspace: &Workspace) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = workspace
            .symbols
            .get("hello")
            .filter_map(|symbol| symbol.definition_uri.to_file_path().ok())
            .collect();
        files.sort();
        files
    }

    #[test]
    fn test_a_module_stays_with_the_file_that_spells_its_name() {
        let (temp_dir, mut workspace) = create_test_workspace();
        let src = temp_dir.path().join("src");
        let original = src.join("Greeting.elm");
        // Copies that still declare the module they were made from. One comes before the
        // original in any order of names and one after it, whatever order the walk has.
        let copies = [src.join("Aaa.elm"), src.join("Zzz.elm")];
        for path in [&original, &copies[0], &copies[1]] {
            write_settled(path, GREETING);
        }
        let uri = |path: &PathBuf| Url::from_file_path(path).unwrap();
        let holder =
            |workspace: &Workspace| workspace.modules.get("Greeting").map(|m| m.path.clone());

        workspace.initialize().unwrap();
        assert_eq!(holder(&workspace), Some(original.clone()));
        assert_eq!(hello_is_defined_in(&workspace), vec![original.clone()]);

        // Read again later, as after an edit, a copy does not take the name either
        workspace.update_file(&uri(&copies[0]), GREETING);
        assert_eq!(holder(&workspace), Some(original.clone()));
        assert_eq!(hello_is_defined_in(&workspace), vec![original.clone()]);

        // With a name of its own it is a module like any other
        let renamed = GREETING.replace("module Greeting", "module Zzz");
        workspace.update_file(&uri(&copies[1]), &renamed);
        assert_eq!(workspace.modules["Zzz"].path, copies[1]);
        assert_eq!(
            hello_is_defined_in(&workspace),
            vec![original.clone(), copies[1].clone()]
        );

        // With the original gone, the copy that waits is the one file that declares the module
        fs::remove_file(&original).unwrap();
        workspace.remove_file(&uri(&original));
        assert_eq!(holder(&workspace), Some(copies[0].clone()));
        assert_eq!(hello_is_defined_in(&workspace), copies.to_vec());
        assert!(workspace.displaced.is_empty());

        // The original comes back and takes its name from the copy, which waits again
        write_settled(&original, GREETING);
        workspace.update_file(&uri(&original), GREETING);
        assert_eq!(holder(&workspace), Some(original.clone()));
        assert_eq!(
            hello_is_defined_in(&workspace),
            vec![original, copies[1].clone()]
        );
        assert_eq!(
            workspace.displaced.keys().collect::<Vec<_>>(),
            vec![&copies[0]]
        );
    }

    #[test]
    fn test_a_module_is_at_home_below_any_source_directory_that_spells_its_name() {
        // "src" and "src/Sub" are both source directories. The file in
        // src/Sub can be Utils for the one and Sub.Utils for the other.
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();
        let sub = root.join("src").join("Sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(
            root.join("elm.json"),
            r#"{ "source-directories": ["src", "src/Sub"] }"#,
        )
        .unwrap();
        let (outer, inner) = (sub.join("Utils.elm"), sub.join("Inner.elm"));
        write_settled(&outer, "module Sub.Utils exposing (..)\n");
        write_settled(&inner, "module Inner exposing (..)\n");
        let mut workspace = Workspace::new(root.clone());
        workspace.initialize().unwrap();

        // A copy of each, made later, waits behind the file that lies where the name says
        for (original, name) in [(&outer, "Sub.Utils"), (&inner, "Inner")] {
            let copy = root
                .join("src")
                .join(format!("Zz{}.elm", name.replace('.', "")));
            let text = fs::read_to_string(original).unwrap();
            write_settled(&copy, &text);
            workspace.update_file(&Url::from_file_path(&copy).unwrap(), &text);
            assert_eq!(
                workspace.waits_behind(&copy),
                Some((name, original.as_path()))
            );
        }
        // A move into the inner directory is still named by that directory
        assert_eq!(
            workspace
                .module_name_at(&sub.join("New.elm"))
                .map_err(|e| e.to_string()),
            Ok("New".to_string())
        );
        // A rename leaves a file in its directory, and its name the parts it had
        for (file, renamed) in [(&outer, "Sub.Renamed"), (&inner, "Renamed")] {
            let uri = Url::from_file_path(file).unwrap();
            assert_eq!(
                workspace
                    .rename_file(&uri, "Renamed.elm")
                    .unwrap()
                    .new_module_name,
                renamed
            );
        }
    }

    #[test]
    fn test_a_copy_waits_whether_it_is_read_before_the_module_or_after() {
        for copy_first in [true, false] {
            let (temp_dir, mut workspace) = create_test_workspace();
            let src = temp_dir.path().join("src");
            let [original, copy] = [src.join("Greeting.elm"), src.join("Backup.elm")];
            write_settled(&original, GREETING);
            write_settled(&copy, GREETING);

            // As at the start, where the order of the walk is the file system's
            let order = if copy_first {
                [&copy, &original]
            } else {
                [&original, &copy]
            };
            for path in order {
                workspace.index_file(path).unwrap();
            }
            assert_eq!(workspace.modules["Greeting"].path, original);
            assert_eq!(hello_is_defined_in(&workspace), vec![original.clone()]);
            assert_eq!(workspace.displaced.keys().collect::<Vec<_>>(), vec![&copy]);
        }
    }

    #[test]
    fn test_a_file_that_waits_for_a_module_name_is_a_file_of_the_index() {
        let (temp_dir, mut workspace) = create_test_workspace();
        let original = temp_dir.path().join("src").join("Greeting.elm");
        // Outside the source directories, where a file enters the index with a document opened for it
        let waiting = temp_dir.path().join("examples").join("Greeting.elm");
        fs::create_dir(waiting.parent().unwrap()).unwrap();
        write_settled(&original, GREETING);
        write_settled(&waiting, GREETING);
        workspace.initialize().unwrap();
        workspace.update_file(&Url::from_file_path(&waiting).unwrap(), GREETING);
        assert_eq!(workspace.modules["Greeting"].path, original);

        // An index that is built anew asks for it again
        assert_eq!(workspace.files_beyond_the_walk(), vec![waiting.clone()]);
        // The comparison with the disk reads it once for its first stamp, and again after an edit
        assert_eq!(workspace.take_disk_changes().changed, vec![waiting.clone()]);
        assert_eq!(workspace.take_disk_changes(), DiskChanges::default());
        write_settled(&waiting, &GREETING.replace('1', "22"));
        assert_eq!(workspace.take_disk_changes().changed, vec![waiting.clone()]);
        // And it notices when the file is gone
        fs::remove_file(&waiting).unwrap();
        assert_eq!(workspace.take_disk_changes().deleted, vec![waiting]);
    }

    #[test]
    fn test_a_module_name_goes_to_a_waiting_file_that_can_still_be_read() {
        let (temp_dir, mut workspace) = create_test_workspace();
        let src = temp_dir.path().join("src");
        let original = src.join("Greeting.elm");
        // The waiting files are tried from the last name to the first
        let [sound, gone, no_text] = [
            src.join("Aaa.elm"),
            src.join("Bbb.elm"),
            src.join("Ccc.elm"),
        ];
        for path in [&original, &sound, &gone, &no_text] {
            write_settled(path, GREETING);
        }
        workspace.initialize().unwrap();
        assert_eq!(workspace.displaced.len(), 3);

        // One copy was deleted since and one is no text any more, and the index was told of neither
        fs::remove_file(&gone).unwrap();
        fs::write(&no_text, [0xff, 0xfe]).unwrap();
        fs::remove_file(&original).unwrap();
        workspace.remove_file(&Url::from_file_path(&original).unwrap());

        assert_eq!(workspace.modules["Greeting"].path, sound);
        assert_eq!(hello_is_defined_in(&workspace), vec![sound]);
        assert!(workspace.displaced.is_empty());
        let problem = workspace.unreadable_files().unwrap_or_default();
        assert!(problem.contains("Ccc.elm"), "{}", problem);
    }

    #[test]
    fn test_a_free_module_name_goes_first_to_a_file_that_spells_it() {
        let temp_dir = TempDir::new().unwrap();
        let [src, lib] = [temp_dir.path().join("src"), temp_dir.path().join("lib")];
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&lib).unwrap();
        fs::write(
            temp_dir.path().join("elm.json"),
            r#"{ "source-directories": ["src", "lib"] }"#,
        )
        .unwrap();
        // Two copies wait from the start, one before the module in the order of names and one after
        let original = src.join("Greeting.elm");
        for path in [&original, &src.join("Aaa.elm"), &src.join("Zzz.elm")] {
            write_settled(path, GREETING);
        }
        let mut workspace = Workspace::new(temp_dir.path().to_path_buf());
        workspace.initialize().unwrap();

        // A second source directory gets a file at the very place the name spells. Of two such
        // files the one that was read last holds the name, and the other waits with the copies.
        let twin = lib.join("Greeting.elm");
        write_settled(&twin, GREETING);
        workspace.update_file(&Url::from_file_path(&twin).unwrap(), GREETING);
        assert_eq!(workspace.modules["Greeting"].path, twin);
        assert_eq!(workspace.displaced.len(), 3);

        fs::remove_file(&twin).unwrap();
        workspace.remove_file(&Url::from_file_path(&twin).unwrap());
        assert_eq!(workspace.modules["Greeting"].path, original);
        assert_eq!(hello_is_defined_in(&workspace), vec![original]);
        assert_eq!(workspace.displaced.len(), 2);
    }

    #[test]
    fn test_a_file_beyond_the_source_directories_survives_a_new_index() {
        let (temp_dir, mut workspace) = create_test_workspace();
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
    fn test_a_source_directory_outside_the_project_has_one_spelling() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("app");
        let shared = temp_dir.path().join("shared").join("Shared.elm");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir(shared.parent().unwrap()).unwrap();
        fs::write(
            root.join("elm.json"),
            r#"{ "source-directories": ["./src", "../shared", "src/../lib/"] }"#,
        )
        .unwrap();
        write_settled(&shared, "module Shared exposing (..)\n");
        let mut workspace = Workspace::new(root.clone());
        workspace.initialize().unwrap();

        assert_eq!(
            workspace.source_dirs,
            vec![
                root.join("src"),
                temp_dir.path().join("shared"),
                root.join("lib")
            ]
        );
        // The path a client names the file by, with no ".." in it
        assert_eq!(
            workspace
                .modules
                .get("Shared")
                .map(|module| module.path.clone()),
            Some(shared.clone())
        );
        workspace.update_file(
            &Url::from_file_path(&shared).unwrap(),
            "module Shared exposing (..)\n",
        );
        assert_eq!(workspace.files_beyond_the_walk(), Vec::<PathBuf>::new());
    }

    #[test]
    fn test_a_source_directory_is_spelled_as_the_disk_spells_it() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("app");
        let shared = temp_dir.path().join("shared");
        fs::create_dir_all(root.join("src").join("Page")).unwrap();
        fs::create_dir(&shared).unwrap();
        let home = root.join("src").join("Page").join("Home.elm");
        write_settled(&home, "module Page.Home exposing (..)\n");
        fs::write(
            root.join("elm.json"),
            r#"{ "source-directories": ["SRC", "../Shared", "Lib"] }"#,
        )
        .unwrap();
        let mut workspace = Workspace::new(root.clone());
        workspace.initialize().unwrap();

        if !root.join("SRC").exists() {
            // This file system tells SRC from src, so elm.json names directories that are not there
            assert_eq!(
                workspace.source_dirs,
                vec![
                    root.join("SRC"),
                    temp_dir.path().join("Shared"),
                    root.join("Lib")
                ]
            );
            return;
        }
        // One spelling, the disk's. What is not on the disk stays as elm.json has it.
        assert_eq!(
            workspace.source_dirs,
            vec![root.join("src"), shared, root.join("Lib")]
        );
        assert_eq!(
            workspace
                .modules
                .get("Page.Home")
                .map(|module| module.path.clone()),
            Some(home.clone())
        );
        assert_eq!(
            workspace.module_name_at(&home).map_err(|e| e.to_string()),
            Ok("Page.Home".to_string())
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_a_source_directory_beside_a_linked_root_is_where_the_file_system_finds_it() {
        // home/app is a link to data/app, and elm.json lists "../shared". The
        // compiler reads data/shared. home/shared is another directory.
        let temp_dir = TempDir::new().unwrap();
        let temp = temp_dir.path().canonicalize().unwrap();
        let (home, data) = (temp.join("home"), temp.join("data"));
        fs::create_dir_all(data.join("app").join("src")).unwrap();
        fs::create_dir_all(data.join("shared")).unwrap();
        fs::create_dir_all(home.join("shared")).unwrap();
        fs::write(
            data.join("app").join("elm.json"),
            r#"{ "source-directories": ["src", "../shared", "src/../../shared/deep"] }"#,
        )
        .unwrap();
        write_settled(
            &data.join("shared").join("Shared.elm"),
            "module Shared exposing (..)\n",
        );
        write_settled(
            &home.join("shared").join("Other.elm"),
            "module Other exposing (..)\n",
        );
        std::os::unix::fs::symlink(data.join("app"), home.join("app")).unwrap();
        let root = home.join("app");
        let mut workspace = Workspace::new(root.clone());
        workspace.initialize().unwrap();

        // What lies below the root keeps the root's spelling, link and all.
        // ".." leaves the link for the place it leads to.
        assert_eq!(
            workspace.source_dirs,
            vec![
                root.join("src"),
                data.join("shared"),
                data.join("shared").join("deep")
            ]
        );
        assert_eq!(
            workspace
                .modules
                .get("Shared")
                .map(|module| module.path.clone()),
            Some(data.join("shared").join("Shared.elm"))
        );
        assert!(!workspace.modules.contains_key("Other"));
    }

    #[test]
    fn test_a_source_directory_made_later_is_spelled_as_the_disk_spells_it() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(
            root.join("elm.json"),
            r#"{ "source-directories": ["src", "GEN"] }"#,
        )
        .unwrap();
        let mut workspace = Workspace::new(root.clone());
        workspace.initialize().unwrap();
        // Nothing is there yet to say how the name is spelled
        assert_eq!(
            workspace.source_dirs,
            vec![root.join("src"), root.join("GEN")]
        );

        // A build writes its generated code into "gen"
        fs::create_dir(root.join("gen")).unwrap();
        let api = root.join("gen").join("Api.elm");
        write_settled(&api, "module Api exposing (..)\n");
        if !root.join("GEN").exists() {
            // This file system tells GEN from gen, and elm.json still names a directory that is not there
            return;
        }
        assert_eq!(workspace.take_disk_changes().changed, vec![api.clone()]);
        assert_eq!(
            workspace.source_dirs,
            vec![root.join("src"), root.join("gen")]
        );
        assert_eq!(
            workspace.module_name_at(&api).map_err(|e| e.to_string()),
            Ok("Api".to_string())
        );
    }

    #[test]
    fn test_a_source_directory_is_found_in_the_form_the_disk_keeps_its_accent_in() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        // The disk keeps the accent as a letter and a mark, and elm.json writes it as one letter
        let on_disk = root.join("co\u{301}digo");
        fs::create_dir(&on_disk).unwrap();
        write_settled(&on_disk.join("A.elm"), "module A exposing (..)\n");
        fs::write(
            root.join("elm.json"),
            "{ \"source-directories\": [\"c\u{f3}digo\"] }",
        )
        .unwrap();
        if !root.join("c\u{f3}digo").exists() {
            // This file system tells the two forms apart, and elm.json names a directory that is not there
            return;
        }
        let mut workspace = Workspace::new(root.to_path_buf());
        workspace.initialize().unwrap();

        assert_eq!(workspace.source_dirs, vec![on_disk.clone()]);
        assert_eq!(
            workspace.modules.get("A").map(|module| module.path.clone()),
            Some(on_disk.join("A.elm"))
        );
    }

    #[test]
    fn test_a_file_is_no_copy_of_itself_under_another_spelling() {
        let (temp_dir, mut workspace) = create_test_workspace();
        let src = temp_dir.path().join("src");
        fs::create_dir(src.join("Api")).unwrap();
        let on_disk = src.join("Api").join("Utils.elm");
        let as_called = src.join("API").join("Utils.elm");
        let text = "module API.Utils exposing (..)\n";
        write_settled(&on_disk, text);
        if !as_called.exists() {
            // This file system tells API from Api: two paths are two files
            return;
        }
        // A client called the file by a spelling the disk does not have, and
        // there the path spells the module's name
        workspace.update_file(&Url::from_file_path(&as_called).unwrap(), text);
        assert_eq!(
            workspace
                .modules
                .get("API.Utils")
                .map(|module| module.path.clone()),
            Some(as_called.clone())
        );

        // Called as the disk spells it, it is the same file, and no copy of it
        // that waits for the module's name
        workspace.update_file(&Url::from_file_path(&on_disk).unwrap(), text);
        assert_eq!(workspace.waits_behind(&on_disk), None);
        assert_eq!(
            workspace
                .modules
                .get("API.Utils")
                .map(|module| module.path.clone()),
            Some(on_disk.clone())
        );
        // And the other spelling is no file that waits behind this one
        assert!(workspace.displaced.is_empty());
    }

    #[test]
    fn test_a_module_is_named_by_its_path_below_its_source_directory() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        fs::write(
            root.join("elm.json"),
            r#"{ "source-directories": ["src", "lib", "src/Generated"] }"#,
        )
        .unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        let mut workspace = Workspace::new(root.to_path_buf());
        workspace.initialize().unwrap();
        let name = |path: &str| {
            workspace
                .module_name_at(&root.join(path))
                .map_err(|e| e.to_string())
        };

        assert_eq!(name("src/Utils/Helper.elm"), Ok("Utils.Helper".to_string()));
        assert_eq!(name("lib/Utils.elm"), Ok("Utils".to_string()));
        // Of two source directories that hold the file, the inner one names it
        assert_eq!(name("src/Generated/Api.elm"), Ok("Api".to_string()));
        // The compiler takes letters of any script, the digits 0 to 9 and underscores
        assert_eq!(name("src/Élan/Café2_b.elm"), Ok("Élan.Café2_b".to_string()));
        // Behind the first letter: one that is two capitals in one, one that only modifies, one without case
        for letters in ["A\u{1c5}", "A\u{2b0}", "A\u{5d0}"] {
            assert_eq!(name(&format!("src/{letters}.elm")), Ok(letters.to_string()));
        }
        // A disk can keep an accent as a letter and a mark. The name has it as one letter.
        assert_eq!(
            name("src/Foo/E\u{301}lan/Cafe\u{301}.elm"),
            Ok("Foo.\u{c9}lan.Caf\u{e9}".to_string())
        );
        assert_eq!(
            name("tests/X.elm"),
            Err(format!(
                "{} is in no source directory of elm.json (src, lib, src/Generated)",
                root.join("tests/X.elm").display()
            ))
        );
        // The compiler takes the first, a name that starts with two capitals in
        // one letter, and the parser of the index does not read it. Each one
        // from the fifth on is refused by the compiler as well: a lower-case
        // letter in front, a numeral in front, a numeral inside, a digit of
        // another script, two marks that join the letter before them and
        // compose with nothing, a letter in a square
        for odd in [
            "src/\u{1c5}ungla.elm",
            "src/helpers/Utils.elm",
            "src/utils.elm",
            "src/My-Module.elm",
            "src/été.elm",
            "src/Ⅷx.elm",
            "src/Aⅷ.elm",
            "src/A٣.elm",
            "src/A\u{345}.elm",
            "src/A\u{5b0}.elm",
            "src/\u{1F130}x.elm",
        ] {
            let error = name(odd).unwrap_err();
            assert!(
                error.contains("cannot be part of a module name"),
                "{odd}: {error}"
            );
        }
    }

    #[test]
    fn test_a_new_file_and_a_new_directory_are_spelled_as_the_module_name_is() {
        let (temp_dir, mut workspace) = create_test_workspace();
        let src = temp_dir.path().join("src");
        fs::write(src.join("Utils.elm"), "module Utils exposing (..)\n").unwrap();
        workspace.initialize().unwrap();
        let uri = Url::from_file_path(src.join("Utils.elm")).unwrap();

        // The caller writes each accent as a letter and a mark. A file system
        // that tells the two forms apart would keep that, and the compiler
        // looks for the module under the form its name has, one letter.
        let renamed = workspace
            .rename_file(&uri, "E\u{301}te\u{301}.elm")
            .unwrap();
        assert_eq!(renamed.new_module_name, "\u{c9}t\u{e9}");
        assert_eq!(
            renamed.new_path,
            src.join("\u{c9}t\u{e9}.elm").to_string_lossy()
        );
        let moved = workspace
            .move_file(&uri, "src/Cafe\u{301}/E\u{301}te\u{301}.elm")
            .unwrap();
        assert_eq!(moved.new_module_name, "Caf\u{e9}.\u{c9}t\u{e9}");
        assert_eq!(
            moved.new_path,
            src.join("Caf\u{e9}/\u{c9}t\u{e9}.elm").to_string_lossy()
        );

        // A directory that is there keeps the spelling it was called by
        fs::create_dir(src.join("Cafe\u{301}")).unwrap();
        let into = workspace
            .move_file(&uri, "src/Cafe\u{301}/E\u{301}te\u{301}.elm")
            .unwrap();
        assert_eq!(
            into.new_path,
            src.join("Cafe\u{301}/\u{c9}t\u{e9}.elm").to_string_lossy()
        );
    }

    #[test]
    fn test_a_file_indexed_at_startup_is_not_a_disk_change() {
        let (temp_dir, mut workspace) = create_test_workspace();
        write_settled(
            &temp_dir.path().join("src").join("A.elm"),
            "module A exposing (..)\n",
        );

        workspace.initialize().unwrap();
        assert_eq!(workspace.take_disk_changes(), DiskChanges::default());
    }

    #[test]
    fn test_a_file_written_moments_ago_is_read_again_until_it_settles() {
        let (temp_dir, mut workspace) = create_test_workspace();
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
        let (temp_dir, mut workspace) = create_test_workspace();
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
        let (temp_dir, mut workspace) = create_test_workspace();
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
    fn test_elm_json_counts_as_changed_when_it_reads_differently() {
        let (temp_dir, workspace) = create_test_workspace();
        let elm_json = temp_dir.path().join("elm.json");
        assert!(!workspace.elm_json_changed());

        // Written again with the same text, which only moves its modification time
        fs::write(&elm_json, r#"{ "source-directories": ["src"] }"#).unwrap();
        assert!(!workspace.elm_json_changed());

        fs::write(&elm_json, r#"{ "source-directories": ["src", "lib"] }"#).unwrap();
        assert!(workspace.elm_json_changed());
        fs::remove_file(&elm_json).unwrap();
        assert!(workspace.elm_json_changed());
    }

    #[test]
    fn test_a_file_that_could_not_be_read_at_startup_is_looked_at_again() {
        let (temp_dir, mut workspace) = create_test_workspace();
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

        let (temp_dir, mut workspace) = create_test_workspace();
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
    fn test_an_elm_json_that_is_there_and_cannot_be_read_is_an_error() {
        let (temp_dir, mut workspace) = create_test_workspace();
        let elm_json = temp_dir.path().join("elm.json");

        // Not text. Reading it fails as it does without read permission.
        fs::write(&elm_json, [0xff, 0xfe]).unwrap();
        assert!(workspace.elm_json_changed());
        let error = workspace.initialize().unwrap_err();
        assert_eq!(error.to_string(), "stream did not contain valid UTF-8");

        // A project without elm.json is a different matter: its modules are taken to be in src
        fs::remove_file(&elm_json).unwrap();
        workspace.initialize().unwrap();
        assert!(!workspace.elm_json_changed());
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
    fn test_a_package_keeps_its_modules_in_src() {
        let temp_dir = TempDir::new().unwrap();
        let a = temp_dir.path().join("src").join("A.elm");
        // A package's elm.json has no source-directories
        fs::write(temp_dir.path().join("elm.json"), r#"{ "type": "package" }"#).unwrap();
        let mut workspace = Workspace::new(temp_dir.path().to_path_buf());
        workspace.initialize().unwrap();

        // src need not be there when the server starts
        fs::create_dir(a.parent().unwrap()).unwrap();
        write_settled(&a, "module A exposing (..)\n");
        assert_eq!(
            workspace.take_disk_changes(),
            DiskChanges {
                changed: vec![a],
                deleted: vec![]
            }
        );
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

    #[test]
    fn test_extract_module_name_from_content() {
        let content = "module MyModule exposing (..)";
        assert_eq!(
            file_operations::extract_module_name_from_content(content),
            Some("MyModule".to_string())
        );

        let content2 = "module Utils.Helper exposing (helper)";
        assert_eq!(
            file_operations::extract_module_name_from_content(content2),
            Some("Utils.Helper".to_string())
        );

        let accented = "module Été.Modèle exposing (..)";
        assert_eq!(
            file_operations::extract_module_name_from_content(accented),
            Some("Été.Modèle".to_string())
        );

        let content3 = "-- no module declaration";
        assert_eq!(
            file_operations::extract_module_name_from_content(content3),
            None
        );

        let ports = "port module Ports exposing (send)\n\n\nport send : String -> Cmd msg\n";
        assert_eq!(
            file_operations::extract_module_name_from_content(ports),
            Some("Ports".to_string())
        );

        let laid_out = "module  Data.RataDie\n    exposing\n        ( RataDie\n        )\n";
        assert_eq!(
            file_operations::extract_module_name_from_content(laid_out),
            Some("Data.RataDie".to_string())
        );

        // A line in a comment that reads like a declaration is none
        let below_a_comment =
            "{- Once this was\nmodule Notes exposing (..)\n-}\nmodule Main exposing (..)\n";
        assert_eq!(
            file_operations::extract_module_name_from_content(below_a_comment),
            Some("Main".to_string())
        );
    }

    #[test]
    fn test_every_name_that_a_tool_gives_a_module_is_one_the_parser_reads() {
        for name in [
            "Utils",
            "\u{c9}t\u{e9}",
            "Caf\u{e9}2_b",
            "A\u{1c5}",
            "A\u{2b0}",
            "A\u{5d0}",
        ] {
            assert!(is_module_segment(name), "{name}");
            assert_eq!(
                file_operations::extract_module_name_from_content(&format!(
                    "module {name} exposing (..)\n"
                )),
                Some(name.to_string())
            );
        }
        // The compiler takes a name that starts with two capitals in one letter. The parser does not.
        let two_in_one = "\u{1c5}ungla";
        assert!(!is_module_segment(two_in_one));
        assert_eq!(
            file_operations::extract_module_name_from_content(&format!(
                "module {two_in_one} exposing (..)\n"
            )),
            None
        );
    }

    #[test]
    fn test_an_import_is_found_however_it_is_laid_out() {
        let (temp_dir, mut workspace) = create_test_workspace();
        let src = temp_dir.path().join("src");
        fs::write(
            src.join("Utils.elm"),
            "module Utils exposing (helper)\n\n\nhelper =\n    1\n",
        )
        .unwrap();
        let importer = |name: &str, top: &str| {
            let path = src.join(format!("{name}.elm"));
            let text = format!("module {name} exposing (..)\n\n{top}\n\n\nvalue =\n    1\n");
            fs::write(&path, text).unwrap();
            Url::from_file_path(path).unwrap()
        };
        // Two spaces, and "exposing" on a line of its own. The compiler takes both.
        let spaced = importer("Spaced", "import  Utils exposing (helper)");
        let split = importer("Split", "import Utils\n    exposing (helper)");
        // A line in a comment or in a string that reads like an import is none
        let quoted = importer(
            "Quoted",
            "{- import Utils -}\n-- import Utils\ntext =\n    \"\"\"\nimport Utils\n\"\"\"",
        );
        workspace.initialize().unwrap();

        let utils = Url::from_file_path(src.join("Utils.elm")).unwrap();
        let result = workspace.rename_file(&utils, "Helpers.elm").unwrap();
        let edits = |uri: &Url| {
            result.changes.get(uri).map(|edits| {
                edits
                    .iter()
                    .map(|edit| {
                        let Range { start, end } = edit.range;
                        (start.line, start.character, end.character)
                    })
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(edits(&spaced), Some(vec![(2, 8, 13)]));
        assert_eq!(edits(&split), Some(vec![(2, 7, 12)]));
        assert_eq!(edits(&quoted), None);
        assert_eq!(result.files_updated, 2);
    }

    #[test]
    fn test_find_module_name_range() {
        let range = |content: &str| {
            file_operations::find_module_name_range(content)
                .map(|range| (range.start.line, range.start.character, range.end.character))
        };
        assert_eq!(
            range("module MyModule exposing (..)\n\nvalue = 42"),
            Some((0, 7, 15))
        );
        assert_eq!(
            range("port module Ports exposing (send)\n"),
            Some((0, 12, 17))
        );
        // Columns count bytes, as everywhere in the language server: "Été" is five of them
        assert_eq!(range("module Été exposing (..)\n"), Some((0, 7, 12)));
        // The compiler takes any number of spaces, and the word "exposing" on
        // the next line, where an old elm-format put it
        assert_eq!(range("module  Utils   exposing (..)\n"), Some((0, 8, 13)));
        assert_eq!(
            range("-- a date\nmodule RataDie\n    exposing\n        ( RataDie\n        )\n"),
            Some((1, 7, 14))
        );
        // A line in a comment above the declaration that reads like one
        assert_eq!(
            range("{-\nmodule Notes exposing (..)\n-}\nmodule Main exposing (..)\n"),
            Some((3, 7, 11))
        );
        // A line that only begins like a module line
        assert_eq!(range("module Utils is the one to read\n"), None);
        assert_eq!(range("module Utils\n\nexposing nothing\n"), None);
        assert_eq!(range("module utils exposing (..)\n"), None);
    }

    #[test]
    fn test_a_binding_lists_its_uses_and_a_package_name_its_namesakes() {
        let main = "module Main exposing (..)

total item =
    let
        twice : Int -> Int
        twice n =
            n * item.price

        ( low, high ) =
            ( twice 1, List.sum [ 2 ] )
    in
    case low of
        n ->
            { item | price = n + high }

other item =
    List.sum item
";
        let (dir, workspace) = test_support::project(&[("Main.elm", main)]);
        let uri = test_support::uri_of(&dir, "Main.elm");
        let lines = |places: Vec<Location>| -> Vec<u32> {
            places.iter().map(|p| p.range.start.line + 1).collect()
        };
        let bound = |line: u32, character: u32| {
            let found = workspace.local_references(&uri, Position::new(line - 1, character));
            found.map(lines)
        };
        assert_eq!(bound(3, 6), Some(vec![3, 7, 14]));
        assert_eq!(bound(6, 8), Some(vec![5, 6, 10]));
        assert_eq!(bound(6, 14), Some(vec![6, 7]));
        assert_eq!(bound(9, 10), Some(vec![9, 12]));
        assert_eq!(bound(13, 8), Some(vec![13, 14]));
        assert_eq!(bound(16, 0), None);
        assert_eq!(lines(workspace.namesakes("sum")), [10, 17]);
    }

    #[test]
    fn test_leftovers_classifies_code_comments_and_strings() {
        let main = "module Main exposing (..)

-- Markdown in line comment
{- Markdown in block comment -}

label : String
label =
    \"Api.ScalarCodecs.Markdown\"

notWhole : String
notWhole =
    \"MarkdownRenamed\"
";
        let other = "module Other exposing (Markdown)

type Markdown = Markdown
";
        let (_dir, workspace) =
            test_support::project(&[("Main.elm", main), ("Other.elm", other)]);
        let report = workspace.leftovers("Markdown");
        assert_eq!(report.code_count, 3);
        assert_eq!(report.code_examples, vec!["src/Other.elm:1"]);
        assert_eq!(report.comment_count, 2);
        assert_eq!(report.string_count, 1);
    }

    #[test]
    fn test_leftovers_give_the_first_use_of_each_file_in_their_order_five_at_most() {
        let files: Vec<(String, String)> = (0..7)
            .map(|i| {
                let blank = "\n".repeat(i);
                (
                    format!("M{i}.elm"),
                    format!("module M{i} exposing (..)\n{blank}\nx = Markdown\n\ny = Markdown\n"),
                )
            })
            .collect();
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();
        let (_dir, workspace) = test_support::project(&files);
        let report = workspace.leftovers("Markdown");
        assert_eq!(report.code_count, 14);
        assert_eq!(
            report.code_examples,
            (0..5)
                .map(|i| format!("src/M{i}.elm:{}", i + 3))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_a_changed_file_takes_its_old_symbols_out_and_leaves_those_of_others() {
        let (dir, mut workspace) = test_support::project(&[
            ("A.elm", "module A exposing (..)\n\nview = 1\n"),
            ("B.elm", "module B exposing (..)\n\nview = 2\n"),
        ]);
        let modules_of = |workspace: &Workspace, name: &str| -> Vec<String> {
            let mut modules: Vec<String> = workspace
                .get_symbols(name)
                .into_iter()
                .map(|symbol| symbol.module_name)
                .collect();
            modules.sort();
            modules
        };
        assert_eq!(modules_of(&workspace, "view"), ["A", "B"]);
        let a = test_support::uri_of(&dir, "A.elm");
        workspace.update_file(&a, "module A exposing (..)\n\nshow = 1\n");
        assert_eq!(modules_of(&workspace, "view"), ["B"]);
        assert_eq!(modules_of(&workspace, "show"), ["A"]);
        workspace.update_file(&a, "module A exposing (..)\n\nview = 1\n");
        assert_eq!(modules_of(&workspace, "view"), ["A", "B"]);
        assert!(modules_of(&workspace, "show").is_empty());
    }

    #[test]
    fn test_find_definition_from_respects_qualifier_alias_exposing_and_own_module() {
        let aaa = "module Aaa exposing (helper)\n\n\nhelper : String\nhelper =\n    \"aaa\"\n";
        let other = "module Other exposing (helper)\n\n\nhelper : String\nhelper =\n    \"other\"\n";
        let exposed = "module Exposed exposing (greet)\n\n\ngreet : String\ngreet =\n    \"hi\"\n";
        let main = "module Main exposing (main)\n\nimport Exposed exposing (greet)\nimport Other as O\n\n\nhelper : String\nhelper =\n    \"own\"\n\n\nmain : String\nmain =\n    O.helper ++ helper ++ greet\n";
        let (dir, workspace) = test_support::project(&[
            ("Aaa.elm", aaa),
            ("Other.elm", other),
            ("Exposed.elm", exposed),
            ("Main.elm", main),
        ]);
        let main_uri = test_support::uri_of(&dir, "Main.elm");

        let q = workspace.qualifier_at(&main_uri, Position::new(13, 6));
        assert_eq!(q.as_deref(), Some("O"));
        let aliased = workspace
            .find_definition_from(&main_uri, q.as_deref(), "helper")
            .unwrap();
        assert_eq!(aliased.module_name, "Other");

        let own = workspace
            .find_definition_from(&main_uri, None, "helper")
            .unwrap();
        assert_eq!(own.module_name, "Main");

        let imp = workspace
            .find_definition_from(&main_uri, None, "greet")
            .unwrap();
        assert_eq!(imp.module_name, "Exposed");

        assert!(workspace
            .find_definition_from(&main_uri, Some("Missing"), "helper")
            .is_none());

        // A bare core default (`identity`) does not fall back to an unrelated project module,
        // and an `exposing (..)` import skips unexposed private helpers.
        let unimported = "module Unimported exposing (identity)\n\n\nidentity : a -> a\nidentity x =\n    x\n";
        let inner = "module Inner exposing (publicFn)\n\n\npublicFn : Int\npublicFn =\n    1\n\n\nstep : Int\nstep =\n    2\n";
        let outer = "module Outer exposing (step)\n\n\nstep : Int\nstep =\n    3\n";
        let consumer = "module Consumer exposing (x)\n\nimport Inner exposing (..)\nimport Outer exposing (..)\n\n\nx : Int\nx =\n    identity step\n";
        let (dir2, ws2) = test_support::project(&[
            ("Unimported.elm", unimported),
            ("Inner.elm", inner),
            ("Outer.elm", outer),
            ("Consumer.elm", consumer),
        ]);
        let consumer_uri = test_support::uri_of(&dir2, "Consumer.elm");
        // Bare `identity` never jumps to unimported `Unimported.identity`
        assert!(ws2
            .find_definition_from(&consumer_uri, None, "identity")
            .is_none_or(|sym| sym.module_name == "Basics"));
        // Bare `step` resolves to `Outer` (which exposes `step`), not `Inner` (where `step` is private)
        let step = ws2
            .find_definition_from(&consumer_uri, None, "step")
            .expect("step from Outer");
        assert_eq!(step.module_name, "Outer");
    }

    #[test]
    fn test_did_open_and_fast_scan_agree_on_local_let_shadowing() {
        // A `let`-bound `inner` inside `outer` must not enter the global symbol
        // table when updated via `parse_file` (`didOpen`).
        let other = "module Other exposing (inner)\n\ninner : Int -> Int\ninner x = x\n";
        let a = "module A exposing (..)\n\nimport Other exposing (inner)\n\nouter r =\n    let\n        inner x = x\n    in\n    inner r\n\nuse = inner 1\n";
        let (dir, mut ws) = test_support::project(&[("Other.elm", other), ("A.elm", a)]);
        let a_uri = test_support::uri_of(&dir, "A.elm");

        // After startup fast-scan, `inner` resolves to `Other`
        let def1 = ws.find_definition_from(&a_uri, None, "inner").unwrap();
        assert_eq!(def1.module_name, "Other");

        // After full tree-sitter `parse_file` (same path as `didOpen`), `inner` still resolves to `Other`
        let parsed = Workspace::parse_file(&ws.parser, a);
        ws.update_parsed_file(&a_uri, Arc::from(a), parsed);
        let def2 = ws.find_definition_from(&a_uri, None, "inner").unwrap();
        assert_eq!(def2.module_name, "Other");
    }

    #[test]
    fn test_deeply_nested_parens_survives_references_and_rename() {
        // Iterative `walk_below` and `local_binding_below` must not stack overflow.
        let depth = 25_000usize;
        let mut src = String::with_capacity(depth * 2 + 128);
        src.push_str("module Deep exposing (helper, value)\n\nhelper : Int -> Int\nhelper x = x\n\nvalue : Int\nvalue =\n    ");
        for _ in 0..depth {
            src.push('(');
        }
        src.push_str("helper 1");
        for _ in 0..depth {
            src.push(')');
        }
        src.push('\n');
        let (dir, ws) = test_support::project(&[("Deep.elm", &src)]);
        let uri = test_support::uri_of(&dir, "Deep.elm");
        let target = resolve::Target {
            module: "Deep",
            name: "helper",
            namespace: resolve::Namespace::Value,
        };

        let uses = ws.uses_of(&target).unwrap();
        assert_eq!(uses.len(), 1);
        assert_eq!(
            uses[0].places.len(),
            4,
            "exposing, annotation, declaration, and nested call"
        );
        let renamed = ws.rename_references(&target, "assist").unwrap().unwrap();
        assert_eq!(renamed.len(), 4);
        assert!(renamed.iter().all(|loc| loc.uri == uri));
    }
}
