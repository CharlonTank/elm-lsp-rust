//! The Elm project as the tools see it: its index, what the names in it lead to, and
//! the refactorings.

use lsp_types::{Range, TextEdit, Url};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use crate::failure::Outcome;
use crate::field_inference::PackageCache;
use crate::files::is_evergreen;
use crate::parser::{ElmParser, TreeCache};
use crate::programs::Programs;
use crate::symbol::ElmSymbol;
use disk::FileStamp;
use kept_types::NamedByTypes;
use packages::PackageIndex;
use symbol_table::SymbolTable;

mod arguments;
pub(crate) mod at_position;
mod bindings;
mod brackets;
mod code_actions;
mod companions;
mod declarations;
mod defaults;
mod definitions;
mod disk;
mod drafting;
mod elm_json;
mod erd;
mod field_addition;
mod field_change;
mod field_operations;
mod file_operations;
mod finding;
mod folding;
mod index;
mod kept_types;
mod leftovers;
mod listed_items;
mod module_names;
mod move_function;
mod names;
mod packages;
mod replacements;
mod resolve;
mod showing;
mod symbol_table;
#[cfg(test)]
pub(crate) mod test_support;
mod types;
mod unused_imports;
mod variant_mentions;
mod variant_operations;
mod variant_rule;

pub use arguments::Argument;
pub(crate) use at_position::{Changes, Kind};
pub use brackets::needs_brackets_at;
pub use code_actions::{CodeFix, MissingName};
pub use companions::Companions;
pub use declarations::{
    declaration_lines, write_declarations, write_module, DeclarationLines, Wanted,
};
pub(crate) use drafting::Checked;
pub(crate) use elm_json::{compilers_for, unreadable_elm_json, TEST_DIRECTORY};
pub use field_addition::{NewField, NewValue};
pub use field_change::FieldChange;
pub(crate) use index::FILES_PER_GROUP;
pub(crate) use module_names::is_name;
pub(crate) use move_function::{MovePlan, NewCalls};
pub use resolve::{Namespace, Target};
pub use showing::{Reader, Shown, ShownDeclaration, ShownUse};
pub use types::*;
pub use variant_operations::VariantRemoval;
pub use variant_rule::variant_rule;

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
    /// What its types name, once somebody has asked. A new text of the file makes a new module.
    named_by_types: OnceLock<NamedByTypes>,
}

#[derive(Debug, Clone)]
pub struct ImportInfo {
    pub module_name: String,
    pub alias: Option<String>,
    pub exposing: ExposingInfo,
}

impl ImportInfo {
    /// What stands in front of the names of the module
    fn qualifier(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.module_name)
    }
}

#[derive(Debug, Clone)]
pub enum ExposingInfo {
    All,
    Explicit(Vec<String>),
}

/// Global symbol entry in the index
#[derive(Debug, Clone)]
pub struct GlobalSymbol {
    pub name: String,
    pub module_name: String,
    pub definition_uri: Url,
    pub definition_range: Range,
}

impl GlobalSymbol {
    fn new(symbol: &ElmSymbol, module_name: &str, uri: &Url) -> Self {
        GlobalSymbol {
            name: symbol.name.clone(),
            module_name: module_name.to_string(),
            definition_uri: uri.clone(),
            definition_range: symbol.definition_range,
        }
    }
}

/// Protected files in Lamdera projects that should not be renamed/moved
const LAMDERA_PROTECTED_FILES: &[&str] = &["Env.elm", "Types.elm", "Frontend.elm", "Backend.elm"];

/// The module that declares the types of LAMDERA_PROTECTED_TYPES
const TYPES_MODULE: &str = "Types";

/// The types that Lamdera looks for in a project
const LAMDERA_PROTECTED_TYPES: &[&str] = &[
    "FrontendMsg",
    "BackendMsg",
    "ToBackend",
    "ToFrontend",
    "FrontendModel",
    "BackendModel",
];

/// The workspace index - tracks all symbols across all files
pub struct Workspace {
    pub root_path: PathBuf,
    /// The compiler of the project, which tells where its packages are
    pub programs: Programs,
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
    /// Where the packages of the project are, asked of its compiler on the first lookup
    package_caches: OnceLock<Vec<PathBuf>>,
    packages: OnceLock<PackageIndex>,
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
            programs: Programs::of(&root_path, false),
            root_path,
            source_dirs: Vec::new(),
            modules: HashMap::new(),
            symbols: SymbolTable::default(),
            module_at: HashMap::new(),
            parser: ElmParser::new(),
            sources: HashMap::new(),
            tree_cache: Mutex::new(TreeCache::default()),
            is_lamdera_project: false,
            package_caches: OnceLock::new(),
            packages: OnceLock::new(),
            package_cache: PackageCache::default(),
            file_stamps: HashMap::new(),
            elm_json_text: None,
            listed_source_dirs: Vec::new(),
            unreadable: BTreeMap::new(),
            hidden: Vec::new(),
            displaced: BTreeMap::new(),
        }
    }

    /// Whether Lamdera looks for this type or function in this module, so that
    /// it keeps its name and stays there
    pub fn is_needed_by_lamdera(&self, module: &str, name: &str) -> bool {
        let is_needed = match module {
            TYPES_MODULE => LAMDERA_PROTECTED_TYPES.contains(&name),
            "Frontend" | "Backend" => name == "app",
            _ => false,
        };
        self.is_lamdera_project && is_needed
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
    pub fn initialize(&mut self) -> Outcome<()> {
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
}
