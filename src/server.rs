use dashmap::DashMap;
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use tokio::sync::Mutex;
use tower_lsp::jsonrpc::{Error, Result};
use tower_lsp::lsp_types::*;
use tower_lsp::LanguageServer;

use crate::diagnostics::{get_diagnostics, CompileReport, NoVerdict};
use crate::document::{Document, ElmSymbol};
use crate::parallel::in_parallel;
use crate::parser::ElmParser;
use crate::workspace::{
    unreadable_elm_json, FieldUsageType, Namespace, PrepareAddVariantResult, Target, Workspace,
    FILES_PER_GROUP,
};

/// The argument of a command at this place. One that is missing reads as null.
fn argument<T: serde::de::DeserializeOwned>(params: &ExecuteCommandParams, at: usize) -> Result<T> {
    let value = params.arguments.get(at).cloned().unwrap_or_default();
    serde_json::from_value(value).map_err(|e| Error::invalid_params(e.to_string()))
}

/// The line and the character that follow the file in the arguments of a command
fn position_of(params: &ExecuteCommandParams) -> Result<Position> {
    Ok(Position::new(argument(params, 1)?, argument(params, 2)?))
}

/// The namespaces in which a declaration has its name. A record alias takes
/// along its constructor, which is the alias itself. A variant called like
/// its type is not, and keeps its name.
fn namespaces_of(
    workspace: &Workspace,
    module: &str,
    name: &str,
    namespace: Namespace,
) -> Vec<Namespace> {
    if namespace != Namespace::Value && workspace.is_record_alias(module, name) {
        vec![Namespace::Type, Namespace::Constructor]
    } else {
        vec![namespace]
    }
}

/// The variants of the type but the one at `index`
fn other_variants(symbol: &ElmSymbol, index: usize) -> Vec<&str> {
    let mut names: Vec<&str> = symbol.variants.iter().map(|v| v.name.as_str()).collect();
    names.remove(index);
    names
}

// Custom commands
const CMD_PLAN_MOVE_FUNCTION: &str = "elm.planMoveFunction";
const CMD_GET_DIAGNOSTICS: &str = "elm.getDiagnostics";
const CMD_PREPARE_REMOVE_VARIANT: &str = "elm.prepareRemoveVariant";
const CMD_REMOVE_VARIANT: &str = "elm.removeVariant";
const CMD_RENAME_FILE: &str = "elm.renameFile";
const CMD_MOVE_FILE: &str = "elm.moveFile";
const CMD_RENAME: &str = "elm.rename";
const CMD_RENAME_VARIANT: &str = "elm.renameVariant";
const CMD_RENAME_TYPE: &str = "elm.renameType";
const CMD_RENAME_FUNCTION: &str = "elm.renameFunction";
const CMD_NOTIFY_FILE_RENAMED: &str = "elm.notifyFileRenamed";
const CMD_GENERATE_ERD: &str = "elm.generateErd";
const CMD_PREPARE_REMOVE_FIELD: &str = "elm.prepareRemoveField";
const CMD_REMOVE_FIELD: &str = "elm.removeField";
const CMD_PREPARE_ADD_VARIANT: &str = "elm.prepareAddVariant";
const CMD_ADD_VARIANT: &str = "elm.addVariant";
const CMD_SYNC_WITH_DISK: &str = "elm.syncWithDisk";
const CMD_UNREAD_RANGES: &str = "elm.unreadRanges";
const CMD_LOCATE: &str = "elm.locate";
const CMD_LEFTOVERS: &str = "elm.leftovers";
const CMD_FILES_CHANGED: &str = "elm.filesChanged";
const CMD_CHANGED_ON_DISK: &str = "elm.changedOnDisk";
const CMD_KEPT_TYPES_CHANGED: &str = "elm.keptTypesChanged";

/// A file whose new text the client sends with `elm.filesChanged`
#[derive(serde::Deserialize)]
struct ChangedFile {
    uri: Url,
    text: String,
}

enum IngestItem {
    Disk(PathBuf),
    Memory(ChangedFile),
}

#[derive(Default)]
pub struct ElmLanguageServer {
    documents: DashMap<Url, Document>,
    parser: ElmParser,
    /// The project directory the client named when it connected
    root: RwLock<Option<PathBuf>>,
    /// The index of that project. `None` while its elm.json cannot be read.
    workspace: RwLock<Option<Workspace>>,
    /// The files beyond the source directories that the last index held,
    /// kept while there is none, for the next one to take over
    beyond_the_walk: RwLock<Vec<PathBuf>>,
    /// Held while a build runs. Two at once would clash in the project's elm-stuff.
    build: Arc<Mutex<()>>,
}

impl ElmLanguageServer {
    /// Build a file on a thread of its own. The first build of a large application
    /// takes a minute or more, and the server goes on answering meanwhile. Its
    /// handlers all share one task, so a build that ran in the handler would hold
    /// up every message behind it.
    async fn build_aside(
        &self,
        root: PathBuf,
        uri: Url,
    ) -> std::result::Result<CompileReport, NoVerdict> {
        // The thread keeps the turn, also when the client no longer waits for the answer
        let turn = self.build.clone().lock_owned().await;
        let build = move || {
            let _turn = turn;
            get_diagnostics(&root, &uri)
        };
        tokio::task::spawn_blocking(build)
            .await
            .unwrap_or_else(|error| Err(NoVerdict::Other(format!("The build stopped: {error}"))))
    }

    /// Run on the index. There is none while elm.json cannot be read.
    fn with_workspace<T>(
        &self,
        run: impl FnOnce(&Workspace) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        match self.workspace.read() {
            Ok(ws) => match ws.as_ref() {
                Some(workspace) => run(workspace),
                None => Err(anyhow::anyhow!("Workspace not initialized")),
            },
            Err(_) => Err(anyhow::anyhow!("Could not acquire workspace lock")),
        }
    }

