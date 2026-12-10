use dashmap::DashMap;
use std::path::PathBuf;
use std::sync::RwLock;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer};

use crate::diagnostics::{DiagnosticsProvider, NoVerdict};
use crate::document::{Document, VariantInfo};
use crate::parser::ElmParser;
use crate::workspace::{BranchConfig, Workspace};

// Custom commands
const CMD_MOVE_FUNCTION: &str = "elm.moveFunction";
const CMD_GET_DIAGNOSTICS: &str = "elm.getDiagnostics";
const CMD_PREPARE_REMOVE_VARIANT: &str = "elm.prepareRemoveVariant";
const CMD_REMOVE_VARIANT: &str = "elm.removeVariant";
const CMD_RENAME_FILE: &str = "elm.renameFile";
const CMD_MOVE_FILE: &str = "elm.moveFile";
const CMD_RENAME_VARIANT: &str = "elm.renameVariant";
const CMD_RENAME_TYPE: &str = "elm.renameType";
const CMD_RENAME_FUNCTION: &str = "elm.renameFunction";
const CMD_NOTIFY_FILE_RENAMED: &str = "elm.notifyFileRenamed";
const CMD_GENERATE_ERD: &str = "elm.generateErd";
const CMD_PREPARE_REMOVE_FIELD: &str = "elm.prepareRemoveField";
const CMD_FIELD_RECORDS_LEFT_BEHIND: &str = "elm.fieldRecordsLeftBehind";
const CMD_REMOVE_FIELD: &str = "elm.removeField";
const CMD_PREPARE_ADD_VARIANT: &str = "elm.prepareAddVariant";
const CMD_ADD_VARIANT: &str = "elm.addVariant";
const CMD_SYNC_WITH_DISK: &str = "elm.syncWithDisk";
const CMD_UNREAD_RANGES: &str = "elm.unreadRanges";
const CMD_USED_IMPORTS: &str = "elm.usedImports";

pub struct ElmLanguageServer {
    client: Client,
    documents: DashMap<Url, Document>,
    parser: ElmParser,
    /// The project directory the client named when it connected
    root: RwLock<Option<PathBuf>>,
    /// The index of that project. `None` while its elm.json cannot be read.
    workspace: RwLock<Option<Workspace>>,
    /// The files beyond the source directories that the last index held,
    /// kept while there is none, for the next one to take over
    beyond_the_walk: RwLock<Vec<PathBuf>>,
    diagnostics_provider: RwLock<DiagnosticsProvider>,
}

