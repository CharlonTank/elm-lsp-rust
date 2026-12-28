//! The index of a project's files: their texts, and the header and the
//! declarations of each module.

use lsp_types::Url;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use super::disk::{file_at, Absent, FileStamp};
use super::{ElmModule, ExposingInfo, GlobalSymbol, ImportInfo, Workspace};
use crate::elm_scan::{scan_elm_file, ScannedFile};
use crate::failure::{Failure, Outcome};
use crate::parallel::in_parallel;
use crate::parser::{child_of_kind, ElmParser};
use crate::paths::{is_same_path, says_nothing_is_there};
use crate::symbol::ElmSymbol;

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
pub(super) struct ReadFile {
    pub(super) uri: Url,
    content: Arc<str>,
    pub(super) parsed: Option<Parsed>,
}

/// Read and scan one source file without retaining a syntax tree
pub(super) fn read_file(parser: &ElmParser, path: &Path) -> Outcome<ReadFile> {
    let content: Arc<str> = Arc::from(std::fs::read_to_string(path)?);
    let uri = Url::from_file_path(path).map_err(|_| Failure::from("Invalid path"))?;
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

impl Workspace {
    /// Index all .elm files in the workspace
    pub fn index_all_files(&mut self) -> Outcome<()> {
        let files_to_index = self.source_files();
        // Stamped before the files are read, so a change in between shows up as one later
        self.file_stamps = files_to_index
            .iter()
            .map(|path| (path.clone(), FileStamp::of(path)))
            .collect();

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
                    Err(e) => self.mark_unreadable(path, e.to_string()),
                }
            }
        }

        Ok(())
    }

    /// Index a single file
    #[cfg(test)]
    pub fn index_file(&mut self, path: &Path) -> Outcome<()> {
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

    /// The syntax tree of a file, if the cache still has that of this text
    pub(super) fn kept_tree(&self, uri: &str, source: &Arc<str>) -> Option<Arc<tree_sitter::Tree>> {
        self.tree_cache.lock().ok()?.get(uri, source)
    }

    /// Parse (or retrieve from the byte-budgeted LRU cache) the syntax tree and
    /// source text of an indexed file.
    pub fn parse_uri(&self, uri: &str) -> Option<(Arc<tree_sitter::Tree>, Arc<str>)> {
        let source = self.sources.get(uri)?.clone();
        if let Some(tree) = self.kept_tree(uri, &source) {
            return Some((tree, source));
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
        // local `let` bindings are found in the file itself.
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
            named_by_types: OnceLock::new(),
        });
    }

    /// True when another file holds this module name with the better claim to
    /// it: that file lies where the name says, and the one at `path` does
    /// not. A copy that still declares the module it was made from is such a
    /// file. The compiler reads the other one and never this.
    fn has_to_wait(&self, path: &Path, module_name: &str) -> bool {
        self.modules.get(module_name).is_some_and(|holder| {
            !is_same_path(&holder.path, path)
                && self.is_at_home(&holder.path, module_name)
                && !self.is_at_home(path, module_name)
        })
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
                if !is_same_path(&before.path, &path) {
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
    pub fn notify_file_renamed(&mut self, old_path: &Path, new_path: &Path) -> Outcome<()> {
        let text = std::fs::read_to_string(new_path)?;
        let new_uri = Url::from_file_path(new_path).map_err(|_| Failure::from("Invalid path"))?;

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
}

#[cfg(test)]
mod tests {
    use super::super::disk::DiskChanges;
    use super::super::resolve::{Namespace, Target};
    use super::super::test_support::{project, uri_of, write_settled};
    use super::*;
    use lsp_types::Range;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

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
        let (temp_dir, mut workspace) = project(&[]);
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
            let (temp_dir, mut workspace) = project(&[]);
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
        let (temp_dir, mut workspace) = project(&[]);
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
        let (temp_dir, mut workspace) = project(&[]);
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
    fn test_a_file_is_no_copy_of_itself_under_another_spelling() {
        let (temp_dir, mut workspace) = project(&[]);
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
    fn test_an_import_is_found_however_it_is_laid_out() {
        let (temp_dir, mut workspace) = project(&[]);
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
    fn test_a_changed_file_takes_its_old_symbols_out_and_leaves_those_of_others() {
        let (dir, mut workspace) = project(&[
            ("A.elm", "module A exposing (..)\n\nview = 1\n"),
            ("B.elm", "module B exposing (..)\n\nview = 2\n"),
        ]);
        let modules_of = |workspace: &Workspace, name: &str| -> Vec<String> {
            let symbols = workspace.symbols.get(name);
            let mut modules: Vec<_> = symbols.map(|symbol| symbol.module_name.clone()).collect();
            modules.sort();
            modules
        };
        assert_eq!(modules_of(&workspace, "view"), ["A", "B"]);
        let a = uri_of(&dir, "A.elm");
        workspace.update_file(&a, "module A exposing (..)\n\nshow = 1\n");
        assert_eq!(modules_of(&workspace, "view"), ["B"]);
        assert_eq!(modules_of(&workspace, "show"), ["A"]);
        workspace.update_file(&a, "module A exposing (..)\n\nview = 1\n");
        assert_eq!(modules_of(&workspace, "view"), ["A", "B"]);
        assert!(modules_of(&workspace, "show").is_empty());
    }

    #[test]
    fn test_did_open_and_fast_scan_agree_on_local_let_shadowing() {
        // A `let`-bound `inner` inside `outer` must not enter the global symbol
        // table when updated via `parse_file` (`didOpen`).
        let other = "module Other exposing (inner)\n\ninner : Int -> Int\ninner x = x\n";
        let a = "module A exposing (..)\n\nimport Other exposing (inner)\n\nouter r =\n    let\n        inner x = x\n    in\n    inner r\n\nuse = inner 1\n";
        let (dir, mut ws) = project(&[("Other.elm", other), ("A.elm", a)]);
        let a_uri = uri_of(&dir, "A.elm");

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
        let (dir, ws) = project(&[("Deep.elm", &src)]);
        let uri = uri_of(&dir, "Deep.elm");
        let target = Target {
            module: "Deep",
            name: "helper",
            namespace: Namespace::Value,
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