    /// Change the index, if there is one
    fn update_workspace<T>(&self, change: impl FnOnce(&mut Workspace) -> T) -> Option<T> {
        self.workspace.write().ok()?.as_mut().map(change)
    }

    /// Take in the new text of a document. This must not wait for anything:
    /// a client sends its request right behind the document, and that order
    /// holds only as long as a notification is done when its handler returns.
    fn on_change(&self, uri: Url, text: String) {
        let parsed = Workspace::parse_file(&self.parser, &text);
        self.on_parsed_change(uri, Arc::from(text), parsed);
    }

    /// `on_change` with the text parsed already.
    /// Shares the `Arc<str>` between the document store and the workspace index.
    fn on_parsed_change(
        &self,
        uri: Url,
        text: Arc<str>,
        parsed: Option<crate::workspace::Parsed>,
    ) {
        let symbols = parsed
            .as_ref()
            .map(|parsed| parsed.symbols.clone())
            .unwrap_or_default();
        self.update_workspace(|workspace| {
            workspace.update_parsed_file(&uri, Arc::clone(&text), parsed)
        });
        self.documents.insert(uri, Document { text, symbols });

        // No diagnostics are published here. They come from the Elm compiler,
        // which can take seconds, and every tool call opens its document
        // first. Clients ask for them with the elm.getDiagnostics command.
    }

    /// Parse a file on a worker thread: full tree-sitter parse if already open
    /// in `self.documents` (so `let`-bound symbols stay populated), or the fast
    /// top-level scanner otherwise.
    fn parse_for_ingest(
        &self,
        uri: Option<&Url>,
        text: &str,
    ) -> (bool, Option<crate::workspace::Parsed>) {
        let is_open = uri.is_some_and(|u| self.documents.contains_key(u));
        let parsed = if is_open {
            Workspace::parse_file(&self.parser, text)
        } else {
            Workspace::scan_or_parse_file(&self.parser, text)
        };
        (is_open, parsed)
    }

    /// Apply a pre-parsed file update: update `self.documents` only when
    /// already open so multi-file refactorings and disk syncs do not retain
    /// every touched file in memory.
    fn apply_ingested_file(
        &self,
        uri: Url,
        text: Arc<str>,
        was_open: bool,
        parsed: Option<crate::workspace::Parsed>,
    ) {
        if self.documents.contains_key(&uri) {
            let parsed = if was_open {
                parsed
            } else {
                Workspace::parse_file(&self.parser, &text)
            };
            self.on_parsed_change(uri, text, parsed);
        } else {
            self.update_workspace(|workspace| workspace.update_parsed_file(&uri, text, parsed));
        }
    }

    /// Read and parse files in parallel groups of `FILES_PER_GROUP`, then apply
    /// their updates in order. Shared by `elm.syncWithDisk` and `elm.filesChanged`.
    fn take_in_files(&self, items: Vec<IngestItem>) {
        let mut iter = items.into_iter().peekable();
        while iter.peek().is_some() {
            let group: Vec<IngestItem> = iter.by_ref().take(FILES_PER_GROUP).collect();
            let parsed = in_parallel(&group, |item| match item {
                IngestItem::Disk(path) => std::fs::read_to_string(path)
                    .map(|text| {
                        let uri = Url::from_file_path(path).ok();
                        let (was_open, parsed) = self.parse_for_ingest(uri.as_ref(), &text);
                        (uri, Some(text), was_open, parsed)
                    })
                    .map_err(|e| e.to_string()),
                IngestItem::Memory(file) => {
                    let (was_open, parsed) = self.parse_for_ingest(Some(&file.uri), &file.text);
                    Ok((None, None, was_open, parsed))
                }
            });
            for (item, outcome) in group.into_iter().zip(parsed) {
                match (item, outcome) {
                    (IngestItem::Disk(path), Ok((uri, Some(text), was_open, parsed))) => {
                        if let Some(uri) = uri {
                            self.apply_ingested_file(uri, Arc::from(text), was_open, parsed);
                        }
                        self.update_workspace(|workspace| workspace.mark_read(&path));
                    }
                    (IngestItem::Disk(path), Err(err)) => {
                        self.update_workspace(|workspace| workspace.mark_unreadable(&path, err));
                    }
                    (IngestItem::Memory(file), Ok((_, _, was_open, parsed))) => {
                        self.apply_ingested_file(
                            file.uri,
                            Arc::from(file.text),
                            was_open,
                            parsed,
                        );
                    }
                    _ => {}
                }
            }
        }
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
        Err(Error::invalid_params(message))
    }

    /// The text of a document, whether opened via `didOpen` or indexed in the workspace.
    fn source_for_uri(&self, uri: &Url) -> Option<Arc<str>> {
        self.documents
            .get(uri)
            .map(|doc| Arc::clone(&doc.text))
            .or_else(|| {
                self.with_workspace(|ws| Ok(ws.source_arc(uri.as_str())))
                    .ok()
                    .flatten()
            })
    }

    /// Parse (or fetch from the shared `TreeCache`) a document, whether opened
    /// via `didOpen` or indexed in the workspace.
    fn parse_for_uri(&self, uri: &Url) -> Option<(Arc<tree_sitter::Tree>, Arc<str>)> {
        let open_text = self.documents.get(uri).map(|doc| Arc::clone(&doc.text));
        if let Ok(Some(cached)) = self.with_workspace(|ws| {
            let matches_open = open_text.as_ref().is_none_or(|doc_text| {
                ws.source_arc(uri.as_str())
                    .is_some_and(|ws_src| Arc::ptr_eq(&ws_src, doc_text))
            });
            Ok(matches_open.then(|| ws.parse_uri(uri.as_str())).flatten())
        }) {
            return Some(cached);
        }
        let text = open_text?;
        let tree = self.parser.parse(&text)?;
        Some((Arc::new(tree), text))
    }