impl ElmLanguageServer {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            documents: DashMap::new(),
            parser: ElmParser::new(),
            root: RwLock::new(None),
            workspace: RwLock::new(None),
            beyond_the_walk: RwLock::new(Vec::new()),
            diagnostics_provider: RwLock::new(DiagnosticsProvider::new()),
        }
    }

    /// Take in the new text of a document. This must not wait for anything:
    /// a client sends its request right behind the document, and that order
    /// holds only as long as a notification is done when its handler returns.
    fn on_change(&self, uri: Url, text: String, version: i32) {
        tracing::info!("on_change: uri={}", uri);
        let doc = Document::new(uri.clone(), text.clone(), version);

        if let Some(tree) = self.parser.parse(&text) {
            let symbols = self.parser.extract_symbols(&tree, &text);
            let mut doc = doc;
            doc.symbols = symbols;
            self.documents.insert(uri.clone(), doc);

            // Update workspace index
            if let Ok(mut ws) = self.workspace.write() {
                if let Some(workspace) = ws.as_mut() {
                    workspace.update_file(&uri, &text);
                }
            }
        } else {
            tracing::warn!("Failed to parse document");
            self.documents.insert(uri.clone(), doc);
        }

        // No diagnostics are published here. They come from the Elm compiler,
        // which can take seconds, and every tool call opens its document
        // first. Clients ask for them with the elm.getDiagnostics command.
    }

    /// Refuse a request that starts from a file which waits for its module
    /// name, such as a copy that still declares the module it was made from.
    /// The index holds nothing of that file, so the answer would come from
    /// other files: a rename that starts in the copy would edit the original.
    /// The symbols of the file itself are refused with the rest, because
    /// moving a function starts from them and goes on to the importers of
    /// the module, which are the other file's.
    fn refuse_a_waiting_file(&self, uri: &Url) -> Result<()> {
        let Ok(path) = uri.to_file_path() else {
            return Ok(());
        };
        let waiting = self.workspace.read().ok().and_then(|ws| {
            let workspace = ws.as_ref()?;
            let (module_name, holder) = workspace.waits_behind(&path)?;
            Some((
                module_name.to_string(),
                holder.to_path_buf(),
                workspace.is_in_source_directory(&path),
            ))
        });
        let Some((module_name, holder, among_the_sources)) = waiting else {
            return Ok(());
        };
        // Below a source directory the compiler never reads such a file, so it is a
        // copy, or misnamed. Elsewhere it can be a program of its own that the
        // compiler builds when given its path, and has to be told so with more care.
        let message = if among_the_sources {
            format!(
                "{} declares module {}, which is the module of {}. Give it a name of its own with elm_rename_file, or edit its module line, and repeat the call.",
                path.display(),
                module_name,
                holder.display()
            )
        } else {
            format!(
                "{} declares module {}, and so does {}, which lies where a source directory spells that name. The index keeps one file for each module name, so it keeps nothing of this file, which is in no source directory, and no tool can start from it. If it is a copy, give it a name of its own with elm_rename_file and repeat the call.",
                path.display(),
                module_name,
                holder.display()
            )
        };
        Err(tower_lsp::jsonrpc::Error::invalid_params(message))
    }

    /// Drop a file that is gone from the open documents and from the index.
    fn forget_file(&self, uri: &Url) {
        self.documents.remove(uri);
        if let Ok(mut ws) = self.workspace.write() {
            if let Some(workspace) = ws.as_mut() {
                workspace.remove_file(uri);
            }
        }
    }

    /// Get the word at a position in the document
    fn get_word_at_position(&self, uri: &Url, position: Position) -> Option<String> {
        // Try from open document first
        if let Some(doc) = self.documents.get(uri) {
            if let Some(line) = doc.get_line(position.line) {
                return self.extract_word_from_line(line, position.character as usize);
            }
        }

        // Fallback: read from disk if document not open
        if let Ok(path) = uri.to_file_path() {
            if let Ok(content) = std::fs::read_to_string(&path) {
                if let Some(line) = content.lines().nth(position.line as usize) {
                    return self.extract_word_from_line(line, position.character as usize);
                }
            }
        }

        None
    }

    fn extract_word_from_line(&self, line: &str, col: usize) -> Option<String> {
        self.extract_word_from_line_impl(line, col, true)
    }

    /// Extract just the immediate word (no dots) from a line
    /// The qualifier of the name at `position` in the file at `uri`, read
    /// from the tree and the text that the index holds, which go together
    fn qualifier_in(workspace: &Workspace, uri: &Url, position: Position) -> Option<String> {
        let checker = &workspace.type_checker;
        let tree = checker.get_tree(uri.as_str())?;
        let source = checker.get_source(uri.as_str())?;
        Self::qualifier_at(tree, position, source)
    }

    /// The module or alias written before the name at `position`, as `Other`
    /// in `Other.helper` or `Page.Home` in `Page.Home.Model`. None for a bare
    /// name, and for a position on the qualifier itself.
    fn qualifier_at(tree: &tree_sitter::Tree, position: Position, source: &str) -> Option<String> {
        let point = tree_sitter::Point::new(position.line as usize, position.character as usize);
        // At the first character of the name, the dot before it ends there too
        let mut qid = Self::find_node_at_point(tree.root_node(), point)?;
        while !matches!(qid.kind(), "value_qid" | "upper_case_qid") {
            qid = qid.parent()?;
        }
        // Only the last part is the name; the parts before it name the module
        let name = qid.named_child(qid.named_child_count().checked_sub(1)?)?;
        if point < name.start_position() || point > name.end_position() {
            return None;
        }
        let written = source.get(qid.start_byte()..name.start_byte())?;
        let qualifier = written.trim_end_matches('.');
        (!qualifier.is_empty()).then(|| qualifier.to_string())
    }

    fn extract_simple_word_from_line(&self, line: &str, col: usize) -> Option<String> {
        self.extract_word_from_line_impl(line, col, false)
    }

    fn extract_word_from_line_impl(
        &self,
        line: &str,
        col: usize,
        include_dots: bool,
    ) -> Option<String> {
        // `col` is a column in bytes, as every column of the language server
        // is: a result gives it so, and it comes back so. One past the end of
        // the line names no word. One inside a character of several bytes
        // means that character.
        if col >= line.len() {
            return None;
        }
        let col = (0..=col)
            .rev()
            .find(|&at| line.is_char_boundary(at))
            .unwrap_or(0);

        let is_word_char =
            |c: char| -> bool { c.is_alphanumeric() || c == '_' || (include_dots && c == '.') };

        // Find word boundaries
        let start = line[..col]
            .char_indices()
            .rev()
            .take_while(|(_, c)| is_word_char(*c))
            .last()
            .map_or(col, |(at, _)| at);
        let end = line[col..]
            .char_indices()
            .find(|(_, c)| !is_word_char(*c))
            .map_or(line.len(), |(at, _)| col + at);

        if start < end {
            Some(line[start..end].to_string())
        } else {
            None
        }
    }

    fn get_variant_at_position(
        &self,
        uri: &Url,
        position: Position,
    ) -> Option<(String, VariantInfo, usize, usize, Vec<String>)> {
        if let Some(doc) = self.documents.get(uri) {
            for symbol in &doc.symbols {
                if symbol.kind == SymbolKind::ENUM {
                    for (idx, variant) in symbol.variants.iter().enumerate() {
                        if variant.range.start.line == position.line
                            && position.character >= variant.range.start.character
                            && position.character <= variant.range.end.character
                        {
                            let all_variants: Vec<String> =
                                symbol.variants.iter().map(|v| v.name.clone()).collect();
                            return Some((
                                symbol.name.clone(),
                                variant.clone(),
                                idx,
                                symbol.variants.len(),
                                all_variants,
                            ));
                        }
                    }
                }
            }
        }
        None
    }

    /// Get the type (custom type or type alias) at a position
    /// Returns (symbol_name, definition_range) if found
    fn get_type_at_position(&self, uri: &Url, position: Position) -> Option<(String, Range)> {
        if let Some(doc) = self.documents.get(uri) {
            for symbol in &doc.symbols {
                // ENUM = custom type, STRUCT = type alias
                if symbol.kind == SymbolKind::ENUM || symbol.kind == SymbolKind::STRUCT {
                    // Check if position is on the type name (definition_range)
                    if let Some(def_range) = symbol.definition_range {
                        if position.line == def_range.start.line
                            && position.character >= def_range.start.character
                            && position.character <= def_range.end.character
                        {
                            return Some((symbol.name.clone(), def_range));
                        }
                    }
                }
            }
        }
        None
    }

    /// Get the function at a position
    /// Returns (symbol_name, definition_range) if found
    fn get_function_at_position(&self, uri: &Url, position: Position) -> Option<(String, Range)> {
        if let Some(doc) = self.documents.get(uri) {
            for symbol in &doc.symbols {
                if symbol.kind == SymbolKind::FUNCTION {
                    // Check if position is on the function name (definition_range)
                    if let Some(def_range) = symbol.definition_range {
                        if position.line == def_range.start.line
                            && position.character >= def_range.start.character
                            && position.character <= def_range.end.character
                        {
                            return Some((symbol.name.clone(), def_range));
                        }
                    }

                    // Also check if position is on the type annotation name
                    if let Some(annot_range) = symbol.type_annotation_range {
                        if position.line == annot_range.start.line
                            && position.character >= annot_range.start.character
                            && position.character <= annot_range.end.character
                        {
                            // Return the definition_range for the actual rename operation
                            if let Some(def_range) = symbol.definition_range {
                                return Some((symbol.name.clone(), def_range));
                            }
                        }
                    }
                }
            }
        }
        None
    }

    /// Classify what kind of symbol is at a position
    /// Returns: "variant", "type", "function", "field", or "unknown"
    fn get_symbol_kind_at_position(
        &self,
        uri: &Url,
        position: Position,
        text: &str,
    ) -> &'static str {
        // Check for variant first (most specific)
        if self.get_variant_at_position(uri, position).is_some() {
            return "variant";
        }

        // Check for field
        if let Ok(ws) = self.workspace.read() {
            if let Some(workspace) = ws.as_ref() {
                if workspace
                    .get_field_at_position(uri, position, text)
                    .is_some()
                {
                    return "field";
                }
            }
        }

        // Check for type
        if self.get_type_at_position(uri, position).is_some() {
            return "type";
        }

        // Check for function
        if self.get_function_at_position(uri, position).is_some() {
            return "function";
        }

        "unknown"
    }

    /// Rename a symbol by its name directly (without using position lookup)
    fn rename_symbol_by_name(
        &self,
        uri: &Url,
        name: &str,
        new_name: &str,
    ) -> Result<Option<WorkspaceEdit>> {
        tracing::info!("Renaming {} to {}", name, new_name);

        // Check for shadowing: does the new name already exist in the defining file?
        // Read file content directly since document might not be opened
        if let Ok(file_path) = uri.to_file_path() {
            if let Ok(content) = std::fs::read_to_string(&file_path) {
                // Look for the new name as a word boundary match (not substring)
                let mut search_pos = 0;
                while let Some(pos) = content[search_pos..].find(new_name) {
                    let abs_pos = search_pos + pos;
                    let in_a_name = |c: char| c.is_alphanumeric() || c == '_';
                    let before_ok = !content[..abs_pos]
                        .chars()
                        .next_back()
                        .is_some_and(in_a_name);
                    let after_ok = !content[abs_pos + new_name.len()..]
                        .chars()
                        .next()
                        .is_some_and(in_a_name);
                    if before_ok && after_ok {
                        // Found a match - this would cause shadowing
                        let line_num = content[..abs_pos].matches('\n').count() + 1;
                        tracing::info!(
                            "Shadowing detected: '{}' already exists in {} at line {}",
                            new_name,
                            file_path.display(),
                            line_num
                        );
                        return Ok(None);
                    }
                    // On behind the first character of this match, which can be more than one byte
                    search_pos = abs_pos + new_name.chars().next().map_or(1, char::len_utf8);
                }
            }
        }

        let mut changes: std::collections::HashMap<Url, Vec<TextEdit>> =
            std::collections::HashMap::new();

        // Get cross-file references from workspace
        if let Ok(ws) = self.workspace.read() {
            if let Some(workspace) = ws.as_ref() {
                // Add definition location - prefer definition in the current file, skip Evergreen
                let definition = workspace
                    .get_symbols(name)
                    .into_iter()
                    .find(|s| {
                        &s.definition_uri == uri && !s.definition_uri.path().contains("/Evergreen/")
                    })
                    .or_else(|| {
                        workspace
                            .find_definition(name)
                            .filter(|s| !s.definition_uri.path().contains("/Evergreen/"))
                    });

                // Track ranges we've already added to avoid duplicates
                let mut seen_ranges: std::collections::HashSet<(String, u32, u32, u32, u32)> =
                    std::collections::HashSet::new();

                if let Some(symbol) = definition {
                    let key = (
                        symbol.definition_uri.to_string(),
                        symbol.definition_range.start.line,
                        symbol.definition_range.start.character,
                        symbol.definition_range.end.line,
                        symbol.definition_range.end.character,
                    );
                    seen_ranges.insert(key);
                    changes
                        .entry(symbol.definition_uri.clone())
                        .or_default()
                        .push(TextEdit {
                            range: symbol.definition_range,
                            new_text: new_name.to_string(),
                        });

                    // For types with same-named constructors (e.g., `type EventId = EventId Int`),
                    // also add the constructor definition to the changes
                    if symbol.kind == SymbolKind::ENUM {
                        if let Some(module) = workspace.get_module(&symbol.module_name) {
                            if let Some(elm_symbol) = module.symbols.iter().find(|s| s.name == name)
                            {
                                for variant in &elm_symbol.variants {
                                    if variant.name == name {
                                        let key = (
                                            symbol.definition_uri.to_string(),
                                            variant.range.start.line,
                                            variant.range.start.character,
                                            variant.range.end.line,
                                            variant.range.end.character,
                                        );
                                        if !seen_ranges.contains(&key) {
                                            seen_ranges.insert(key);
                                            changes
                                                .entry(symbol.definition_uri.clone())
                                                .or_default()
                                                .push(TextEdit {
                                                    range: variant.range,
                                                    new_text: new_name.to_string(),
                                                });
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // Use module-aware references to only rename in files that import this symbol
                    let refs = workspace.find_module_aware_references(
                        name,
                        &symbol.module_name,
                        &symbol.definition_uri,
                        None,
                    );
                    for r in refs {
                        // Skip Evergreen files - they are migration snapshots
                        if r.uri.path().contains("/Evergreen/") {
                            continue;
                        }
                        // Filter references by kind based on what we're renaming
                        // For functions, exclude field accesses (a.name is not a function ref)
                        if symbol.kind == SymbolKind::FUNCTION {
                            if let Some(ref_kind) = &r.kind {
                                if matches!(ref_kind, crate::binder::BoundSymbolKind::FieldType) {
                                    continue;
                                }
                            }
                        }
                        // Skip if we already have an edit for this exact range
                        let key = (
                            r.uri.to_string(),
                            r.range.start.line,
                            r.range.start.character,
                            r.range.end.line,
                            r.range.end.character,
                        );
                        if seen_ranges.contains(&key) {
                            continue;
                        }
                        seen_ranges.insert(key);
                        changes.entry(r.uri).or_default().push(TextEdit {
                            range: r.range,
                            new_text: new_name.to_string(),
                        });
                    }
                }
            }
        }

        // Fallback to local rename if no workspace refs
        if changes.is_empty() {
            if let Some(doc) = self.documents.get(uri) {
                if let Some(symbol) = doc.symbols.iter().find(|s| s.name == name) {
                    // Use definition_range (just the name) instead of range (full body)
                    let def_range = symbol.definition_range.unwrap_or(symbol.range);
                    let mut edits = vec![TextEdit {
                        range: def_range,
                        new_text: new_name.to_string(),
                    }];
                    for range in &symbol.references {
                        edits.push(TextEdit {
                            range: *range,
                            new_text: new_name.to_string(),
                        });
                    }
                    changes.insert(uri.clone(), edits);
                }
            }
        }

        if !changes.is_empty() {
            tracing::info!("Rename affects {} files", changes.len());
            return Ok(Some(WorkspaceEdit {
                changes: Some(changes),
                ..Default::default()
            }));
        }

        Ok(None)
    }

    /// Rename a variant using its definition range directly
    /// Variants are not indexed as top-level symbols, so we need this specialized function
    /// Rename the variant `variant_name` of the custom type `type_name`
    /// declared in `uri`. A use of a variant of that name that another module
    /// declares stays as it is: in a file that does not import the declaring
    /// module, or imports it without exposing the variant, the bare name is
    /// another variant.
    fn rename_variant_by_range(
        &self,
        uri: &Url,
        type_name: &str,
        variant_name: &str,
        variant_definition_range: Range,
        new_name: &str,
    ) -> Result<Option<WorkspaceEdit>> {
        tracing::info!(
            "Renaming variant {} to {} (range: {:?})",
            variant_name,
            new_name,
            variant_definition_range
        );
        let mut changes: std::collections::HashMap<Url, Vec<TextEdit>> =
            std::collections::HashMap::new();

        // Track ranges we've already added to avoid duplicates
        let mut seen_ranges: std::collections::HashSet<(String, u32, u32, u32, u32)> =
            std::collections::HashSet::new();

        // Add the definition edit using the provided range
        let def_key = (
            uri.to_string(),
            variant_definition_range.start.line,
            variant_definition_range.start.character,
            variant_definition_range.end.line,
            variant_definition_range.end.character,
        );
        seen_ranges.insert(def_key);
        changes.entry(uri.clone()).or_default().push(TextEdit {
            range: variant_definition_range,
            new_text: new_name.to_string(),
        });

        // Get all references from workspace
        if let Ok(ws) = self.workspace.read() {
            if let Some(workspace) = ws.as_ref() {
                let refs = match workspace.declared_module_name(uri) {
                    Some(module_name) => workspace.find_module_aware_references(
                        variant_name,
                        module_name,
                        uri,
                        Some(type_name),
                    ),
                    // A file the index does not hold has no module to tell its uses by
                    None => workspace.find_references(variant_name, None),
                };
                for r in refs {
                    // Skip Evergreen files
                    if r.uri.path().contains("/Evergreen/") {
                        continue;
                    }
                    // Skip if we already have an edit for this exact range
                    let key = (
                        r.uri.to_string(),
                        r.range.start.line,
                        r.range.start.character,
                        r.range.end.line,
                        r.range.end.character,
                    );
                    if seen_ranges.contains(&key) {
                        continue;
                    }
                    seen_ranges.insert(key);
                    changes.entry(r.uri).or_default().push(TextEdit {
                        range: r.range,
                        new_text: new_name.to_string(),
                    });
                }
            }
        }

        if !changes.is_empty() {
            tracing::info!("Variant rename affects {} files", changes.len());
            return Ok(Some(WorkspaceEdit {
                changes: Some(changes),
                ..Default::default()
            }));
        }

        Ok(None)
    }

    /// Find a node at a specific point in the tree
    fn find_node_at_point(
        node: tree_sitter::Node,
        point: tree_sitter::Point,
    ) -> Option<tree_sitter::Node> {
        if !Self::point_in_range(point, node.start_position(), node.end_position()) {
            return None;
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if let Some(found) = Self::find_node_at_point(child, point) {
                return Some(found);
            }
        }

        Some(node)
    }

    fn point_in_range(
        point: tree_sitter::Point,
        start: tree_sitter::Point,
        end: tree_sitter::Point,
    ) -> bool {
        if point.row < start.row || point.row > end.row {
            return false;
        }
        if point.row == start.row && point.column < start.column {
            return false;
        }
        if point.row == end.row && point.column > end.column {
            return false;
        }
        true
    }

    /// Check if parent node contains child node
    fn node_contains(parent: tree_sitter::Node, child: tree_sitter::Node) -> bool {
        let ps = parent.start_position();
        let pe = parent.end_position();
        let cs = child.start_position();
        let ce = child.end_position();

        (cs.row > ps.row || (cs.row == ps.row && cs.column >= ps.column))
            && (ce.row < pe.row || (ce.row == pe.row && ce.column <= pe.column))
    }

    /// Find a node by its ID
    fn find_node_by_id(node: tree_sitter::Node, target_id: usize) -> Option<tree_sitter::Node> {
        if node.id() == target_id {
            return Some(node);
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if let Some(found) = Self::find_node_by_id(child, target_id) {
                return Some(found);
            }
        }

        None
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for ElmLanguageServer {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        tracing::info!("initialize: received request");

        // Initialize workspace if we have a root
        if let Some(root_uri) = params.root_uri {
            if let Ok(path) = root_uri.to_file_path() {
                tracing::info!("Initializing workspace at {:?}", path);

                // Set diagnostics provider workspace root
                if let Ok(mut diag) = self.diagnostics_provider.write() {
                    diag.set_workspace_root(&path.to_string_lossy());
                }
                if let Ok(mut root) = self.root.write() {
                    *root = Some(path.clone());
                }

                let mut workspace = Workspace::new(path);
                if let Err(e) = workspace.initialize() {
                    tracing::error!("Failed to initialize workspace: {}", e);
                } else {
                    let module_count = workspace.modules.len();
                    let symbol_count: usize = workspace.symbols.values().map(|v| v.len()).sum();
                    tracing::info!(
                        "Workspace initialized: {} modules, {} symbols",
                        module_count,
                        symbol_count
                    );

                    if let Ok(mut ws) = self.workspace.write() {
                        *ws = Some(workspace);
                    }
                }
            }
        }

        Ok(InitializeResult {
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Kind(
                    TextDocumentSyncKind::FULL,
                )),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                definition_provider: Some(OneOf::Left(true)),
                references_provider: Some(OneOf::Left(true)),
                document_symbol_provider: Some(OneOf::Left(true)),
                workspace_symbol_provider: Some(OneOf::Left(true)),
                completion_provider: Some(CompletionOptions {
                    trigger_characters: Some(vec![".".to_string()]),
                    ..Default::default()
                }),
                rename_provider: Some(OneOf::Right(RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: Default::default(),
                })),
                code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
                document_formatting_provider: Some(OneOf::Left(true)),
                execute_command_provider: Some(ExecuteCommandOptions {
                    commands: vec![
                        CMD_MOVE_FUNCTION.to_string(),
                        CMD_GET_DIAGNOSTICS.to_string(),
                        CMD_PREPARE_REMOVE_VARIANT.to_string(),
                        CMD_REMOVE_VARIANT.to_string(),
                        CMD_RENAME_FILE.to_string(),
                        CMD_MOVE_FILE.to_string(),
                        CMD_GENERATE_ERD.to_string(),
                        CMD_PREPARE_REMOVE_FIELD.to_string(),
                        CMD_FIELD_RECORDS_LEFT_BEHIND.to_string(),
                        CMD_REMOVE_FIELD.to_string(),
                        CMD_PREPARE_ADD_VARIANT.to_string(),
                        CMD_ADD_VARIANT.to_string(),
                        CMD_SYNC_WITH_DISK.to_string(),
                        CMD_UNREAD_RANGES.to_string(),
                        CMD_USED_IMPORTS.to_string(),
                    ],
                    ..Default::default()
                }),
                ..Default::default()
            },
            server_info: Some(ServerInfo {
                name: "elm-lsp-rust".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        tracing::info!("initialized: received notification");

        // Log workspace status - get message first, then await
        let message = {
            if let Ok(ws) = self.workspace.read() {
                if let Some(workspace) = ws.as_ref() {
                    format!(
                        "Elm LSP (Rust) initialized: {} modules indexed",
                        workspace.modules.len()
                    )
                } else {
                    "Elm LSP (Rust) initialized (no workspace)".to_string()
                }
            } else {
                "Elm LSP (Rust) initialized".to_string()
            }
        };

        self.client.log_message(MessageType::INFO, message).await;
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        tracing::info!("did_open: uri={}", params.text_document.uri);
        let uri = params.text_document.uri;
        let text = params.text_document.text;
        let version = params.text_document.version;
        self.on_change(uri, text, version);
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri;
        let version = params.text_document.version;
        if let Some(change) = params.content_changes.into_iter().next() {
            self.on_change(uri, change.text, version);
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        self.documents.remove(&params.text_document.uri);
    }

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        tracing::info!("did_change_watched_files: {} changes", params.changes.len());
        for change in params.changes {
            let uri = change.uri;
            match change.typ {
                FileChangeType::CREATED | FileChangeType::CHANGED => {
                    tracing::info!("File changed/created: {}", uri);
                    // Re-read and reindex the file
                    if let Ok(path) = uri.to_file_path() {
                        if let Ok(content) = std::fs::read_to_string(&path) {
                            // Update the document in the workspace
                            if let Ok(mut ws) = self.workspace.write() {
                                if let Some(workspace) = ws.as_mut() {
                                    workspace.update_file(&uri, &content);
                                }
                            }
                        }
                    }
                }
                FileChangeType::DELETED => {
                    tracing::info!("File deleted: {}", uri);
                    self.forget_file(&uri);
                }
                _ => {}
            }
        }
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;
        self.refuse_a_waiting_file(uri)?;

        // First try local document
        if let Some(doc) = self.documents.get(uri) {
            if let Some(symbol) = doc.get_symbol_at_position(position) {
                return Ok(Some(Hover {
                    contents: HoverContents::Markup(MarkupContent {
                        kind: MarkupKind::Markdown,
                        value: format!(
                            "```elm\n{}\n```\n\n{}",
                            symbol.signature.as_deref().unwrap_or(&symbol.name),
                            symbol.documentation.as_deref().unwrap_or("")
                        ),
                    }),
                    range: Some(symbol.range),
                }));
            }
        }

        // Try workspace lookup
        if let Some(word) = self.get_word_at_position(uri, position) {
            if let Ok(ws) = self.workspace.read() {
                if let Some(workspace) = ws.as_ref() {
                    if let Some(symbol) = workspace.find_definition(&word) {
                        return Ok(Some(Hover {
                            contents: HoverContents::Markup(MarkupContent {
                                kind: MarkupKind::Markdown,
                                value: format!(
                                    "```elm\n{}\n```\n\n*Defined in {}*",
                                    symbol.signature.as_deref().unwrap_or(&symbol.name),
                                    symbol.module_name
                                ),
                            }),
                            range: None,
                        }));
                    }
                }
            }
        }

        Ok(None)
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;
        self.refuse_a_waiting_file(uri)?;

        // Get document content for type-aware lookups
        let content = if let Some(doc) = self.documents.get(uri) {
            doc.text.clone()
        } else {
            String::new()
        };

        // First, check if we're on a field access expression (record.field)
        // This needs special handling to go to the field definition in the type alias
        if let Ok(ws) = self.workspace.read() {
            if let Some(workspace) = ws.as_ref() {
                if let Some(tree) = workspace.type_checker.get_tree(uri.as_str()) {
                    let point = tree_sitter::Point::new(
                        position.line as usize,
                        position.character as usize,
                    );
                    if let Some(node) = Self::find_node_at_point(tree.root_node(), point) {
                        // Check if this is a field in a field_access_expr
                        if let Some(parent) = node.parent() {
                            if parent.kind() == "field_access_expr"
                                && node.kind() == "lower_case_identifier"
                            {
                                // This is the field part of record.field
                                // Check if we're clicking on the field (after the dot), not the record
                                if let Some(target) = parent.child_by_field_name("target") {
                                    // If node is NOT inside target, we're clicking on the field
                                    if !Self::node_contains(target, node) {
                                        tracing::info!("Field access detected, using type checker");
                                        if let Some(field_def) = workspace
                                            .type_checker
                                            .find_field_definition(uri.as_str(), node, &content)
                                        {
                                            // Convert field definition URI to Url
                                            if let Ok(def_uri) = Url::parse(&field_def.uri) {
                                                // Find the actual range of the field in the type alias
                                                if let Some(def_tree) =
                                                    workspace.type_checker.get_tree(&field_def.uri)
                                                {
                                                    if workspace
                                                        .type_checker
                                                        .get_source(&field_def.uri)
                                                        .is_some()
                                                    {
                                                        if let Some(field_node) =
                                                            Self::find_node_by_id(
                                                                def_tree.root_node(),
                                                                field_def.node_id,
                                                            )
                                                        {
                                                            let range = Range {
                                                                start: Position::new(
                                                                    field_node.start_position().row
                                                                        as u32,
                                                                    field_node
                                                                        .start_position()
                                                                        .column
                                                                        as u32,
                                                                ),
                                                                end: Position::new(
                                                                    field_node.end_position().row
                                                                        as u32,
                                                                    field_node.end_position().column
                                                                        as u32,
                                                                ),
                                                            };
                                                            tracing::info!("Found field definition in {} at {:?}", field_def.uri, range);
                                                            return Ok(Some(
                                                                GotoDefinitionResponse::Scalar(
                                                                    Location {
                                                                        uri: def_uri,
                                                                        range,
                                                                    },
                                                                ),
                                                            ));
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Try local document symbols (top-level declarations)
        if let Some(doc) = self.documents.get(uri) {
            if let Some(symbol) = doc.get_symbol_at_position(position) {
                return Ok(Some(GotoDefinitionResponse::Scalar(Location {
                    uri: uri.clone(),
                    range: symbol.definition_range.unwrap_or(symbol.range),
                })));
            }
        }

        // Try workspace lookup for cross-file definition
        // Use simple word extraction (no dots) to avoid the pageConfig.width -> width issue
        if let Some(doc) = self.documents.get(uri) {
            if let Some(line) = doc.get_line(position.line) {
                if let Some(word) =
                    self.extract_simple_word_from_line(line, position.character as usize)
                {
                    tracing::info!("Looking up definition for: {}", word);
                    if let Ok(ws) = self.workspace.read() {
                        if let Some(workspace) = ws.as_ref() {
                            let qualifier = Self::qualifier_in(workspace, uri, position);
                            if let Some(symbol) =
                                workspace.find_definition_from(uri, qualifier.as_deref(), &word)
                            {
                                tracing::info!("Found definition in {}", symbol.module_name);
                                return Ok(Some(GotoDefinitionResponse::Scalar(Location {
                                    uri: symbol.definition_uri.clone(),
                                    range: symbol.definition_range,
                                })));
                            }
                        }
                    }
                }
            }
        }

        Ok(None)
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        let uri = &params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;
        self.refuse_a_waiting_file(uri)?;

        // Get file content for type-aware field finding
        let content = if let Some(doc) = self.documents.get(uri) {
            doc.text.clone()
        } else {
            String::new()
        };

        // Try to classify the symbol at position for type-aware finding
        let symbol = if let Ok(ws) = self.workspace.read() {
            if let Some(workspace) = ws.as_ref() {
                workspace.classify_definition_at_position(uri, position)
            } else {
                None
            }
        } else {
            None
        };

        // Use type-aware reference finding if we can classify the symbol
        if let Some(ref sym) = symbol {
            tracing::info!("Finding references for {:?} {}", sym.kind, sym.name);

            let refs = if let Ok(ws) = self.workspace.read() {
                if let Some(workspace) = ws.as_ref() {
                    match sym.kind {
                        crate::binder::BoundSymbolKind::Function => {
                            workspace.find_function_references_typed(sym)
                        }
                        crate::binder::BoundSymbolKind::Type
                        | crate::binder::BoundSymbolKind::TypeAlias => {
                            workspace.find_type_references_typed(sym)
                        }
                        crate::binder::BoundSymbolKind::UnionConstructor => {
                            workspace.find_constructor_references_typed(sym)
                        }
                        crate::binder::BoundSymbolKind::FieldType => {
                            workspace.find_field_references_typed(sym, &content)
                        }
                        crate::binder::BoundSymbolKind::Port => {
                            workspace.find_port_references_typed(sym)
                        }
                        // Local variables: scope the search to their containing block
                        crate::binder::BoundSymbolKind::FunctionParameter
                        | crate::binder::BoundSymbolKind::CasePattern
                        | crate::binder::BoundSymbolKind::AnonymousFunctionParameter => {
                            workspace.find_local_references(sym, &content)
                        }
                        _ => workspace.find_references(&sym.name, sym.module_name.as_deref()),
                    }
                } else {
                    vec![]
                }
            } else {
                vec![]
            };

            if !refs.is_empty() {
                let locations: Vec<Location> = refs
                    .into_iter()
                    .map(|r| Location {
                        uri: r.uri,
                        range: r.range,
                    })
                    .collect();
                tracing::info!("Found {} references", locations.len());
                return Ok(Some(locations));
            }
        }

        // Fallback to text-based finding
        let symbol_name = if let Some(doc) = self.documents.get(uri) {
            doc.get_symbol_at_position(position).map(|s| s.name.clone())
        } else {
            None
        };

        let symbol_name = symbol_name.or_else(|| self.get_word_at_position(uri, position));

        if let Some(name) = symbol_name {
            tracing::info!("Finding references for (fallback): {}", name);

            // Get cross-file references from workspace
            if let Ok(ws) = self.workspace.read() {
                if let Some(workspace) = ws.as_ref() {
                    // The uses of the definition that the name means here, where the file tells
                    // it. The word may hold its qualifier, which the tree gives apart.
                    let qualifier = Self::qualifier_in(workspace, uri, position);
                    let bare = name.rsplit('.').next().unwrap_or(&name);
                    let refs = match workspace.resolve_definition(uri, qualifier.as_deref(), bare) {
                        Some(definition) => workspace.find_module_aware_references(
                            &name,
                            &definition.module_name,
                            &definition.definition_uri,
                            None,
                        ),
                        None => workspace.find_references(&name, None),
                    };
                    if !refs.is_empty() {
                        let locations: Vec<Location> = refs
                            .into_iter()
                            .map(|r| Location {
                                uri: r.uri,
                                range: r.range,
                            })
                            .collect();
                        tracing::info!("Found {} references", locations.len());
                        return Ok(Some(locations));
                    }
                }
            }

            // Fallback to local references
            if let Some(doc) = self.documents.get(uri) {
                if let Some(symbol) = doc.symbols.iter().find(|s| s.name == name) {
                    let mut locations: Vec<Location> = vec![Location {
                        uri: uri.clone(),
                        range: symbol.range,
                    }];
                    for range in &symbol.references {
                        locations.push(Location {
                            uri: uri.clone(),
                            range: *range,
                        });
                    }
                    return Ok(Some(locations));
                }
            }
        }

        Ok(None)
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let uri = &params.text_document.uri;
        self.refuse_a_waiting_file(uri)?;

        if let Some(doc) = self.documents.get(uri) {
            let symbols: Vec<SymbolInformation> = doc
                .symbols
                .iter()
                .map(|s| {
                    #[allow(deprecated)]
                    SymbolInformation {
                        name: s.name.clone(),
                        kind: s.kind,
                        tags: None,
                        deprecated: None,
                        location: Location {
                            uri: uri.clone(),
                            range: s.range,
                        },
                        container_name: None,
                    }
                })
                .collect();
            return Ok(Some(DocumentSymbolResponse::Flat(symbols)));
        }

        Ok(None)
    }

    async fn symbol(
        &self,
        params: WorkspaceSymbolParams,
    ) -> Result<Option<Vec<SymbolInformation>>> {
        let query = params.query.to_lowercase();
        let mut results = Vec::new();

        if let Ok(ws) = self.workspace.read() {
            if let Some(workspace) = ws.as_ref() {
                for (name, symbols) in &workspace.symbols {
                    if name.to_lowercase().contains(&query) {
                        for sym in symbols {
                            #[allow(deprecated)]
                            results.push(SymbolInformation {
                                name: format!("{}.{}", sym.module_name, sym.name),
                                kind: sym.kind,
                                tags: None,
                                deprecated: None,
                                location: Location {
                                    uri: sym.definition_uri.clone(),
                                    range: sym.definition_range,
                                },
                                container_name: Some(sym.module_name.clone()),
                            });
                        }
                    }
                }
            }
        }

        if results.is_empty() {
            Ok(None)
        } else {
            Ok(Some(results))
        }
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        use std::collections::HashSet;

        let uri = &params.text_document_position.text_document.uri;
        let mut items = Vec::new();
        let mut seen_labels: HashSet<String> = HashSet::new();
        self.refuse_a_waiting_file(uri)?;

        // Limit to prevent timeout on large workspaces
        const MAX_COMPLETION_ITEMS: usize = 1000;

        // Local symbols (prioritized)
        if let Some(doc) = self.documents.get(uri) {
            for s in doc.symbols.iter() {
                if items.len() >= MAX_COMPLETION_ITEMS {
                    break;
                }
                seen_labels.insert(s.name.clone());
                items.push(CompletionItem {
                    label: s.name.clone(),
                    kind: Some(match s.kind {
                        SymbolKind::FUNCTION => CompletionItemKind::FUNCTION,
                        SymbolKind::CONSTANT => CompletionItemKind::CONSTANT,
                        SymbolKind::STRUCT => CompletionItemKind::STRUCT,
                        SymbolKind::ENUM => CompletionItemKind::ENUM,
                        SymbolKind::ENUM_MEMBER => CompletionItemKind::ENUM_MEMBER,
                        _ => CompletionItemKind::TEXT,
                    }),
                    detail: s.signature.clone(),
                    ..Default::default()
                });
            }
        }

        // Workspace symbols (non-blocking to avoid timeout while workspace is indexing)
        if let Ok(ws) = self.workspace.try_read() {
            if let Some(workspace) = ws.as_ref() {
                'outer: for symbols in workspace.symbols.values() {
                    for sym in symbols {
                        if items.len() >= MAX_COMPLETION_ITEMS {
                            break 'outer;
                        }
                        // Use HashSet for O(1) duplicate check instead of O(n)
                        if !seen_labels.contains(&sym.name) {
                            seen_labels.insert(sym.name.clone());
                            items.push(CompletionItem {
                                label: sym.name.clone(),
                                kind: Some(match sym.kind {
                                    SymbolKind::FUNCTION => CompletionItemKind::FUNCTION,
                                    SymbolKind::STRUCT => CompletionItemKind::STRUCT,
                                    SymbolKind::ENUM => CompletionItemKind::ENUM,
                                    _ => CompletionItemKind::TEXT,
                                }),
                                detail: sym.signature.clone(),
                                label_details: Some(CompletionItemLabelDetails {
                                    detail: Some(format!(" ({})", sym.module_name)),
                                    description: None,
                                }),
                                ..Default::default()
                            });
                        }
                    }
                }
            }
        }

        if items.is_empty() {
            Ok(None)
        } else {
            Ok(Some(CompletionResponse::Array(items)))
        }
    }

    async fn prepare_rename(
        &self,
        params: TextDocumentPositionParams,
    ) -> Result<Option<PrepareRenameResponse>> {
        let uri = &params.text_document.uri;
        let position = params.position;
        self.refuse_a_waiting_file(uri)?;

        // First check if this is a field rename
        if let Some(doc) = self.documents.get(uri) {
            if let Ok(ws) = self.workspace.read() {
                if let Some(workspace) = ws.as_ref() {
                    if let Some(field_info) =
                        workspace.get_field_at_position(uri, position, &doc.text)
                    {
                        return Ok(Some(PrepareRenameResponse::RangeWithPlaceholder {
                            range: field_info.range,
                            placeholder: field_info.name.clone(),
                        }));
                    }
                }
            }
        }

        // Check if this is a variant
        if let Some((_type_name, variant_info, _, _, _)) =
            self.get_variant_at_position(uri, position)
        {
            return Ok(Some(PrepareRenameResponse::RangeWithPlaceholder {
                range: variant_info.range,
                placeholder: variant_info.name.clone(),
            }));
        }

        // Fall back to symbol rename
        if let Some(doc) = self.documents.get(uri) {
            if let Some(symbol) = doc.get_symbol_at_position(position) {
                // Check if this is a protected Lamdera type
                if let Ok(ws) = self.workspace.read() {
                    if let Some(workspace) = ws.as_ref() {
                        if workspace.is_protected_lamdera_type(&symbol.name) {
                            return Err(tower_lsp::jsonrpc::Error::invalid_params(format!(
                                "Cannot rename '{}' - this type is required by Lamdera",
                                symbol.name
                            )));
                        }
                    }
                }
                return Ok(Some(PrepareRenameResponse::RangeWithPlaceholder {
                    range: symbol.definition_range.unwrap_or(symbol.range),
                    placeholder: symbol.name.clone(),
                }));
            }
        }

        Ok(None)
    }

    async fn rename(&self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
        let uri = &params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;
        let new_name = params.new_name;
        self.refuse_a_waiting_file(uri)?;

        // First check if this is a field rename
        if let Some(doc) = self.documents.get(uri) {
            if let Ok(ws) = self.workspace.read() {
                if let Some(workspace) = ws.as_ref() {
                    let field_result = workspace.get_field_at_position(uri, position, &doc.text);
                    if let Some(field_info) = field_result {
                        tracing::info!(
                            "Renaming field {} in type alias {:?} to {}",
                            field_info.name,
                            field_info.definition.type_alias_name,
                            new_name
                        );

                        if new_name != field_info.name
                            && workspace
                                .record_fields(&field_info.definition)
                                .contains(&new_name)
                        {
                            return Err(tower_lsp::jsonrpc::Error::invalid_params(format!(
                                "Cannot rename field {} to {}: {} has a field {} already",
                                field_info.name,
                                new_name,
                                field_info
                                    .definition
                                    .type_alias_name
                                    .as_deref()
                                    .unwrap_or("its record"),
                                new_name
                            )));
                        }

                        // Find all field references using type inference
                        let refs = workspace
                            .find_field_references(&field_info.name, &field_info.definition);

                        // A record pattern binds a variable of the field's name, which
                        // could clash with a name that is taken where it binds it
                        let clashes = workspace.record_patterns_taking(&refs, &new_name);
                        if !clashes.is_empty() {
                            return Err(tower_lsp::jsonrpc::Error::invalid_params(format!(
                                "Cannot rename field {} to {}: these record patterns would bind \
                                 a variable {}, a name that is taken where they bind it: {}. \
                                 Rename that name first, or take the record apart otherwise there",
                                field_info.name,
                                new_name,
                                new_name,
                                clashes.join(", ")
                            )));
                        }

                        let mut changes: std::collections::HashMap<Url, Vec<TextEdit>> =
                            std::collections::HashMap::new();

                        // The references hold the uses of the variable that a record pattern
                        // binds as well
                        for r in refs {
                            changes.entry(r.uri).or_default().push(TextEdit {
                                range: r.range,
                                new_text: new_name.clone(),
                            });
                        }

                        if !changes.is_empty() {
                            tracing::info!(
                                "Field rename affects {} files, {} edits",
                                changes.len(),
                                changes.values().map(|v| v.len()).sum::<usize>()
                            );
                            return Ok(Some(WorkspaceEdit {
                                changes: Some(changes),
                                ..Default::default()
                            }));
                        }
                    }
                }
            }
        }
        // Check if this is a variant rename
        if let Some((type_name, variant_info, _, _, _)) =
            self.get_variant_at_position(uri, position)
        {
            // Validate that variant name starts with uppercase
            if !new_name
                .chars()
                .next()
                .map(|c| c.is_uppercase())
                .unwrap_or(false)
            {
                return Err(tower_lsp::jsonrpc::Error::invalid_params(
                    "Variant names must start with an uppercase letter",
                ));
            }
            tracing::info!("Renaming variant {} to {}", variant_info.name, new_name);
            return self.rename_variant_by_range(
                uri,
                &type_name,
                &variant_info.name,
                variant_info.range,
                &new_name,
            );
        }

        // Fall back to symbol rename
        let symbol_name = if let Some(doc) = self.documents.get(uri) {
            doc.get_symbol_at_position(position).map(|s| s.name.clone())
        } else {
            None
        };

        let symbol_name = symbol_name.or_else(|| self.get_word_at_position(uri, position));

        if let Some(name) = symbol_name {
            // Check if this is a protected Lamdera type
            if let Ok(ws) = self.workspace.read() {
                if let Some(workspace) = ws.as_ref() {
                    if workspace.is_protected_lamdera_type(&name) {
                        tracing::info!("Blocked rename of protected Lamdera type: {}", name);
                        return Ok(None);
                    }
                }
            }

            return self.rename_symbol_by_name(uri, &name, &new_name);
        }

        Ok(None)
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        let uri = &params.text_document.uri;
        let range = params.range;
        let mut actions = Vec::new();
        self.refuse_a_waiting_file(uri)?;

        // Get word at start of range
        if let Some(word) = self.get_word_at_position(uri, range.start) {
            // Check if it's an undefined symbol that could be imported
            if let Ok(ws) = self.workspace.read() {
                if let Some(workspace) = ws.as_ref() {
                    let symbols = workspace.get_symbols(&word);
                    for sym in symbols {
                        // Create "Add import" action
                        let import_line =
                            format!("import {} exposing ({})\n", sym.module_name, sym.name);

                        let edit = TextEdit {
                            range: Range {
                                start: Position {
                                    line: 2,
                                    character: 0,
                                }, // After module declaration
                                end: Position {
                                    line: 2,
                                    character: 0,
                                },
                            },
                            new_text: import_line,
                        };

                        let mut changes = std::collections::HashMap::new();
                        changes.insert(uri.clone(), vec![edit]);

                        actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                            title: format!("Import {} from {}", sym.name, sym.module_name),
                            kind: Some(CodeActionKind::QUICKFIX),
                            edit: Some(WorkspaceEdit {
                                changes: Some(changes),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }));
                    }
                }
            }
        }

        // Check if cursor is on a function that could be exposed
        if let Some(doc) = self.documents.get(uri) {
            if let Some(symbol) = doc.get_symbol_at_position(range.start) {
                if symbol.kind == SymbolKind::FUNCTION {
                    actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                        title: format!("Expose {}", symbol.name),
                        kind: Some(CodeActionKind::REFACTOR),
                        ..Default::default()
                    }));
                }
            }
        }

        if actions.is_empty() {
            Ok(None)
        } else {
            Ok(Some(actions))
        }
    }

    async fn execute_command(
        &self,
        params: ExecuteCommandParams,
    ) -> Result<Option<serde_json::Value>> {
        tracing::info!("execute_command: {:?}", params.command);

        // A command that starts from a file names it first. The ones that take any
        // file are the two that give a waiting file a name of its own, the build,
        // and the two that speak of the disk and not of a module.
        let takes_any_file = matches!(
            params.command.as_str(),
            CMD_RENAME_FILE
                | CMD_MOVE_FILE
                | CMD_GET_DIAGNOSTICS
                | CMD_NOTIFY_FILE_RENAMED
                | CMD_SYNC_WITH_DISK
        );
        let named_first = params
            .arguments
            .first()
            .and_then(|first| first.as_str())
            .and_then(|text| Url::parse(text).ok());
        if let (false, Some(uri)) = (takes_any_file, named_first) {
            self.refuse_a_waiting_file(&uri)?;
        }

        match params.command.as_str() {
            CMD_MOVE_FUNCTION => {
                // Expected arguments: [source_uri, function_name, target_path]
                if params.arguments.len() != 3 {
                    return Ok(Some(serde_json::json!({
                        "error": "Expected 3 arguments: source_uri, function_name, target_path"
                    })));
                }

                let source_uri: String = serde_json::from_value(params.arguments[0].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let function_name: String = serde_json::from_value(params.arguments[1].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let target_path: String = serde_json::from_value(params.arguments[2].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;

                tracing::info!(
                    "Moving {} from {} to {}",
                    function_name,
                    source_uri,
                    target_path
                );

                let source_uri = Url::parse(&source_uri).map_err(|e| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!("Invalid source URI: {}", e))
                })?;
                let target_path = PathBuf::from(&target_path);

                // Execute the move - extract result before any awaits
                let move_result = {
                    if let Ok(ws) = self.workspace.read() {
                        if let Some(workspace) = ws.as_ref() {
                            workspace.move_function(&source_uri, &function_name, &target_path)
                        } else {
                            Err(anyhow::anyhow!("Workspace not initialized"))
                        }
                    } else {
                        Err(anyhow::anyhow!("Could not acquire workspace lock"))
                    }
                };

                match move_result {
                    Ok(result) => {
                        // Convert to workspace edit and apply
                        let edit = WorkspaceEdit {
                            changes: Some(result.changes),
                            ..Default::default()
                        };

                        // Apply the edit
                        let _ = self.client.apply_edit(edit).await;

                        Ok(Some(serde_json::json!({
                            "success": true,
                            "sourceModule": result.source_module,
                            "targetModule": result.target_module,
                            "functionName": result.function_name,
                            "referencesUpdated": result.references_updated
                        })))
                    }
                    Err(e) => Ok(Some(serde_json::json!({
                        "error": e.to_string()
                    }))),
                }
            }
            CMD_GET_DIAGNOSTICS => {
                // Expected arguments: [file_uri]
                if params.arguments.is_empty() {
                    return Ok(Some(serde_json::json!({
                        "error": "Expected 1 argument: file_uri"
                    })));
                }

                let file_uri: String = serde_json::from_value(params.arguments[0].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;

                let uri = Url::parse(&file_uri).map_err(|e| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!("Invalid URI: {}", e))
                })?;

                tracing::info!("Getting diagnostics for {}", uri);

                let report = self
                    .diagnostics_provider
                    .read()
                    .map_err(|_| {
                        NoVerdict::Other("The diagnostics provider is unavailable".to_string())
                    })
                    .and_then(|provider| provider.get_diagnostics(&uri));
                let report = match report {
                    Ok(report) => report,
                    // No verdict from the compiler. The caller must not take that for a clean build.
                    Err(no_verdict) => {
                        return Ok(Some(serde_json::json!({
                            "error": no_verdict.to_string(),
                            "noCompiler": no_verdict == NoVerdict::NoCompiler
                        })))
                    }
                };

                // Convert diagnostics to JSON-serializable format
                let diagnostics_json: Vec<serde_json::Value> = report.diagnostics.iter().map(|d| {
                    serde_json::json!({
                        "range": {
                            "start": { "line": d.range.start.line, "character": d.range.start.character },
                            "end": { "line": d.range.end.line, "character": d.range.end.character }
                        },
                        "severity": match d.severity {
                            Some(DiagnosticSeverity::ERROR) => 1,
                            Some(DiagnosticSeverity::WARNING) => 2,
                            Some(DiagnosticSeverity::INFORMATION) => 3,
                            Some(DiagnosticSeverity::HINT) => 4,
                            _ => 1
                        },
                        "message": d.message,
                        "source": d.source
                    })
                }).collect();

                let elsewhere_json: Vec<serde_json::Value> = report
                    .elsewhere
                    .iter()
                    .map(
                        |p| serde_json::json!({ "path": p.path, "line": p.line, "title": p.title }),
                    )
                    .collect();

                Ok(Some(serde_json::json!({
                    "uri": file_uri,
                    "diagnostics": diagnostics_json,
                    "elsewhere": elsewhere_json
                })))
            }
            CMD_SYNC_WITH_DISK => {
                // No arguments. Brings the index in step with the project on
                // disk, which an agent edits with its own tools between calls.
                // The reply has "synced": true, or false with the reason in "error".
                let not_synced = |reason: String| {
                    Ok(Some(
                        serde_json::json!({ "synced": false, "error": reason }),
                    ))
                };
                let Some(root) = self.root.read().ok().and_then(|root| root.clone()) else {
                    return not_synced(
                        "The language server was started without a project directory".to_string(),
                    );
                };

                let changes = {
                    let Ok(mut ws) = self.workspace.write() else {
                        return not_synced("The index is unavailable".to_string());
                    };

                    // There is no index while elm.json cannot be read, and the one
                    // there is was built from elm.json as it read at the time
                    let current = ws
                        .as_ref()
                        .is_some_and(|workspace| !workspace.elm_json_changed());
                    if !current {
                        // A test or another file beyond the source directories, which a
                        // document was opened for, stays in the index. With no index to
                        // ask, as after an elm.json that could not be read, the list that
                        // was kept from the last one stands in.
                        let Ok(mut kept) = self.beyond_the_walk.write() else {
                            return not_synced("The index is unavailable".to_string());
                        };
                        if let Some(workspace) = ws.as_mut() {
                            *kept = workspace.files_beyond_the_walk();
                        }
                        let mut fresh = Workspace::new(root.clone());
                        if let Err(e) = fresh.initialize() {
                            // An index built from another elm.json would answer for a project that no longer is
                            *ws = None;
                            return not_synced(format!(
                                "Cannot read {}: {}.",
                                root.join("elm.json").display(),
                                e
                            ));
                        }
                        fresh.adopt(&kept);
                        kept.clear();
                        let incomplete = fresh.unreadable_files();
                        *ws = Some(fresh);
                        self.documents.clear();
                        return match incomplete {
                            Some(problem) => not_synced(problem),
                            None => Ok(Some(
                                serde_json::json!({ "synced": true, "reindexed": true }),
                            )),
                        };
                    }

                    ws.as_mut()
                        .map(|workspace| workspace.take_disk_changes())
                        .unwrap_or_default()
                };

                // Deletions first, so that a file which is gone has given up its
                // module name before the files that changed are read.
                for path in &changes.deleted {
                    if let Ok(uri) = Url::from_file_path(path) {
                        self.forget_file(&uri);
                    }
                }
                for path in &changes.changed {
                    let read = std::fs::read_to_string(path);
                    if let (Ok(uri), Ok(text)) = (Url::from_file_path(path), &read) {
                        self.on_change(uri, text.clone(), 0);
                    }
                    if let Ok(mut ws) = self.workspace.write() {
                        if let Some(workspace) = ws.as_mut() {
                            match read {
                                Ok(_) => workspace.mark_read(path),
                                Err(e) => workspace.mark_unreadable(path, e.to_string()),
                            }
                        }
                    }
                }

                // A file the index could not read is a file a refactoring would pass over
                let incomplete = self.workspace.read().ok().and_then(|ws| {
                    ws.as_ref()
                        .and_then(|workspace| workspace.unreadable_files())
                });
                match incomplete {
                    Some(problem) => not_synced(problem),
                    None => Ok(Some(serde_json::json!({
                        "synced": true,
                        "changed": changes.changed.len(),
                        "deleted": changes.deleted.len()
                    }))),
                }
            }
            CMD_PREPARE_REMOVE_VARIANT => {
                // Expected arguments: [uri, line, character]
                if params.arguments.len() != 3 {
                    return Ok(Some(serde_json::json!({
                        "error": "Expected 3 arguments: uri, line, character"
                    })));
                }

                let uri_str: String = serde_json::from_value(params.arguments[0].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let line: u32 = serde_json::from_value(params.arguments[1].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let character: u32 = serde_json::from_value(params.arguments[2].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;

                let uri = Url::parse(&uri_str).map_err(|e| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!("Invalid URI: {}", e))
                })?;

                let position = Position { line, character };

                if let Some((type_name, variant, idx, total, all_variants)) =
                    self.get_variant_at_position(&uri, position)
                {
                    // Get all usages
                    let all_usages = if let Ok(ws) = self.workspace.read() {
                        if let Some(workspace) = ws.as_ref() {
                            workspace.get_variant_usages(&uri, &variant.name, &type_name)
                        } else {
                            Vec::new()
                        }
                    } else {
                        Vec::new()
                    };

                    // Only constructor usages are truly blocking
                    let blocking_usages: Vec<_> = all_usages
                        .iter()
                        .filter(|u| u.is_blocking)
                        .cloned()
                        .collect();

                    // Pattern match usages can be auto-removed
                    let pattern_usages: Vec<_> = all_usages
                        .iter()
                        .filter(|u| !u.is_blocking)
                        .cloned()
                        .collect();

                    let blocking_count = blocking_usages.len();
                    let pattern_count = pattern_usages.len();
                    // Can always remove if more than 1 variant - constructor usages will be replaced with Debug.todo
                    let can_remove = total > 1;

                    // Other variants (excluding the one being removed)
                    let other_variants: Vec<&String> = all_variants
                        .iter()
                        .filter(|v| *v != &variant.name)
                        .collect();

                    Ok(Some(serde_json::json!({
                        "success": true,
                        "typeName": type_name,
                        "variantName": variant.name,
                        "variantIndex": idx,
                        "totalVariants": total,
                        "otherVariants": other_variants,
                        "blockingCount": blocking_count,
                        "patternCount": pattern_count,
                        "canRemove": can_remove,
                        "blockingUsages": blocking_usages,
                        "patternUsages": pattern_usages,
                        "range": {
                            "start": { "line": variant.range.start.line, "character": variant.range.start.character },
                            "end": { "line": variant.range.end.line, "character": variant.range.end.character }
                        }
                    })))
                } else {
                    Ok(Some(serde_json::json!({
                        "success": false,
                        "message": "No variant found at this position"
                    })))
                }
            }
            CMD_REMOVE_VARIANT => {
                // Expected arguments: [uri, line, character]
                if params.arguments.len() != 3 {
                    return Ok(Some(serde_json::json!({
                        "error": "Expected 3 arguments: uri, line, character"
                    })));
                }

                let uri_str: String = serde_json::from_value(params.arguments[0].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let line: u32 = serde_json::from_value(params.arguments[1].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let character: u32 = serde_json::from_value(params.arguments[2].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;

                let uri = Url::parse(&uri_str).map_err(|e| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!("Invalid URI: {}", e))
                })?;

                let position = Position { line, character };

                if let Some((type_name, variant, idx, total, all_variants)) =
                    self.get_variant_at_position(&uri, position)
                {
                    // Other variants (excluding the one being removed)
                    let other_variants: Vec<&String> = all_variants
                        .iter()
                        .filter(|v| *v != &variant.name)
                        .collect();

                    // Execute removal
                    let remove_result = {
                        if let Ok(ws) = self.workspace.read() {
                            if let Some(workspace) = ws.as_ref() {
                                workspace.remove_variant(
                                    &uri,
                                    &type_name,
                                    &variant.name,
                                    idx,
                                    total,
                                )
                            } else {
                                Err(anyhow::anyhow!("Workspace not initialized"))
                            }
                        } else {
                            Err(anyhow::anyhow!("Could not acquire workspace lock"))
                        }
                    };

                    match remove_result {
                        Ok(result) => {
                            if result.success {
                                // Return the changes for the caller to apply
                                // (instead of trying to apply via workspace/applyEdit which may not be supported)
                                let changes_json = if let Some(ref changes) = result.changes {
                                    let mut changes_map = serde_json::Map::new();
                                    for (uri, edits) in changes {
                                        let edits_json: Vec<serde_json::Value> = edits.iter().map(|edit| {
                                            serde_json::json!({
                                                "range": {
                                                    "start": { "line": edit.range.start.line, "character": edit.range.start.character },
                                                    "end": { "line": edit.range.end.line, "character": edit.range.end.character }
                                                },
                                                "newText": edit.new_text
                                            })
                                        }).collect();
                                        changes_map
                                            .insert(uri.to_string(), serde_json::json!(edits_json));
                                    }
                                    Some(serde_json::Value::Object(changes_map))
                                } else {
                                    None
                                };

                                Ok(Some(serde_json::json!({
                                    "success": true,
                                    "message": result.message,
                                    "typeName": type_name,
                                    "variantName": variant.name,
                                    "changes": changes_json
                                })))
                            } else {
                                Ok(Some(serde_json::json!({
                                    "success": false,
                                    "message": result.message,
                                    "typeName": type_name,
                                    "variantName": variant.name,
                                    "otherVariants": other_variants,
                                    "blockingUsages": result.blocking_usages
                                })))
                            }
                        }
                        Err(e) => Ok(Some(serde_json::json!({
                            "success": false,
                            "message": e.to_string()
                        }))),
                    }
                } else {
                    Ok(Some(serde_json::json!({
                        "success": false,
                        "message": "No variant found at this position"
                    })))
                }
            }
            CMD_RENAME_FILE => {
                // Expected arguments: [file_uri, new_name]
                // new_name is just the filename without path, e.g. "NewName.elm"
                if params.arguments.len() != 2 {
                    return Ok(Some(serde_json::json!({
                        "error": "Expected 2 arguments: file_uri, new_name"
                    })));
                }

                let file_uri: String = serde_json::from_value(params.arguments[0].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let new_name: String = serde_json::from_value(params.arguments[1].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;

                let uri = Url::parse(&file_uri).map_err(|e| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!("Invalid URI: {}", e))
                })?;

                tracing::info!("Renaming file {} to {}", file_uri, new_name);

                let rename_result = {
                    if let Ok(ws) = self.workspace.read() {
                        if let Some(workspace) = ws.as_ref() {
                            workspace.rename_file(&uri, &new_name)
                        } else {
                            Err(anyhow::anyhow!("Workspace not initialized"))
                        }
                    } else {
                        Err(anyhow::anyhow!("Could not acquire workspace lock"))
                    }
                };

                match rename_result {
                    Ok(result) => {
                        // Convert changes to JSON
                        let changes_json = {
                            let mut changes_map = serde_json::Map::new();
                            for (uri, edits) in &result.changes {
                                let edits_json: Vec<serde_json::Value> = edits.iter().map(|edit| {
                                    serde_json::json!({
                                        "range": {
                                            "start": { "line": edit.range.start.line, "character": edit.range.start.character },
                                            "end": { "line": edit.range.end.line, "character": edit.range.end.character }
                                        },
                                        "newText": edit.new_text
                                    })
                                }).collect();
                                changes_map.insert(uri.to_string(), serde_json::json!(edits_json));
                            }
                            serde_json::Value::Object(changes_map)
                        };

                        Ok(Some(serde_json::json!({
                            "success": true,
                            "oldModuleName": result.old_module_name,
                            "newModuleName": result.new_module_name,
                            "oldPath": result.old_path,
                            "newPath": result.new_path,
                            "filesUpdated": result.files_updated,
                            "changes": changes_json
                        })))
                    }
                    Err(e) => Ok(Some(serde_json::json!({
                        "success": false,
                        "error": e.to_string()
                    }))),
                }
            }
            CMD_MOVE_FILE => {
                // Expected arguments: [file_uri, target_path]
                // target_path is the full path where the file should be moved, e.g. "src/Utils/Helper.elm"
                if params.arguments.len() != 2 {
                    return Ok(Some(serde_json::json!({
                        "error": "Expected 2 arguments: file_uri, target_path"
                    })));
                }

                let file_uri: String = serde_json::from_value(params.arguments[0].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let target_path: String = serde_json::from_value(params.arguments[1].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;

                let uri = Url::parse(&file_uri).map_err(|e| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!("Invalid URI: {}", e))
                })?;

                tracing::info!("Moving file {} to {}", file_uri, target_path);

                let move_result = {
                    if let Ok(ws) = self.workspace.read() {
                        if let Some(workspace) = ws.as_ref() {
                            workspace.move_file(&uri, &target_path)
                        } else {
                            Err(anyhow::anyhow!("Workspace not initialized"))
                        }
                    } else {
                        Err(anyhow::anyhow!("Could not acquire workspace lock"))
                    }
                };

                match move_result {
                    Ok(result) => {
                        // Convert changes to JSON
                        let changes_json = {
                            let mut changes_map = serde_json::Map::new();
                            for (uri, edits) in &result.changes {
                                let edits_json: Vec<serde_json::Value> = edits.iter().map(|edit| {
                                    serde_json::json!({
                                        "range": {
                                            "start": { "line": edit.range.start.line, "character": edit.range.start.character },
                                            "end": { "line": edit.range.end.line, "character": edit.range.end.character }
                                        },
                                        "newText": edit.new_text
                                    })
                                }).collect();
                                changes_map.insert(uri.to_string(), serde_json::json!(edits_json));
                            }
                            serde_json::Value::Object(changes_map)
                        };

                        Ok(Some(serde_json::json!({
                            "success": true,
                            "oldModuleName": result.old_module_name,
                            "newModuleName": result.new_module_name,
                            "oldPath": result.old_path,
                            "newPath": result.new_path,
                            "filesUpdated": result.files_updated,
                            "changes": changes_json
                        })))
                    }
                    Err(e) => Ok(Some(serde_json::json!({
                        "success": false,
                        "error": e.to_string()
                    }))),
                }
            }
            CMD_RENAME_VARIANT => {
                // Expected arguments: [uri, line, character, newName]
                if params.arguments.len() != 4 {
                    return Ok(Some(serde_json::json!({
                        "success": false,
                        "error": "Expected 4 arguments: uri, line, character, newName"
                    })));
                }

                let uri_str: String = serde_json::from_value(params.arguments[0].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let line: u32 = serde_json::from_value(params.arguments[1].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let character: u32 = serde_json::from_value(params.arguments[2].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let new_name: String = serde_json::from_value(params.arguments[3].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;

                let uri = Url::parse(&uri_str).map_err(|e| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!("Invalid URI: {}", e))
                })?;

                // Validate that variant name starts with uppercase
                if !new_name
                    .chars()
                    .next()
                    .map(|c| c.is_uppercase())
                    .unwrap_or(false)
                {
                    return Ok(Some(serde_json::json!({
                        "success": false,
                        "error": "Variant names must start with an uppercase letter"
                    })));
                }

                let position = Position { line, character };

                // First, verify this is a variant
                if let Some((type_name, variant, _idx, _total, _all_variants)) =
                    self.get_variant_at_position(&uri, position)
                {
                    // This IS a variant - proceed with rename using the variant's definition range
                    let old_name = variant.name.clone();
                    let variant_range = variant.range;
                    let declared = self.workspace.read().ok().and_then(|ws| {
                        ws.as_ref()?.constructor_declared(
                            &uri.to_file_path().ok()?,
                            &new_name,
                            Some(&old_name),
                        )
                    });
                    if let Some(declared) = declared {
                        return Ok(Some(serde_json::json!({
                            "success": false,
                            "oldName": old_name,
                            "error": format!(
                                "Cannot rename the variant '{}' to '{}': the module declares {} already, and a module cannot declare two constructors of one name",
                                old_name, new_name, declared
                            )
                        })));
                    }

                    // Use rename_variant_by_range with the variant's definition range directly
                    match self.rename_variant_by_range(
                        &uri,
                        &type_name,
                        &old_name,
                        variant_range,
                        &new_name,
                    ) {
                        Ok(Some(edit)) => {
                            // Convert WorkspaceEdit to JSON
                            if let Some(changes) = edit.changes {
                                let mut changes_json = serde_json::Map::new();
                                for (uri, edits) in changes {
                                    let edits_json: Vec<serde_json::Value> = edits.iter().map(|edit| {
                                        serde_json::json!({
                                            "range": {
                                                "start": { "line": edit.range.start.line, "character": edit.range.start.character },
                                                "end": { "line": edit.range.end.line, "character": edit.range.end.character }
                                            },
                                            "newText": edit.new_text
                                        })
                                    }).collect();
                                    changes_json
                                        .insert(uri.to_string(), serde_json::json!(edits_json));
                                }
                                Ok(Some(serde_json::json!({
                                    "success": true,
                                    "oldName": old_name,
                                    "newName": new_name,
                                    "typeName": type_name,
                                    "symbolKind": "variant",
                                    "changes": serde_json::Value::Object(changes_json)
                                })))
                            } else {
                                Ok(Some(serde_json::json!({
                                    "success": true,
                                    "oldName": old_name,
                                    "newName": new_name,
                                    "typeName": type_name,
                                    "symbolKind": "variant",
                                    "message": "No changes needed"
                                })))
                            }
                        }
                        Ok(None) => Ok(Some(serde_json::json!({
                            "success": false,
                            "error": "Rename not possible for this variant"
                        }))),
                        Err(e) => Ok(Some(serde_json::json!({
                            "success": false,
                            "error": e.to_string()
                        }))),
                    }
                } else {
                    // Not a variant - detect what it actually is and return error
                    let actual_kind = if let Some(doc) = self.documents.get(&uri) {
                        self.get_symbol_kind_at_position(&uri, position, &doc.text)
                    } else {
                        "unknown"
                    };

                    Ok(Some(serde_json::json!({
                        "success": false,
                        "error": format!(
                            "Position is not on a variant. Found '{}' instead. Use elm_rename_{} for this symbol.",
                            actual_kind,
                            if actual_kind == "unknown" { "..." } else { actual_kind }
                        ),
                        "actualKind": actual_kind
                    })))
                }
            }
            CMD_RENAME_TYPE => {
                // Expected arguments: [uri, line, character, newName]
                if params.arguments.len() != 4 {
                    return Ok(Some(serde_json::json!({
                        "success": false,
                        "error": "Expected 4 arguments: uri, line, character, newName"
                    })));
                }

                let uri_str: String = serde_json::from_value(params.arguments[0].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let line: u32 = serde_json::from_value(params.arguments[1].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let character: u32 = serde_json::from_value(params.arguments[2].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let new_name: String = serde_json::from_value(params.arguments[3].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;

                let uri = Url::parse(&uri_str).map_err(|e| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!("Invalid URI: {}", e))
                })?;

                let position = Position { line, character };

                // First, verify this is a type (custom type or type alias)
                if let Some((type_name, _def_range)) = self.get_type_at_position(&uri, position) {
                    // Check for protected Lamdera types
                    if let Ok(ws) = self.workspace.read() {
                        if let Some(workspace) = ws.as_ref() {
                            if workspace.is_protected_lamdera_type(&type_name) {
                                return Ok(Some(serde_json::json!({
                                    "success": false,
                                    "error": format!("Cannot rename {} in a Lamdera project - this type is required by Lamdera", type_name)
                                })));
                            }
                        }
                    }

                    let old_name = type_name.clone();

                    // Use rename_symbol_by_name with the type name directly
                    match self.rename_symbol_by_name(&uri, &old_name, &new_name) {
                        Ok(Some(edit)) => {
                            if let Some(changes) = edit.changes {
                                let mut changes_json = serde_json::Map::new();
                                for (uri, edits) in changes {
                                    let edits_json: Vec<serde_json::Value> = edits.iter().map(|edit| {
                                        serde_json::json!({
                                            "range": {
                                                "start": { "line": edit.range.start.line, "character": edit.range.start.character },
                                                "end": { "line": edit.range.end.line, "character": edit.range.end.character }
                                            },
                                            "newText": edit.new_text
                                        })
                                    }).collect();
                                    changes_json
                                        .insert(uri.to_string(), serde_json::json!(edits_json));
                                }
                                Ok(Some(serde_json::json!({
                                    "success": true,
                                    "oldName": old_name,
                                    "newName": new_name,
                                    "symbolKind": "type",
                                    "changes": serde_json::Value::Object(changes_json)
                                })))
                            } else {
                                Ok(Some(serde_json::json!({
                                    "success": true,
                                    "oldName": old_name,
                                    "newName": new_name,
                                    "symbolKind": "type",
                                    "message": "No changes needed"
                                })))
                            }
                        }
                        Ok(None) => Ok(Some(serde_json::json!({
                            "success": false,
                            "error": "Rename not possible for this type"
                        }))),
                        Err(e) => Ok(Some(serde_json::json!({
                            "success": false,
                            "error": e.to_string()
                        }))),
                    }
                } else {
                    // Not a type - detect what it actually is and return error
                    let actual_kind = if let Some(doc) = self.documents.get(&uri) {
                        self.get_symbol_kind_at_position(&uri, position, &doc.text)
                    } else {
                        "unknown"
                    };

                    Ok(Some(serde_json::json!({
                        "success": false,
                        "error": format!(
                            "Position is not on a type. Found '{}' instead. Use elm_rename_{} for this symbol.",
                            actual_kind,
                            if actual_kind == "unknown" { "..." } else { actual_kind }
                        ),
                        "actualKind": actual_kind
                    })))
                }
            }
            CMD_RENAME_FUNCTION => {
                // Expected arguments: [uri, line, character, newName]
                if params.arguments.len() != 4 {
                    return Ok(Some(serde_json::json!({
                        "success": false,
                        "error": "Expected 4 arguments: uri, line, character, newName"
                    })));
                }

                let uri_str: String = serde_json::from_value(params.arguments[0].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let line: u32 = serde_json::from_value(params.arguments[1].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let character: u32 = serde_json::from_value(params.arguments[2].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let new_name: String = serde_json::from_value(params.arguments[3].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;

                let uri = Url::parse(&uri_str).map_err(|e| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!("Invalid URI: {}", e))
                })?;

                let position = Position { line, character };

                // First, verify this is a function
                if let Some((func_name, _def_range)) = self.get_function_at_position(&uri, position)
                {
                    let old_name = func_name.clone();

                    // Use rename_symbol_by_name with the function name directly
                    // (shadowing check is done inside rename_symbol_by_name)
                    match self.rename_symbol_by_name(&uri, &old_name, &new_name) {
                        Ok(Some(edit)) => {
                            if let Some(changes) = edit.changes {
                                let mut changes_json = serde_json::Map::new();
                                for (uri, edits) in changes {
                                    let edits_json: Vec<serde_json::Value> = edits.iter().map(|edit| {
                                        serde_json::json!({
                                            "range": {
                                                "start": { "line": edit.range.start.line, "character": edit.range.start.character },
                                                "end": { "line": edit.range.end.line, "character": edit.range.end.character }
                                            },
                                            "newText": edit.new_text
                                        })
                                    }).collect();
                                    changes_json
                                        .insert(uri.to_string(), serde_json::json!(edits_json));
                                }
                                Ok(Some(serde_json::json!({
                                    "success": true,
                                    "oldName": old_name,
                                    "newName": new_name,
                                    "symbolKind": "function",
                                    "changes": serde_json::Value::Object(changes_json)
                                })))
                            } else {
                                Ok(Some(serde_json::json!({
                                    "success": true,
                                    "oldName": old_name,
                                    "newName": new_name,
                                    "symbolKind": "function",
                                    "message": "No changes needed"
                                })))
                            }
                        }
                        Ok(None) => Ok(Some(serde_json::json!({
                            "success": false,
                            "error": "Rename not possible for this function"
                        }))),
                        Err(e) => Ok(Some(serde_json::json!({
                            "success": false,
                            "error": e.to_string()
                        }))),
                    }
                } else {
                    // Not a function - detect what it actually is and return error
                    let actual_kind = if let Some(doc) = self.documents.get(&uri) {
                        self.get_symbol_kind_at_position(&uri, position, &doc.text)
                    } else {
                        "unknown"
                    };

                    Ok(Some(serde_json::json!({
                        "success": false,
                        "error": format!(
                            "Position is not on a function. Found '{}' instead. Use elm_rename_{} for this symbol.",
                            actual_kind,
                            if actual_kind == "unknown" { "..." } else { actual_kind }
                        ),
                        "actualKind": actual_kind
                    })))
                }
            }
            CMD_NOTIFY_FILE_RENAMED => {
                // Expected arguments: [old_path, new_path]
                // Updates workspace index after file rename/move
                if params.arguments.len() != 2 {
                    return Ok(Some(serde_json::json!({
                        "success": false,
                        "error": "Expected 2 arguments: old_path, new_path"
                    })));
                }

                let old_path: String = serde_json::from_value(params.arguments[0].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let new_path: String = serde_json::from_value(params.arguments[1].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;

                tracing::info!("Notifying file renamed: {} -> {}", old_path, new_path);

                let result = {
                    if let Ok(mut ws) = self.workspace.write() {
                        if let Some(workspace) = ws.as_mut() {
                            workspace.notify_file_renamed(
                                std::path::Path::new(&old_path),
                                std::path::Path::new(&new_path),
                            )
                        } else {
                            Err(anyhow::anyhow!("Workspace not initialized"))
                        }
                    } else {
                        Err(anyhow::anyhow!("Could not acquire workspace lock"))
                    }
                };

                match result {
                    Ok(()) => Ok(Some(serde_json::json!({
                        "success": true,
                        "message": format!("Updated index: {} -> {}", old_path, new_path)
                    }))),
                    Err(e) => Ok(Some(serde_json::json!({
                        "success": false,
                        "error": e.to_string()
                    }))),
                }
            }
            CMD_GENERATE_ERD => {
                // Expected arguments: [file_uri, type_name]
                if params.arguments.len() != 2 {
                    return Ok(Some(serde_json::json!({
                        "success": false,
                        "error": "Expected 2 arguments: file_uri, type_name"
                    })));
                }

                let file_uri: String = serde_json::from_value(params.arguments[0].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let type_name: String = serde_json::from_value(params.arguments[1].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;

                let uri = Url::parse(&file_uri).map_err(|e| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!("Invalid URI: {}", e))
                })?;

                tracing::info!("Generating ERD for type {} in {}", type_name, uri);

                let erd_result = {
                    if let Ok(ws) = self.workspace.read() {
                        if let Some(workspace) = ws.as_ref() {
                            workspace.generate_erd(&type_name, &uri)
                        } else {
                            Err("Workspace not initialized".to_string())
                        }
                    } else {
                        Err("Could not acquire workspace lock".to_string())
                    }
                };

                match erd_result {
                    Ok(result) => {
                        let mermaid = result.to_mermaid();
                        Ok(Some(serde_json::json!({
                            "success": true,
                            "mermaid": mermaid,
                            "entities": result.entities.len(),
                            "relationships": result.relationships.len(),
                            "warnings": result.warnings
                        })))
                    }
                    Err(e) => Ok(Some(serde_json::json!({
                        "success": false,
                        "error": e
                    }))),
                }
            }
            CMD_FIELD_RECORDS_LEFT_BEHIND => {
                // Expected arguments: [uri, line, character], the position of
                // a field that is about to change
                if params.arguments.len() != 3 {
                    return Ok(Some(serde_json::json!({
                        "success": false,
                        "error": "Expected 3 arguments: uri, line, character"
                    })));
                }
                let uri_str: String = serde_json::from_value(params.arguments[0].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let line: u32 = serde_json::from_value(params.arguments[1].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let character: u32 = serde_json::from_value(params.arguments[2].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let uri = Url::parse(&uri_str).map_err(|e| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!("Invalid URI: {}", e))
                })?;
                let position = Position { line, character };
                let found = self.documents.get(&uri).and_then(|doc| {
                    let ws = self.workspace.read().ok()?;
                    let workspace = ws.as_ref()?;
                    let field = workspace.get_field_at_position(&uri, position, &doc.text)?;
                    Some((
                        field.definition.type_alias_name.clone(),
                        workspace.records_left_behind(&field.definition),
                    ))
                });
                Ok(Some(match found {
                    Some((alias, records)) => serde_json::json!({
                        "success": true,
                        "typeName": alias,
                        "records": records
                    }),
                    None => serde_json::json!({
                        "success": false,
                        "error": format!("No field found at line {}", line + 1)
                    }),
                }))
            }
            CMD_PREPARE_REMOVE_FIELD => {
                // Expected arguments: [uri, line, character]
                if params.arguments.len() != 3 {
                    return Ok(Some(serde_json::json!({
                        "error": "Expected 3 arguments: uri, line, character"
                    })));
                }

                let uri_str: String = serde_json::from_value(params.arguments[0].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let line: u32 = serde_json::from_value(params.arguments[1].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let character: u32 = serde_json::from_value(params.arguments[2].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;

                let uri = Url::parse(&uri_str).map_err(|e| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!("Invalid URI: {}", e))
                })?;

                let result = {
                    if let Ok(ws) = self.workspace.read() {
                        if let Some(workspace) = ws.as_ref() {
                            workspace.prepare_remove_field(&uri, line, character)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };

                if let Some((type_name, field_name, all_fields, usages)) = result {
                    let other_fields: Vec<&String> =
                        all_fields.iter().filter(|f| *f != &field_name).collect();

                    let can_remove = all_fields.len() > 1;

                    // Group usages by type
                    use crate::workspace::FieldUsageType as Use;
                    let count = |kind: Use| usages.iter().filter(|u| u.usage_type == kind).count();

                    Ok(Some(serde_json::json!({
                        "success": true,
                        "typeName": type_name,
                        "fieldName": field_name,
                        "totalFields": all_fields.len(),
                        "otherFields": other_fields,
                        "canRemove": can_remove,
                        "usages": usages,
                        "definitionCount": count(Use::Definition),
                        "fieldAccessCount": count(Use::FieldAccess),
                        "fieldAccessorCount": count(Use::FieldAccessor),
                        "recordPatternCount": count(Use::RecordPattern),
                        "patternVariableCount": count(Use::PatternVariable),
                        "recordLiteralCount": count(Use::RecordLiteral),
                        "recordUpdateCount": count(Use::RecordUpdate),
                        "constructorUseCount": count(Use::ConstructorUse),
                        "totalUsages": usages.len()
                    })))
                } else {
                    Ok(Some(serde_json::json!({
                        "success": false,
                        "error": format!("No field found at line {}", line + 1)
                    })))
                }
            }
            CMD_REMOVE_FIELD => {
                // Expected arguments: [uri, line, character]
                if params.arguments.len() != 3 {
                    return Ok(Some(serde_json::json!({
                        "error": "Expected 3 arguments: uri, line, character"
                    })));
                }

                let uri_str: String = serde_json::from_value(params.arguments[0].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let line: u32 = serde_json::from_value(params.arguments[1].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let character: u32 = serde_json::from_value(params.arguments[2].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;

                let uri = Url::parse(&uri_str).map_err(|e| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!("Invalid URI: {}", e))
                })?;

                // First get the field info
                let field_info = {
                    if let Ok(ws) = self.workspace.read() {
                        if let Some(workspace) = ws.as_ref() {
                            workspace.prepare_remove_field(&uri, line, character)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };

                // The uses that the preparation found are those that the removal edits
                if let Some((type_name, field_name, all_fields, usages)) = field_info {
                    let other_fields: Vec<&String> =
                        all_fields.iter().filter(|f| *f != &field_name).collect();

                    // Execute removal
                    let remove_result = {
                        if let Ok(ws) = self.workspace.read() {
                            if let Some(workspace) = ws.as_ref() {
                                workspace.remove_field(
                                    &type_name,
                                    &field_name,
                                    all_fields.len(),
                                    &usages,
                                )
                            } else {
                                Err(anyhow::anyhow!("Workspace not initialized"))
                            }
                        } else {
                            Err(anyhow::anyhow!("Could not acquire workspace lock"))
                        }
                    };

                    match remove_result {
                        Ok(result) => {
                            if result.success {
                                // Return the changes for the caller to apply
                                let changes_json = if let Some(ref changes) = result.changes {
                                    let mut changes_map = serde_json::Map::new();
                                    for (uri, edits) in changes {
                                        let edits_json: Vec<serde_json::Value> = edits.iter().map(|edit| {
                                            serde_json::json!({
                                                "range": {
                                                    "start": { "line": edit.range.start.line, "character": edit.range.start.character },
                                                    "end": { "line": edit.range.end.line, "character": edit.range.end.character }
                                                },
                                                "newText": edit.new_text
                                            })
                                        }).collect();
                                        changes_map
                                            .insert(uri.to_string(), serde_json::json!(edits_json));
                                    }
                                    Some(serde_json::Value::Object(changes_map))
                                } else {
                                    None
                                };

                                Ok(Some(serde_json::json!({
                                    "success": true,
                                    "typeName": type_name,
                                    "fieldName": field_name,
                                    "otherFields": other_fields,
                                    "message": result.message,
                                    "changes": changes_json
                                })))
                            } else {
                                Ok(Some(serde_json::json!({
                                    "success": false,
                                    "typeName": type_name,
                                    "fieldName": field_name,
                                    "otherFields": other_fields,
                                    "error": result.message
                                })))
                            }
                        }
                        Err(e) => Ok(Some(serde_json::json!({
                            "success": false,
                            "typeName": type_name,
                            "fieldName": field_name,
                            "otherFields": other_fields,
                            "error": e.to_string()
                        }))),
                    }
                } else {
                    Ok(Some(serde_json::json!({
                        "success": false,
                        "error": format!("No field found at line {}", line + 1)
                    })))
                }
            }
            CMD_PREPARE_ADD_VARIANT => {
                // Expected arguments: [uri, type_name, new_variant_name]
                if params.arguments.len() != 3 {
                    return Ok(Some(serde_json::json!({
                        "error": "Expected 3 arguments: uri, type_name, new_variant_name"
                    })));
                }

                let uri_str: String = serde_json::from_value(params.arguments[0].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let type_name: String = serde_json::from_value(params.arguments[1].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let new_variant_name: String = serde_json::from_value(params.arguments[2].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;

                let uri = Url::parse(&uri_str).map_err(|e| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!("Invalid URI: {}", e))
                })?;

                let result = {
                    if let Ok(ws) = self.workspace.read() {
                        if let Some(workspace) = ws.as_ref() {
                            workspace.prepare_add_variant(&uri, &type_name, &new_variant_name)
                        } else {
                            crate::workspace::PrepareAddVariantResult::error(
                                "Workspace not initialized",
                            )
                        }
                    } else {
                        crate::workspace::PrepareAddVariantResult::error(
                            "Could not acquire workspace lock",
                        )
                    }
                };

                // Convert case_expressions to JSON
                let case_expressions_json: Vec<serde_json::Value> = result
                    .case_expressions
                    .iter()
                    .map(|c| {
                        serde_json::json!({
                            "uri": c.uri,
                            "line": c.line,
                            "character": c.character,
                            "context": c.context,
                            "module_name": c.module_name,
                            "has_wildcard": c.has_wildcard,
                            "indentation": c.indentation
                        })
                    })
                    .collect();

                Ok(Some(serde_json::json!({
                    "success": result.success,
                    "message": result.message,
                    "typeName": result.type_name,
                    "variantName": result.variant_name,
                    "existingVariants": result.existing_variants,
                    "caseExpressions": case_expressions_json,
                    "casesNeedingBranch": result.cases_needing_branch
                })))
            }
            CMD_ADD_VARIANT => {
                // Expected arguments: [uri, type_name, new_variant_name, variant_args (optional), branches (optional)]
                // branches is an array of {imports: [...], code: "..."}
                if params.arguments.len() < 3 || params.arguments.len() > 5 {
                    return Ok(Some(serde_json::json!({
                        "error": "Expected 3-5 arguments: uri, type_name, new_variant_name, [variant_args], [branches]"
                    })));
                }

                let uri_str: String = serde_json::from_value(params.arguments[0].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let type_name: String = serde_json::from_value(params.arguments[1].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let new_variant_name: String = serde_json::from_value(params.arguments[2].clone())
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let variant_args: Option<String> = if params.arguments.len() > 3 {
                    serde_json::from_value(params.arguments[3].clone()).ok()
                } else {
                    None
                };
                let branches: Option<Vec<BranchConfig>> = if params.arguments.len() > 4 {
                    serde_json::from_value(params.arguments[4].clone()).ok()
                } else {
                    None
                };

                let uri = Url::parse(&uri_str).map_err(|e| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!("Invalid URI: {}", e))
                })?;

                let result = {
                    if let Ok(ws) = self.workspace.read() {
                        if let Some(workspace) = ws.as_ref() {
                            workspace.add_variant(
                                &uri,
                                &type_name,
                                &new_variant_name,
                                variant_args.as_deref(),
                                branches.as_deref(),
                            )
                        } else {
                            Err(anyhow::anyhow!("Workspace not initialized"))
                        }
                    } else {
                        Err(anyhow::anyhow!("Could not acquire workspace lock"))
                    }
                };

                match result {
                    Ok(add_result) => {
                        if add_result.success {
                            // Return the changes for the caller to apply
                            let changes_json = if let Some(ref changes) = add_result.changes {
                                let mut changes_map = serde_json::Map::new();
                                for (uri, edits) in changes {
                                    let edits_json: Vec<serde_json::Value> = edits.iter().map(|edit| {
                                        serde_json::json!({
                                            "range": {
                                                "start": { "line": edit.range.start.line, "character": edit.range.start.character },
                                                "end": { "line": edit.range.end.line, "character": edit.range.end.character }
                                            },
                                            "newText": edit.new_text
                                        })
                                    }).collect();
                                    changes_map
                                        .insert(uri.to_string(), serde_json::json!(edits_json));
                                }
                                Some(serde_json::Value::Object(changes_map))
                            } else {
                                None
                            };

                            Ok(Some(serde_json::json!({
                                "success": true,
                                "message": add_result.message,
                                "typeName": type_name,
                                "variantName": new_variant_name,
                                "changes": changes_json
                            })))
                        } else {
                            // Include prepare_info if available (for branch count mismatch errors)
                            let mut response = serde_json::json!({
                                "success": false,
                                "message": add_result.message,
                                "typeName": type_name,
                                "variantName": new_variant_name
                            });
                            if let Some(ref prep_info) = add_result.prepare_info {
                                response["prepareInfo"] = serde_json::json!({
                                    "casesNeedingBranch": prep_info.cases_needing_branch,
                                    "existingVariants": prep_info.existing_variants,
                                    "caseExpressions": prep_info.case_expressions.iter().map(|c| {
                                        serde_json::json!({
                                            "uri": c.uri,
                                            "line": c.line,
                                            "context": c.context,
                                            "moduleName": c.module_name,
                                            "hasWildcard": c.has_wildcard
                                        })
                                    }).collect::<Vec<_>>()
                                });
                            }
                            Ok(Some(response))
                        }
                    }
                    Err(e) => Ok(Some(serde_json::json!({
                        "success": false,
                        "message": e.to_string()
                    }))),
                }
            }
            CMD_USED_IMPORTS => {
                // Expected arguments: [file_uri, first_line, last_line, target_module], of an
                // open file, the last one optional. The reply has "imports", those that the
                // declarations starting on those lines rely on, each cut down to what they use
                // of it, and "own", what they use of the rest of the file. With a target module
                // it has "cycle" too: whether the file's module reaches that one through its
                // imports, so that an import of the file's module there would close a cycle,
                // and "cycle_back": whether that one reaches the file's module, so that an
                // import of it into the file would close one.
                let argument = |at: usize| params.arguments.get(at).cloned().unwrap_or_default();
                let parsed = serde_json::from_value::<String>(argument(0)).and_then(|uri| {
                    let first = serde_json::from_value::<usize>(argument(1))?;
                    let last = serde_json::from_value::<usize>(argument(2))?;
                    Ok((uri, first, last))
                });
                let (file_uri, first, last) =
                    parsed.map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?;
                let uri = Url::parse(&file_uri).map_err(|e| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!("Invalid URI: {}", e))
                })?;

                let Some(text) = self.documents.get(&uri).map(|doc| doc.text.clone()) else {
                    return Ok(Some(
                        serde_json::json!({ "error": format!("{} is not open", uri) }),
                    ));
                };
                let Some(tree) = self.parser.parse(&text) else {
                    return Ok(Some(
                        serde_json::json!({ "error": format!("Cannot parse {}", uri) }),
                    ));
                };
                let ws = self
                    .workspace
                    .read()
                    .map_err(|_| tower_lsp::jsonrpc::Error::internal_error())?;
                let Some(workspace) = ws.as_ref() else {
                    return Ok(Some(serde_json::json!({ "error": "No workspace is open" })));
                };
                let mut reply = serde_json::json!(workspace.used_names(&tree, &text, first..=last));
                let target = serde_json::from_value::<String>(argument(3)).ok();
                if let Some((target, module)) =
                    target.zip(crate::module_header::module_name(&tree, &text))
                {
                    reply["cycle"] = serde_json::json!(workspace.imports_reach(&module, &target));
                    reply["cycle_back"] =
                        serde_json::json!(workspace.imports_reach(&target, &module));
                }
                Ok(Some(reply))
            }
            CMD_UNREAD_RANGES => {
                // Expected arguments: [file_uri], of an open file. The reply has
                // "ranges", the stretches of it that the parser could not read.
                let file_uri: String = params
                    .arguments
                    .first()
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|e| tower_lsp::jsonrpc::Error::invalid_params(e.to_string()))?
                    .unwrap_or_default();
                let uri = Url::parse(&file_uri).map_err(|e| {
                    tower_lsp::jsonrpc::Error::invalid_params(format!("Invalid URI: {}", e))
                })?;

                let tree = self
                    .documents
                    .get(&uri)
                    .and_then(|doc| self.parser.parse(&doc.text));
                Ok(Some(match tree {
                    Some(tree) => {
                        serde_json::json!({ "ranges": self.parser.unread_ranges(&tree) })
                    }
                    None => serde_json::json!({ "error": format!("{} is not open", uri) }),
                }))
            }
            _ => Ok(Some(serde_json::json!({
                "error": format!("Unknown command: {}", params.command)
            }))),
        }
    }

    async fn formatting(&self, params: DocumentFormattingParams) -> Result<Option<Vec<TextEdit>>> {
        let uri = &params.text_document.uri;
        tracing::info!("formatting: uri={}", uri);

        // Get the file path
        let file_path = match uri.to_file_path() {
            Ok(path) => path,
            Err(_) => {
                tracing::error!("Could not convert URI to file path: {}", uri);
                return Ok(None);
            }
        };

        // Run elm-format on the file
        let output = match std::process::Command::new("elm-format")
            .args(["--stdin", "--elm-version=0.19"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
        {
            Ok(mut child) => {
                // Get current content from our document cache or read from file
                let content = if let Some(doc) = self.documents.get(uri) {
                    doc.text.clone()
                } else {
                    match std::fs::read_to_string(&file_path) {
                        Ok(c) => c,
                        Err(e) => {
                            tracing::error!("Could not read file: {}", e);
                            return Ok(None);
                        }
                    }
                };

                // Write content to stdin
                if let Some(mut stdin) = child.stdin.take() {
                    use std::io::Write;
                    if let Err(e) = stdin.write_all(content.as_bytes()) {
                        tracing::error!("Could not write to elm-format stdin: {}", e);
                        return Ok(None);
                    }
                }

                match child.wait_with_output() {
                    Ok(out) => out,
                    Err(e) => {
                        tracing::error!("elm-format failed: {}", e);
                        return Ok(None);
                    }
                }
            }
            Err(e) => {
                tracing::error!("Could not spawn elm-format: {}", e);
                return Ok(None);
            }
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::warn!("elm-format exited with error: {}", stderr);
            return Ok(None);
        }

        let formatted = match String::from_utf8(output.stdout) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("elm-format output was not valid UTF-8: {}", e);
                return Ok(None);
            }
        };

        // Get current content to compute line count
        let current_content = if let Some(doc) = self.documents.get(uri) {
            doc.text.clone()
        } else {
            match std::fs::read_to_string(&file_path) {
                Ok(c) => c,
                Err(_) => return Ok(None),
            }
        };

        // If content is the same, no edits needed
        if formatted == current_content {
            return Ok(Some(vec![]));
        }

        // Return a single edit replacing the entire document
        let line_count = current_content.lines().count() as u32;
        let last_line_len = current_content.lines().last().map(|l| l.len()).unwrap_or(0) as u32;

        Ok(Some(vec![TextEdit {
            range: Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: line_count,
                    character: last_line_len,
                },
            },
            new_text: formatted,
        }]))
    }
}