    /// Inspect the symbols of an open document, or fall back to its workspace module
    /// when it was synced/updated without `didOpen`.
    fn with_file_symbols<T>(
        &self,
        uri: &Url,
        f: impl FnOnce(&[ElmSymbol]) -> Option<T>,
    ) -> Option<T> {
        if let Some(doc) = self.documents.get(uri) {
            return f(&doc.symbols);
        }
        let path = uri.to_file_path().ok()?;
        self.with_workspace(|ws| Ok(ws.find_module_by_path(&path).and_then(|m| f(&m.symbols))))
            .ok()
            .flatten()
    }

    /// The word at a position of a document (open or indexed in the workspace),
    /// with its qualifier if `qualified` says so
    fn word_at(&self, uri: &Url, position: Position, qualified: bool) -> Option<String> {
        let text = self.source_for_uri(uri)?;
        let line = text.lines().nth(position.line as usize)?;
        let col = position.character as usize;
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
            |c: char| -> bool { c.is_alphanumeric() || c == '_' || (qualified && c == '.') };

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

        (start < end).then(|| line[start..end].to_string())
    }

    /// The custom type that declares a variant at the position, and the place
    /// of the variant among its variants
    fn variant_at(&self, uri: &Url, position: Position) -> Option<(ElmSymbol, usize)> {
        self.with_file_symbols(uri, |symbols| {
            symbols.iter().find_map(|symbol| {
                let index = symbol.variants.iter().position(|variant| {
                    variant.range.start <= position && position <= variant.range.end
                })?;
                Some((symbol.clone(), index))
            })
        })
    }

    /// What a rename finds at the position: "variant", "field", "type",
    /// "function" or "unknown", and the name of a declaration
    fn symbol_at(&self, uri: &Url, position: Position) -> (&'static str, String) {
        if let Some((symbol, index)) = self.variant_at(uri, position) {
            return ("variant", symbol.variants[index].name.clone());
        }
        let field = self.with_workspace(|ws| Ok(ws.field_name_at_position(uri, position)));
        if let Ok(Some((name, _))) = field {
            return ("field", name);
        }
        let declared = self.with_file_symbols(uri, |symbols| {
            symbols.iter().find_map(|symbol| {
                let kind = match symbol.kind {
                    SymbolKind::ENUM | SymbolKind::STRUCT => "type",
                    SymbolKind::FUNCTION => "function",
                    _ => return None,
                };
                let on_annotation = symbol
                    .type_annotation_range
                    .is_some_and(|name| name.start <= position && position <= name.end);
                (on_annotation || symbol.is_position_on_name(position))
                    .then(|| (kind, symbol.name.clone()))
            })
        });
        declared.unwrap_or(("unknown", String::new()))
    }

    /// The references of the function, the type or the variant that the name
    /// at the position resolves to: the places that its rename changes, and
    /// no namesake. A record alias and its constructor are one name. `None`
    /// for anything else, such as a local variable or a field.
    fn resolved_references(
        workspace: &Workspace,
        uri: &Url,
        position: Position,
    ) -> Option<Vec<Location>> {
        let (module, name, namespace) = workspace.target_at(uri, position).ok()??;
        // In the order of the files and of the places in each. The name of a
        // record alias is both a type and a constructor, and counts once.
        let mut places = std::collections::BTreeSet::new();
        for namespace in namespaces_of(workspace, &module, &name, namespace) {
            let target = Target {
                module: &module,
                name: &name,
                namespace,
            };
            for uses in workspace.uses_of(&target).ok()? {
                for (range, _) in uses.places {
                    places.insert((uses.uri.clone(), range.start, range.end));
                }
            }
        }
        Some(
            places
                .into_iter()
                .map(|(uri, start, end)| Location::new(uri, Range::new(start, end)))
                .collect(),
        )
    }

    /// The edits that rename a variant, a type or a function that the file
    /// declares: its declaration and the uses that resolve to it, and no
    /// namesake. `None` for what is declared in no module of the index, such
    /// as a function in a `let`, and an error, which names the place, for a
    /// rename that would change what a name means.
    fn rename_symbol(
        &self,
        uri: &Url,
        kind: &str,
        name: &str,
        new_name: &str,
    ) -> anyhow::Result<Option<HashMap<Url, Vec<TextEdit>>>> {
        let ws = self.workspace.read().ok();
        let Some(workspace) = ws.as_ref().and_then(|ws| ws.as_ref()) else {
            return Ok(None);
        };
        let module = workspace.get_module_name_from_uri(uri);
        let namespaces = match kind {
            "variant" => vec![Namespace::Constructor],
            "type" if workspace.is_protected_lamdera_type(name) => {
                anyhow::bail!(
                    "Cannot rename {} in a Lamdera project - this type is required by Lamdera",
                    name
                )
            }
            "type" => namespaces_of(workspace, &module, name, Namespace::Type),
            _ => vec![Namespace::Value],
        };
        let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
        for namespace in namespaces {
            let target = Target {
                module: &module,
                name,
                namespace,
            };
            let places = workspace
                .rename_references(&target, new_name)
                .unwrap_or_else(|e| Err(e.to_string()))
                .map_err(|reason| {
                    anyhow::anyhow!(
                        "Cannot rename {} to {}: {}. No file was changed",
                        name,
                        new_name,
                        reason
                    )
                })?;
            for place in places {
                let edits = changes.entry(place.uri).or_default();
                // The name of a record alias is found as a type and as a constructor
                if !edits.iter().any(|edit| edit.range == place.range) {
                    edits.push(TextEdit::new(place.range, new_name.to_string()));
                }
            }
        }
        Ok(Some(changes).filter(|changes| !changes.is_empty()))
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for ElmLanguageServer {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        tracing::info!("initialize: received request");

        // A client can leave the index to its first elm.syncWithDisk: a build needs none
        let index_on_sync = params
            .initialization_options
            .is_some_and(|options| options["indexOnSync"] == true);

        // Index the project if the client names its directory
        if let Some(path) = params.root_uri.and_then(|uri| uri.to_file_path().ok()) {
            if let Ok(mut root) = self.root.write() {
                *root = Some(path.clone());
            }
            if !index_on_sync {
                let mut workspace = Workspace::new(path);
                match workspace.initialize() {
                    Ok(()) => {
                        if let Ok(mut ws) = self.workspace.write() {
                            *ws = Some(workspace);
                        }
                    }
                    Err(e) => tracing::error!("Failed to initialize workspace: {}", e),
                }
            }
        }

        Ok(InitializeResult {
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Kind(
                    TextDocumentSyncKind::FULL,
                )),
                definition_provider: Some(OneOf::Left(true)),
                references_provider: Some(OneOf::Left(true)),
                document_symbol_provider: Some(OneOf::Left(true)),
                rename_provider: Some(OneOf::Right(RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: Default::default(),
                })),
                code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
                ..Default::default()
            },
            server_info: Some(ServerInfo {
                name: "elm-lsp-rust".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
        })
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        self.on_change(params.text_document.uri, params.text_document.text);
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        if let Some(change) = params.content_changes.into_iter().next() {
            self.on_change(params.text_document.uri, change.text);
        }
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;
        self.refuse_a_waiting_file(uri)?;

        // The name of a field is no name of a declaration, so where type inference
        // cannot tell its record there is no definition to offer
        let field = self.with_workspace(|workspace| {
            Ok(workspace
                .field_name_at_position(uri, position)
                .map(|_| workspace.field_definition_at(uri, position)))
        });
        if let Ok(Some(definition)) = field {
            return Ok(definition.map(GotoDefinitionResponse::Scalar));
        }

        // Local binding (parameter, pattern variable, `let` binding, or own top-level declaration)
        if let Ok(Some(range)) =
            self.with_workspace(|workspace| Ok(workspace.local_definition(uri, position)))
        {
            return Ok(Some(GotoDefinitionResponse::Scalar(Location::new(
                uri.clone(),
                range,
            ))));
        }

        // A declaration of the file itself, then module-aware lookup from this file
        let declared = self.with_file_symbols(uri, |symbols| {
            symbols
                .iter()
                .find(|s| s.is_position_on_name(position))
                .map(|s| Location::new(uri.clone(), s.definition_range))
        });
        let location = declared.or_else(|| {
            let word = self.word_at(uri, position, false)?;
            let found = self.with_workspace(|workspace| {
                let qualifier = workspace.qualifier_at(uri, position);
                Ok(workspace
                    .find_definition_from(uri, qualifier.as_deref(), &word)
                    .map(|symbol| {
                        Location::new(symbol.definition_uri.clone(), symbol.definition_range)
                    }))
            });
            found.ok()?
        });
        Ok(location.map(GotoDefinitionResponse::Scalar))
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        let uri = &params.text_document_position.text_document.uri;
        let mut position = params.text_document_position.position;
        self.refuse_a_waiting_file(uri)?;

        // The first word of a declaration can be a keyword, and then stands for the name
        if let Some(start) = self.with_file_symbols(uri, |symbols| {
            symbols
                .iter()
                .find(|s| s.range.start == position)
                .map(|s| s.definition_range.start)
        }) {
            position = start;
        }
        let word = self.word_at(uri, position, true);

        let ws = self.workspace.read().ok();
        let Some(workspace) = ws.as_ref().and_then(|ws| ws.as_ref()) else {
            return Ok(None);
        };
        if let Some(locations) = Self::resolved_references(workspace, uri, position) {
            return Ok(Some(locations));
        }
        // A field: type inference tells which record each use belongs to, and
        // where it cannot be sure, the answer says so instead of a list
        if let Some(found) = workspace.field_references_at(uri, position) {
            return found.map(Some).map_err(Error::invalid_params);
        }
        if let Some(locations) = workspace.local_references(uri, position) {
            return Ok(Some(locations));
        }
        // Anything else by its text, such as a name of a package or the use of a local variable
        let namesakes = word
            .as_deref()
            .and_then(|word| word.rsplit('.').next())
            .map(|name| workspace.namesakes(name));
        Ok(namesakes.filter(|places| !places.is_empty()))
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let uri = &params.text_document.uri;
        self.refuse_a_waiting_file(uri)?;

        let to_response = |source_symbols: &[crate::document::ElmSymbol]| {
            let symbols: Vec<SymbolInformation> = source_symbols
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
            DocumentSymbolResponse::Flat(symbols)
        };

        if let Some(doc) = self.documents.get(uri) {
            return Ok(Some(to_response(&doc.symbols)));
        }

        // Fall back to the workspace cache for files synced or indexed without `didOpen`
        // (without retaining them in `self.documents`).
        if let Some((tree, source)) = self.parse_for_uri(uri) {
            let symbols = self.parser.extract_symbols(&tree, &source);
            return Ok(Some(to_response(&symbols)));
        }

        Ok(None)
    }

    async fn prepare_rename(
        &self,
        params: TextDocumentPositionParams,
    ) -> Result<Option<PrepareRenameResponse>> {
        let uri = &params.text_document.uri;
        let position = params.position;
        self.refuse_a_waiting_file(uri)?;

        let field = self.with_workspace(|ws| Ok(ws.field_name_at_position(uri, position)));
        Ok(field.ok().flatten().map(|(placeholder, range)| {
            PrepareRenameResponse::RangeWithPlaceholder { range, placeholder }
        }))
    }

    async fn rename(&self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
        let uri = &params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;
        let new_name = params.new_name;
        self.refuse_a_waiting_file(uri)?;

        // A field, which is all that the wrapper sends here. Type inference
        // tells which record each use of it belongs to, and where it cannot
        // be sure, the rename is refused rather than guessed.
        let plan = self
            .with_workspace(|workspace| Ok(workspace.rename_field_at(uri, position, &new_name)));
        let Ok(Some(plan)) = plan else {
            return Ok(None);
        };
        let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
        for place in plan.map_err(Error::invalid_params)? {
            changes
                .entry(place.uri)
                .or_default()
                .push(TextEdit::new(place.range, new_name.clone()));
        }
        Ok(Some(WorkspaceEdit::new(changes)))
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        let uri = &params.text_document.uri;
        let range = params.range;
        let mut actions = Vec::new();
        self.refuse_a_waiting_file(uri)?;

        let (imports, exposes) = self
            .with_workspace(|workspace| {
                Ok((
                    workspace.import_fixes(uri, range.start),
                    workspace.expose_fixes(uri, range.start),
                ))
            })
            .unwrap_or_default();

        for fix in imports {
            actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                title: fix.title,
                kind: Some(CodeActionKind::QUICKFIX),
                edit: Some(WorkspaceEdit::new(HashMap::from([(
                    uri.clone(),
                    vec![fix.edit],
                )]))),
                ..Default::default()
            }));
        }

        for fix in exposes {
            actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                title: fix.title,
                kind: Some(CodeActionKind::REFACTOR),
                edit: Some(WorkspaceEdit::new(HashMap::from([(
                    uri.clone(),
                    vec![fix.edit],
                )]))),
                ..Default::default()
            }));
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
        // and the three that speak of the disk and not of a module.
        let takes_any_file = matches!(
            params.command.as_str(),
            CMD_RENAME_FILE
                | CMD_MOVE_FILE
                | CMD_GET_DIAGNOSTICS
                | CMD_NOTIFY_FILE_RENAMED
                | CMD_SYNC_WITH_DISK
                | CMD_FILES_CHANGED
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
            CMD_PLAN_MOVE_FUNCTION => {
                // Expected arguments: [source_uri, function_name, target_uri]. The
                // reply has "plan", what the move changes beyond the lines of the
                // function, or "refusal", why it cannot be made right.
                let path_at = |at: usize| {
                    let uri: Url = argument(&params, at)?;
                    uri.to_file_path()
                        .map_err(|_| Error::invalid_params(format!("{} is no file", uri)))
                };
                let (source, target) = (path_at(0)?, path_at(2)?);
                let function_name: String = argument(&params, 1)?;
                let planned =
                    self.with_workspace(|ws| ws.plan_move(&source, &function_name, &target));
                Ok(Some(match planned {
                    Ok(Ok(plan)) => json!({ "plan": plan }),
                    Ok(Err(refusal)) => json!({ "refusal": refusal }),
                    Err(e) => json!({ "error": e.to_string() }),
                }))
            }
            CMD_GET_DIAGNOSTICS => {
                // Expected arguments: [file_uri]
                let uri: Url = argument(&params, 0)?;
                let root = self.root.read().ok().and_then(|root| root.clone());
                let report = match root {
                    Some(root) => self.build_aside(root, uri.clone()).await,
                    None => Err(NoVerdict::Other(format!("No elm.json found for {}", uri))),
                };
                Ok(Some(match report {
                    Ok(report) => json!({
                        "uri": uri,
                        "diagnostics": report.diagnostics,
                        "elsewhere": report.elsewhere
                    }),
                    // No verdict from the compiler. The caller must not take that for a clean build.
                    Err(no_verdict) => json!({
                        "error": no_verdict.to_string(),
                        "noCompiler": no_verdict == NoVerdict::NoCompiler
                    }),
                }))
            }
            CMD_SYNC_WITH_DISK => {
                // No arguments. Brings the index in step with the project on
                // disk, which an agent edits with its own tools between calls.
                // The reply has "synced": true, or false with the reason in "error".
                let not_synced =
                    |reason: String| Ok(Some(json!({ "synced": false, "error": reason })));
                let Some(root) = self.root.read().ok().and_then(|root| root.clone()) else {
                    return not_synced(
                        "The language server was started without a project directory".to_string(),
                    );
                };

                // There is no index while elm.json cannot be read, and the one
                // there is was built from elm.json as it read at the time
                let current = match self.workspace.read() {
                    Ok(ws) => ws
                        .as_ref()
                        .is_some_and(|workspace| !workspace.elm_json_changed()),
                    Err(_) => return not_synced("The index is unavailable".to_string()),
                };
                // A new index is built before the locks are taken, so that a
                // failure while it is built leaves the old one and the locks as they were
                let rebuilt = (!current).then(|| {
                    let mut fresh = Workspace::new(root.clone());
                    let read = fresh.initialize();
                    (fresh, read)
                });

                let changes = {
                    let Ok(mut ws) = self.workspace.write() else {
                        return not_synced("The index is unavailable".to_string());
                    };

                    if let Some((mut fresh, read)) = rebuilt {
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
                        if let Err(e) = read {
                            // An index built from another elm.json would answer for a project that no longer is
                            *ws = None;
                            return not_synced(unreadable_elm_json(&root, e));
                        }
                        fresh.adopt(&kept);
                        kept.clear();
                        *ws = Some(fresh);
                        self.documents.clear();
                    }

                    // A new index is compared as well: it takes seconds to build on a large
                    // project, and a file can change or go after it was listed or read
                    ws.as_mut()
                        .map(|workspace| workspace.take_disk_changes())
                        .unwrap_or_default()
                };

                // Deletions first, so that a file which is gone has given up its
                // module name before the files that changed are read.
                for path in &changes.deleted {
                    if let Ok(uri) = Url::from_file_path(path) {
                        self.documents.remove(&uri);
                        self.update_workspace(|workspace| workspace.remove_file(&uri));
                    }
                }
                // Read and parsed on several threads a group at a time, and taken
                // in one by one in their order
                let changed_count = changes.changed.len();
                self.take_in_files(
                    changes
                        .changed
                        .into_iter()
                        .map(IngestItem::Disk)
                        .collect(),
                );

                // A file the index could not read is a file a refactoring would pass over
                let incomplete = self.workspace.read().ok().and_then(|ws| {
                    ws.as_ref()
                        .and_then(|workspace| workspace.unreadable_files())
                });
                match incomplete {
                    Some(problem) => not_synced(problem),
                    None => Ok(Some(json!({
                        "synced": true,
                        "reindexed": !current,
                        "changed": changed_count,
                        "deleted": changes.deleted.len()
                    }))),
                }
            }
            CMD_PREPARE_REMOVE_VARIANT => {
                // Expected arguments: [uri, line, character]
                let uri: Url = argument(&params, 0)?;
                let Some((symbol, index)) = self.variant_at(&uri, position_of(&params)?) else {
                    return Ok(Some(json!({
                        "success": false,
                        "message": "No variant found at this position"
                    })));
                };
                let variant = &symbol.variants[index];
                // The preview lists what the removal would change, and why it would change nothing
                let planned = self.with_workspace(|workspace| {
                    workspace.plan_variant_removal(&uri, &symbol.name, &variant.name)
                });
                let (removal, reason) = match planned {
                    Ok(Ok(removal)) => (removal, None),
                    Ok(Err(reason)) => (Default::default(), Some(reason)),
                    Err(e) => {
                        return Ok(Some(json!({ "success": false, "message": e.to_string() })))
                    }
                };
                Ok(Some(json!({
                    "success": true,
                    "typeName": symbol.name,
                    "variantName": variant.name,
                    "variantIndex": index,
                    "totalVariants": symbol.variants.len(),
                    "otherVariants": other_variants(&symbol, index),
                    "blockingCount": removal.replaced.len(),
                    "patternCount": removal.removed.len(),
                    "canRemove": reason.is_none(),
                    "reason": reason,
                    "blockingUsages": removal.replaced,
                    "patternUsages": removal.removed,
                    "redundantUsages": removal.redundant,
                    "range": variant.range
                })))
            }
            CMD_REMOVE_VARIANT => {
                // Expected arguments: [uri, line, character]
                let uri: Url = argument(&params, 0)?;
                let Some((symbol, index)) = self.variant_at(&uri, position_of(&params)?) else {
                    return Ok(Some(json!({
                        "success": false,
                        "message": "No variant found at this position"
                    })));
                };
                let name = &symbol.variants[index].name;
                let removed = self
                    .with_workspace(|workspace| workspace.remove_variant(&uri, &symbol.name, name));
                Ok(Some(match removed {
                    // The caller applies the changes
                    Ok(result) => json!({
                        "success": result.success,
                        "message": result.message,
                        "typeName": symbol.name,
                        "variantName": name,
                        "otherVariants": other_variants(&symbol, index),
                        "changes": result.changes
                    }),
                    Err(e) => json!({ "success": false, "message": e.to_string() }),
                }))
            }
            CMD_RENAME_FILE | CMD_MOVE_FILE => {
                // Expected arguments: [file_uri, target]. The target of a rename is
                // a filename without a path, as "NewName.elm", and that of a move is
                // where the file goes, as "src/Utils/Helper.elm".
                let uri: Url = argument(&params, 0)?;
                let target: String = argument(&params, 1)?;
                let relocated = self.with_workspace(|workspace| {
                    if params.command == CMD_RENAME_FILE {
                        workspace.rename_file(&uri, &target)
                    } else {
                        workspace.move_file(&uri, &target)
                    }
                });
                Ok(Some(match relocated {
                    Ok(result) => json!({
                        "success": true,
                        "oldModuleName": result.old_module_name,
                        "newModuleName": result.new_module_name,
                        "oldPath": result.old_path,
                        "newPath": result.new_path,
                        "filesUpdated": result.files_updated,
                        "changes": result.changes
                    }),
                    Err(e) => json!({ "success": false, "error": e.to_string() }),
                }))
            }
            CMD_RENAME | CMD_RENAME_VARIANT | CMD_RENAME_TYPE | CMD_RENAME_FUNCTION => {
                // Expected arguments: [uri, line, character, newName]
                let uri: Url = argument(&params, 0)?;
                let position = position_of(&params)?;
                let new_name: String = argument(&params, 3)?;
                let wanted = match params.command.as_str() {
                    CMD_RENAME_VARIANT => Some("variant"),
                    CMD_RENAME_TYPE => Some("type"),
                    CMD_RENAME_FUNCTION => Some("function"),
                    _ => None,
                };
                if wanted.is_none() || wanted == Some("function") {
                    if let Ok(Some(local)) = self.with_workspace(|ws| {
                        Ok(ws.rename_local(&uri, position, &new_name))
                    }) {
                        return Ok(Some(match local.edits {
                            Ok(edits) => json!({
                                "success": true,
                                "kind": "local",
                                "oldName": local.old_name,
                                "newName": new_name,
                                "typeName": serde_json::Value::Null,
                                "changes": HashMap::from([(uri, edits)])
                            }),
                            Err(error) => json!({ "success": false, "error": error }),
                        }));
                    }
                }
                let (mut kind, mut old_name) = self.symbol_at(&uri, position);
                if wanted.is_none() && kind == "unknown" {
                    if let Ok(Some((field_name, _))) =
                        self.with_workspace(|ws| Ok(ws.field_name_at_position(&uri, position)))
                    {
                        kind = "field";
                        old_name = field_name;
                    }
                }
                if let Some(wanted) = wanted {
                    if kind != wanted {
                        return Ok(Some(json!({
                            "success": false,
                            "error": format!(
                                "Position is not on a {}. Found '{}' instead. Use elm_rename_{} for this symbol.",
                                wanted,
                                kind,
                                if kind == "unknown" { "..." } else { kind }
                            )
                        })));
                    }
                } else if kind == "unknown" {
                    return Ok(Some(json!({
                        "success": false,
                        "error": "No symbol found at this position"
                    })));
                }
                let changes = if kind == "field" {
                    match self.with_workspace(|ws| {
                        Ok(ws.rename_field_at(&uri, position, &new_name))
                    }) {
                        Ok(Some(Ok(places))) => {
                            let mut map: HashMap<Url, Vec<TextEdit>> = HashMap::new();
                            for place in places {
                                map.entry(place.uri)
                                    .or_default()
                                    .push(TextEdit::new(place.range, new_name.clone()));
                            }
                            Ok(Some(map))
                        }
                        Ok(Some(Err(e))) => Err(anyhow::anyhow!(e)),
                        Ok(None) => Ok(None),
                        Err(e) => Err(e),
                    }
                } else {
                    self.rename_symbol(&uri, kind, &old_name, &new_name)
                };
                Ok(Some(match changes {
                    Ok(Some(changes)) => json!({
                        "success": true,
                        "kind": kind,
                        "oldName": old_name,
                        "newName": new_name,
                        "typeName": self.variant_at(&uri, position).map(|(symbol, _)| symbol.name),
                        "changes": changes
                    }),
                    Ok(None) => json!({
                        "success": false,
                        "error": format!("Rename not possible for this {}", kind)
                    }),
                    Err(e) => json!({ "success": false, "error": e.to_string() }),
                }))
            }
            CMD_NOTIFY_FILE_RENAMED => {
                // Expected arguments: [old_path, new_path]
                // Updates workspace index after file rename/move
                let old_path: PathBuf = argument(&params, 0)?;
                let new_path: PathBuf = argument(&params, 1)?;
                let notified = self
                    .update_workspace(|ws| ws.notify_file_renamed(&old_path, &new_path))
                    .unwrap_or_else(|| Err(anyhow::anyhow!("Workspace not initialized")));
                Ok(Some(match notified {
                    Ok(()) => json!({ "success": true }),
                    Err(e) => json!({ "success": false, "error": e.to_string() }),
                }))
            }
            CMD_GENERATE_ERD => {
                // Expected arguments: [file_uri, type_name]
                let uri: Url = argument(&params, 0)?;
                let type_name: String = argument(&params, 1)?;
                let drawn = self.with_workspace(|workspace| {
                    workspace
                        .generate_erd(&type_name, &uri)
                        .map_err(anyhow::Error::msg)
                });
                Ok(Some(match drawn {
                    Ok(erd) => json!({
                        "success": true,
                        "mermaid": erd.to_mermaid(),
                        "entities": erd.entities.len(),
                        "relationships": erd.relationships.len()
                    }),
                    Err(e) => json!({ "success": false, "error": e.to_string() }),
                }))
            }
            CMD_PREPARE_REMOVE_FIELD | CMD_REMOVE_FIELD => {
                // Expected arguments: [uri, line, character]
                let uri: Url = argument(&params, 0)?;
                let position = position_of(&params)?;
                let prepared = self.with_workspace(|workspace| {
                    workspace
                        .prepare_remove_field(&uri, position.line, position.character)
                        .unwrap_or_else(|| {
                            Err(format!("No field found at line {}", position.line + 1))
                        })
                        .map_err(anyhow::Error::msg)
                });
                let (type_name, field_name, all_fields, usages) = match prepared {
                    Ok(prepared) => prepared,
                    Err(e) => return Ok(Some(json!({ "success": false, "error": e.to_string() }))),
                };
                let other_fields: Vec<&String> =
                    all_fields.iter().filter(|f| *f != &field_name).collect();

                if params.command == CMD_REMOVE_FIELD {
                    let removed =
                        Workspace::remove_field(&type_name, &field_name, all_fields.len(), &usages);
                    let mut reply = json!({
                        "success": removed.is_ok(),
                        "typeName": type_name,
                        "fieldName": field_name,
                        "otherFields": other_fields
                    });
                    match removed {
                        Ok((message, changes)) => {
                            reply["message"] = message.into();
                            reply["changes"] = json!(changes);
                        }
                        Err(reason) => reply["error"] = reason.into(),
                    }
                    return Ok(Some(reply));
                }

                let count =
                    |usage_type| usages.iter().filter(|u| u.usage_type == usage_type).count();
                Ok(Some(json!({
                    "success": true,
                    "typeName": type_name,
                    "fieldName": field_name,
                    "otherFields": other_fields,
                    "canRemove": all_fields.len() > 1,
                    "definitionCount": count(FieldUsageType::Definition),
                    "fieldAccessCount": count(FieldUsageType::FieldAccess),
                    "fieldAccessorCount": count(FieldUsageType::FieldAccessor),
                    "recordPatternCount": count(FieldUsageType::RecordPattern),
                    "recordLiteralCount": count(FieldUsageType::RecordLiteral),
                    "recordUpdateCount": count(FieldUsageType::RecordUpdate),
                    "patternVariableCount": count(FieldUsageType::PatternVariable),
                    "constructorUseCount": count(FieldUsageType::ConstructorUse),
                    "totalUsages": usages.len()
                })))
            }
            CMD_PREPARE_ADD_VARIANT => {
                // Expected arguments: [uri, type_name, new_variant_name]
                let uri: Url = argument(&params, 0)?;
                let type_name: String = argument(&params, 1)?;
                let new_variant_name: String = argument(&params, 2)?;
                let result = self
                    .with_workspace(|workspace| {
                        Ok(workspace.prepare_add_variant(&uri, &type_name, &new_variant_name))
                    })
                    .unwrap_or_else(|e| PrepareAddVariantResult::error(&e.to_string()));
                Ok(Some(json!({
                    "success": result.success,
                    "message": result.message,
                    "typeName": result.type_name,
                    "variantName": result.variant_name,
                    "existingVariants": result.existing_variants,
                    "caseExpressions": result.case_expressions,
                    "casesNeedingBranch": result.cases_needing_branch,
                    "unhandled": result.unhandled
                })))
            }
            CMD_ADD_VARIANT => {
                // Expected arguments: [uri, type_name, new_variant_name, variant_args (optional), branches (optional)]
                let uri: Url = argument(&params, 0)?;
                let type_name: String = argument(&params, 1)?;
                let new_variant_name: String = argument(&params, 2)?;
                let variant_args: Option<String> = argument(&params, 3)?;
                let branches: Option<Vec<_>> = argument(&params, 4)?;
                let added = self.with_workspace(|workspace| {
                    workspace.add_variant(
                        &uri,
                        &type_name,
                        &new_variant_name,
                        variant_args.as_deref(),
                        branches.as_deref(),
                    )
                });
                Ok(Some(match added {
                    Ok(result) => json!({
                        "success": result.success,
                        "message": result.message,
                        "changes": result.changes,
                        "takenBy": result.taken_by,
                        // With a wrong number of branches comes what the right one is
                        "prepareInfo": result.prepare_info.map(|info| json!({
                            "casesNeedingBranch": info.cases_needing_branch,
                            "caseExpressions": info.case_expressions.iter().map(|case| json!({
                                "context": case.context,
                                "moduleName": case.module_name,
                                "hasWildcard": case.has_wildcard
                            })).collect::<Vec<_>>()
                        }))
                    }),
                    Err(e) => json!({ "success": false, "message": e.to_string() }),
                }))
            }
            CMD_UNREAD_RANGES => {
                // Expected arguments: [file_uri], of an open file. The reply has
                // "ranges", the stretches of it that the parser could not read.
                let uri: Url = argument(&params, 0)?;
                let tree = self.parse_for_uri(&uri).map(|(tree, _)| tree);
                Ok(Some(match tree {
                    Some(tree) => {
                        json!({ "ranges": self.parser.unread_ranges(&tree) })
                    }
                    None => json!({ "error": format!("{} is not open", uri) }),
                }))
            }
            CMD_LOCATE => {
                // Expected arguments: [file_uri, name, kinds, container (optional)]
                let uri: Url = argument(&params, 0)?;
                let name: String = argument(&params, 1)?;
                let kinds: Vec<String> = argument(&params, 2)?;
                let container: Option<String> = argument(&params, 3)?;
                let located = self.parse_for_uri(&uri).map(|(tree, text)| {
                    self.parser.locate_declarations(
                        &tree,
                        &text,
                        &name,
                        &kinds,
                        container.as_deref(),
                    )
                });
                Ok(Some(match located {
                    Some(matches) => json!({ "matches": matches }),
                    None => json!({ "error": format!("{} is not open", uri) }),
                }))
            }
            CMD_FILES_CHANGED => {
                // Expected arguments: [[{ uri, text }, ...]], the new texts of
                // files that the client wrote, taken out of the arguments rather
                // than copied. They are parsed on several threads a group at a
                // time, and then taken in as that many didChange notifications
                // in their order would take them.
                let first = params.arguments.into_iter().next().unwrap_or_default();
                let files: Vec<ChangedFile> = serde_json::from_value(first)
                    .map_err(|e| Error::invalid_params(e.to_string()))?;
                let count = files.len();
                self.take_in_files(files.into_iter().map(IngestItem::Memory).collect());
                Ok(Some(json!({ "changed": count })))
            }
            CMD_CHANGED_ON_DISK => {
                // Expected arguments: [paths]. The reply has "changed", those of the files that
                // somebody has written or deleted since the last elm.syncWithDisk.
                let paths: Vec<PathBuf> = argument(&params, 0)?;
                let changed =
                    self.with_workspace(|workspace| Ok(workspace.changed_on_disk(&paths)));
                Ok(Some(json!({ "changed": changed.unwrap_or_default() })))
            }
            CMD_KEPT_TYPES_CHANGED => {
                // Expected arguments: [changes], the edits of a refactoring by file, before they are made
                let changes: HashMap<Url, Vec<TextEdit>> = argument(&params, 0)?;
                match self.with_workspace(|workspace| workspace.kept_types_changed(&changes)) {
                    Ok(kept) => Ok(Some(json!({ "kept": kept }))),
                    Err(e) => Ok(Some(json!({ "error": e.to_string() }))),
                }
            }
            CMD_LEFTOVERS => {
                // Expected arguments: [name]
                let name: String = argument(&params, 0)?;
                match self.with_workspace(|workspace| Ok(workspace.leftovers(&name))) {
                    Ok(report) => Ok(Some(json!(report))),
                    Err(e) => Ok(Some(json!({ "error": e.to_string() }))),
                }
            }
            _ => Ok(Some(json!({
                "error": format!("Unknown command: {}", params.command)
            }))),
        }
    }
}
